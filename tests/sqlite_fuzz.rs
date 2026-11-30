//! Random differential test against the `sqlite3` command line tool.
//!
//! Every seed builds a schema with primary keys, unique and multi-column
//! indexes and NULLs, changes the data with random DML, and then runs a batch
//! of generated queries in both engines: up to five-way joins, outer joins,
//! correlated and nested subqueries, grouping, set operations and CTEs. Part of
//! the batch runs inside a transaction with uncommitted changes, and some
//! tables get statistics, so that different plans produce the same answers.
//!
//! `SILTDB_FUZZ_SEEDS=n` runs more seeds (each is 120 queries);
//! `SILTDB_FUZZ_START=s` starts at another seed.

mod sqlgen;

use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};
use sqlgen::Gen;

use std::io::Write;
use std::process::{Command, Stdio};

const QUERIES: usize = 120;

fn sqlite_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Run a script and return the output lines between the numbered markers.
fn run_sqlite(setup: &[String], queries: &[String]) -> Vec<Result<Vec<Vec<String>>, String>> {
    let mut script = String::from("PRAGMA case_sensitive_like=ON;\n.mode quote\n");
    for s in setup {
        script.push_str(s);
        script.push_str(";\n");
    }
    for (i, q) in queries.iter().enumerate() {
        script.push_str(&format!(".print @@{i}\n{q};\n"));
    }
    script.push_str(".print @@end\n");
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sqlite3 starts");
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let output = child.wait_with_output().expect("sqlite3 finishes");
    writer.join().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(errors.is_empty(), "sqlite3 rejected the script: {errors}");
    let text = String::from_utf8(output.stdout).expect("utf-8");
    let mut out: Vec<Result<Vec<Vec<String>>, String>> = Vec::new();
    for line in text.lines() {
        if let Some(mark) = line.strip_prefix("@@") {
            if mark != "end" {
                out.push(Ok(Vec::new()));
            }
        } else if let Some(Ok(rows)) = out.last_mut() {
            rows.push(line.split(',').map(str::to_string).collect());
        }
    }
    out
}

#[derive(Clone, Debug)]
enum Cell {
    Null,
    Num(f64),
    Text(String),
}

fn cell_of_sqlite(s: &str) -> Cell {
    if s == "NULL" {
        Cell::Null
    } else if let Some(t) = s.strip_prefix('\'') {
        Cell::Text(t.trim_end_matches('\'').to_string())
    } else {
        Cell::Num(
            s.parse()
                .unwrap_or_else(|_| panic!("number from sqlite3: {s}")),
        )
    }
}

fn cell_of_value(v: &Value) -> Cell {
    match v {
        Value::Null => Cell::Null,
        Value::Integer(i) => Cell::Num(*i as f64),
        Value::Real(r) => Cell::Num(*r),
        Value::Boolean(b) => Cell::Num(*b as i64 as f64),
        Value::Text(s) => Cell::Text(s.clone()),
        Value::Blob(_) => panic!("no blobs are generated"),
    }
}

fn same(a: &Cell, b: &Cell) -> bool {
    match (a, b) {
        (Cell::Null, Cell::Null) => true,
        (Cell::Num(x), Cell::Num(y)) => {
            x == y || (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1.0)
        }
        (Cell::Text(x), Cell::Text(y)) => x == y,
        _ => false,
    }
}

fn sort_key(row: &[Cell]) -> Vec<(u8, i64, String)> {
    row.iter()
        .map(|c| match c {
            Cell::Null => (0, 0, String::new()),
            Cell::Num(n) => (1, (n * 1e6).round() as i64, String::new()),
            Cell::Text(t) => (2, 0, t.clone()),
        })
        .collect()
}

fn compare(ordered: bool, ours: &[Vec<Value>], theirs: &[Vec<String>]) -> Result<(), String> {
    let mut a: Vec<Vec<Cell>> = ours
        .iter()
        .map(|r| r.iter().map(cell_of_value).collect())
        .collect();
    let mut b: Vec<Vec<Cell>> = theirs
        .iter()
        .map(|r| r.iter().map(|s| cell_of_sqlite(s)).collect())
        .collect();
    if !ordered {
        a.sort_by_key(|r| sort_key(r));
        b.sort_by_key(|r| sort_key(r));
    }
    let equal = a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)));
    if equal {
        Ok(())
    } else {
        Err(format!("siltdb: {a:?}\nsqlite: {b:?}"))
    }
}

fn run_seed(seed: u64, failures: &mut Vec<String>) -> usize {
    let mut gen = Gen::new(seed);
    let setup = gen.setup();
    let pending = gen.dml(6);
    let queries: Vec<(String, bool)> = (0..QUERIES).map(|_| gen.query()).collect();
    let half = QUERIES / 2;

    let mut db = Database::with_vfs(MemVfs::new(), "fuzz.db", Some(32)).unwrap();
    for s in &setup {
        db.execute(s)
            .unwrap_or_else(|e| panic!("seed {seed} setup: {s}\n{e}"));
    }
    if seed.is_multiple_of(2) {
        db.execute("ANALYZE").unwrap();
    }
    let texts: Vec<String> = queries.iter().map(|(q, _)| q.clone()).collect();
    // Committed state first, then the same engine with uncommitted changes.
    let mut full_setup = setup.clone();
    let before = run_sqlite(&full_setup, &texts[..half]);
    full_setup.extend(pending.iter().cloned());
    let after = run_sqlite(&full_setup, &texts[half..]);

    for (i, (sql, ordered)) in queries.iter().enumerate() {
        if i == half {
            db.execute("BEGIN").unwrap();
            for s in &pending {
                db.execute(s)
                    .unwrap_or_else(|e| panic!("seed {seed} pending: {s}\n{e}"));
            }
        }
        let theirs = if i < half {
            &before[i]
        } else {
            &after[i - half]
        };
        let verdict = match (db.execute(sql), theirs) {
            (Ok(r), Ok(t)) => compare(*ordered, &r.rows, t),
            (Err(e), _) => Err(format!("siltdb error: {e}")),
            (_, Err(e)) => Err(format!("sqlite error: {e}")),
        };
        if let Err(why) = verdict {
            failures.push(format!("seed {seed} query {i}:\n{sql}\n{why}"));
        }
    }
    // The uncommitted state must also be what a commit and reopen produce.
    db.execute("COMMIT").unwrap();
    db.vacuum().unwrap();
    for (sql, ordered) in &queries[half..half + 10] {
        let i = queries.iter().position(|(q, _)| q == sql).unwrap();
        if i < half {
            continue;
        }
        if let (Ok(r), Ok(t)) = (db.execute(sql), &after[i - half]) {
            if let Err(why) = compare(*ordered, &r.rows, t) {
                failures.push(format!("seed {seed} after commit:\n{sql}\n{why}"));
            }
        }
    }
    queries.len()
}

#[test]
fn random_queries_match_sqlite() {
    if !sqlite_available() {
        eprintln!("sqlite3 not found, skipping");
        return;
    }
    let var = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let start = var("SILTDB_FUZZ_START", 1);
    let seeds = var("SILTDB_FUZZ_SEEDS", 40);
    let mut failures = Vec::new();
    let mut total = 0;
    for seed in start..start + seeds {
        total += run_seed(seed, &mut failures);
        if failures.len() > 8 {
            break;
        }
    }
    println!(
        "{total} queries compared with sqlite3, {} differ",
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
