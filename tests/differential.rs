#![allow(clippy::manual_is_multiple_of)]

mod support;

use siltdb::sql::ast::Statement;
use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};
use support::Reference;

use std::process::Command;

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn choose<'a>(seed: &mut u64, items: &'a [&'a str]) -> &'a str {
    items[(next(seed) as usize) % items.len()]
}

fn condition(seed: &mut u64) -> String {
    let atom = match next(seed) % 8 {
        0 => format!("a > {}", next(seed) % 10),
        1 => format!("b <= {}", next(seed) % 5),
        2 => format!("id = {}", next(seed) % 60),
        3 => format!("s = '{}'", choose(seed, &["a", "b", "c"])),
        4 => "b IS NULL".to_string(),
        5 => format!(
            "a IN ({}, {}, {})",
            next(seed) % 10,
            next(seed) % 10,
            next(seed) % 10
        ),
        6 => format!("NOT (b = {})", next(seed) % 5),
        _ => format!("a <> {}", next(seed) % 10),
    };
    if next(seed) % 3 == 0 {
        let other = match next(seed) % 4 {
            0 => format!("b > {}", next(seed) % 5),
            1 => format!("s <> '{}'", choose(seed, &["a", "b", "c"])),
            2 => format!("id < {}", next(seed) % 60),
            _ => format!("a = {}", next(seed) % 10),
        };
        let op = if next(seed) % 2 == 0 { "AND" } else { "OR" };
        format!("({atom}) {op} ({other})")
    } else {
        atom
    }
}

fn query(seed: &mut u64) -> String {
    match next(seed) % 14 {
        0 | 1 => {
            let proj = choose(
                seed,
                &[
                    "id",
                    "a",
                    "b",
                    "s",
                    "a + b",
                    "a * 2",
                    "id, a",
                    "s, a",
                    "a AS x, b AS y",
                ],
            );
            let distinct = next(seed) % 5 == 0;
            let prefix = if distinct { "DISTINCT " } else { "" };
            let filter = if next(seed) % 2 == 0 {
                format!(" WHERE {}", condition(seed))
            } else {
                String::new()
            };
            let order = if distinct {
                if next(seed) % 2 == 0 {
                    " ORDER BY 1 ASC".to_string()
                } else {
                    " ORDER BY 1 DESC".to_string()
                }
            } else {
                choose(
                    seed,
                    &[
                        " ORDER BY 1 ASC",
                        " ORDER BY 1 DESC",
                        " ORDER BY t.id",
                        " ORDER BY t.a DESC",
                    ],
                )
                .to_string()
            };
            let limit = if next(seed) % 3 == 0 {
                format!(" LIMIT {}", next(seed) % 12 + 1)
            } else {
                String::new()
            };
            let offset = if !limit.is_empty() && next(seed) % 4 == 0 {
                format!(" OFFSET {}", next(seed) % 5)
            } else {
                String::new()
            };
            format!("SELECT {prefix}{proj} FROM t{filter}{order}{limit}{offset}")
        }
        2 => {
            let group = match next(seed) % 3 {
                0 => "",
                1 => "a",
                _ => "b",
            };
            let filter = if next(seed) % 2 == 0 {
                format!(" WHERE {}", condition(seed))
            } else {
                String::new()
            };
            if group.is_empty() {
                format!("SELECT count(*), sum(a), avg(b), min(a), max(b) FROM t{filter}")
            } else {
                let qualified = next(seed) % 2 == 0;
                let g = if qualified {
                    format!("t.{group}")
                } else {
                    group.to_string()
                };
                let having = if next(seed) % 2 == 0 {
                    if qualified {
                        format!(" HAVING t.{group} > {} AND count(*) > 1", next(seed) % 5)
                    } else {
                        format!(" HAVING count(*) > {}", next(seed) % 3)
                    }
                } else {
                    String::new()
                };
                format!(
                    "SELECT {g}, count(*), sum(a), min(b), max(id) FROM t{filter} GROUP BY {g}{having} ORDER BY 1"
                )
            }
        }
        3 => {
            let join = if next(seed) % 2 == 0 { "INNER" } else { "LEFT" };
            let filter = if next(seed) % 3 == 0 {
                format!(" WHERE x.b = {}", next(seed) % 5)
            } else {
                String::new()
            };
            format!(
                "SELECT x.id AS xid, y.id AS yid, x.a, y.b FROM t x {join} JOIN t y ON x.a = y.b{filter} ORDER BY x.id, y.id LIMIT {} OFFSET {}",
                next(seed) % 30 + 1,
                next(seed) % 4
            )
        }
        4 => {
            let inner_filter = if next(seed) % 2 == 0 {
                format!(" AND ({})", condition(seed))
            } else {
                String::new()
            };
            format!(
                "SELECT id, a FROM t WHERE a IN (SELECT b FROM t WHERE b IS NOT NULL{inner_filter}) ORDER BY 1"
            )
        }
        5 => {
            format!(
                "SELECT id, (SELECT max(a) FROM t) AS m FROM t WHERE {} ORDER BY 1",
                condition(seed)
            )
        }
        6 => {
            let all = if next(seed) % 2 == 0 { "ALL " } else { "" };
            format!(
                "SELECT id, a FROM t WHERE a < {} UNION {all}SELECT id, b FROM t WHERE b = {} ORDER BY 1, 2 LIMIT {} OFFSET {}",
                next(seed) % 10,
                next(seed) % 5,
                next(seed) % 20 + 1,
                next(seed) % 3
            )
        }
        7 => {
            "SELECT x.id, y.id, z.id, x.a FROM t x JOIN t y ON x.a = y.a JOIN t z ON y.b = z.b WHERE x.b IS NOT NULL ORDER BY x.id, y.id, z.id LIMIT 25 OFFSET 1".to_string()
        }
        8 => {
            "SELECT id, a FROM t WHERE a NOT IN (SELECT b FROM t) ORDER BY 1 LIMIT 20 OFFSET 2".to_string()
        }
        9 => {
            format!(
                "SELECT id, (SELECT max(u.id) FROM t u WHERE u.a = t.a) AS m FROM t WHERE {} ORDER BY 1 LIMIT 15 OFFSET 3",
                condition(seed)
            )
        }
        10 => {
            format!(
                "SELECT id, a / -3, a % -3, CASE WHEN a > 5 THEN 'hi' WHEN b IS NULL THEN 'null' ELSE 'lo' END AS k FROM t WHERE {} ORDER BY 1 LIMIT 20 OFFSET 1",
                condition(seed)
            )
        }
        11 => {
            format!(
                "SELECT t.a, count(*) FROM t WHERE {} GROUP BY t.a HAVING t.a > {} AND count(*) > 1 ORDER BY 1",
                condition(seed),
                next(seed) % 5
            )
        }
        12 => {
            format!(
                "SELECT id, a FROM t WHERE a < {} UNION SELECT id, b FROM t WHERE b = {} ORDER BY 1 DESC, 2 LIMIT 12 OFFSET 2",
                next(seed) % 10,
                next(seed) % 5
            )
        }
        _ => {
            let join = if next(seed) % 2 == 0 { "INNER" } else { "LEFT" };
            format!(
                "SELECT x.id AS a_id, y.id AS b_id, x.s, y.b FROM t x {join} JOIN t y ON x.b = y.b WHERE x.s IS NOT NULL ORDER BY x.id DESC, y.id LIMIT 18 OFFSET 1"
            )
        }
    }
}

fn canon(rows: &[Vec<Value>]) -> Vec<Vec<Value>> {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|r| siltdb::types::encode_row(r));
    rows
}

#[test]
fn random_queries_match_reference() {
    let mut refs = Reference::new();
    let mut data = Vec::new();
    let mut seed = 0x51ed_2701_9a3c_4f11u64;
    for id in 0..60i64 {
        let a = Value::Integer((next(&mut seed) % 10) as i64);
        let b = if next(&mut seed) % 6 == 0 {
            Value::Null
        } else {
            Value::Integer((next(&mut seed) % 5) as i64)
        };
        let s = if next(&mut seed) % 7 == 0 {
            Value::Null
        } else {
            Value::Text(["a", "b", "c"][(next(&mut seed) % 3) as usize].to_string())
        };
        data.push(vec![Value::Integer(id), a, b, s]);
    }
    refs.add_table("t", &["id", "a", "b", "s"], data.clone());

    let mut db = Database::with_vfs(MemVfs::new(), "diff.db", Some(64)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, s TEXT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    for row in &data {
        db.execute_params("INSERT INTO t VALUES (?, ?, ?, ?)", row)
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("ANALYZE").unwrap();

    let mut generated = Vec::new();
    for _ in 0..2000 {
        let sql = query(&mut seed);
        let stmt = siltdb::sql::parse_statement(&sql)
            .unwrap_or_else(|e| panic!("generated SQL does not parse: {sql}: {e}"));
        let select = match stmt {
            Statement::Select(s) => s,
            _ => unreachable!(),
        };
        let expected = refs
            .run(&select)
            .unwrap_or_else(|e| panic!("reference failed on {sql}: {e}"));
        let got = db
            .execute(&sql)
            .unwrap_or_else(|e| panic!("engine failed on {sql}: {e}"))
            .rows;
        assert_eq!(canon(&got), canon(&expected), "result mismatch for {sql}");
        generated.push(sql);
    }

    if Command::new("sqlite3").arg("-version").output().is_ok() {
        let mut matches = 0usize;
        let mut tested = 0usize;
        let path = std::env::temp_dir().join(format!("siltdb-diff-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut create =
            String::from("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, s TEXT);");
        for row in &data {
            create.push_str("INSERT INTO t VALUES (");
            create.push_str(
                &row.iter()
                    .map(|v| v.sql_literal())
                    .collect::<Vec<_>>()
                    .join(","),
            );
            create.push_str(");");
        }
        let status = Command::new("sqlite3")
            .arg(&path)
            .arg(&create)
            .status()
            .expect("sqlite3 failed");
        assert!(status.success());
        for sql in generated.iter().take(400) {
            let out = Command::new("sqlite3")
                .arg("-batch")
                .arg("-noheader")
                .arg("-separator")
                .arg("\t")
                .arg("-cmd")
                .arg(".nullvalue __NULL__")
                .arg(&path)
                .arg(sql)
                .output()
                .expect("sqlite3 run failed");
            tested += 1;
            let text = String::from_utf8_lossy(&out.stdout);
            let mut rows = Vec::new();
            for line in text.lines() {
                if line.is_empty() {
                    continue;
                }
                let row: Vec<Value> = line.split('\t').map(parse_sqlite).collect();
                rows.push(row);
            }
            let got = db.execute(sql).unwrap().rows;
            if rows_close(&rows, &got) {
                matches += 1;
            } else {
                eprintln!("sqlite mismatch: {sql}");
                eprintln!("  sqlite: {:?}", canon(&rows));
                eprintln!("  siltdb: {:?}", canon(&got));
            }
        }
        let _ = std::fs::remove_file(&path);
        eprintln!("sqlite comparison: {matches}/{tested} matched");
        assert_eq!(matches, tested, "sqlite agreement {matches}/{tested}");
    }
}

fn rows_close(a: &[Vec<Value>], b: &[Vec<Value>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut used = vec![false; b.len()];
    'outer: for ra in a {
        for (i, rb) in b.iter().enumerate() {
            if !used[i] && row_close(ra, rb) {
                used[i] = true;
                continue 'outer;
            }
        }
        return false;
    }
    true
}

fn row_close(a: &[Value], b: &[Value]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(x, y)| match (x, y) {
        (Value::Real(p), Value::Real(q)) => {
            let diff = (p - q).abs();
            diff <= 1e-9 * p.abs().max(q.abs()).max(1.0)
        }
        _ => x == y,
    })
}

fn parse_sqlite(cell: &str) -> Value {
    if cell == "__NULL__" {
        return Value::Null;
    }
    if let Ok(i) = cell.parse::<i64>() {
        return Value::Integer(i);
    }
    if (cell.contains('.') || cell.contains('e') || cell.contains('E'))
        && cell.parse::<f64>().is_ok()
    {
        return Value::Real(cell.parse::<f64>().unwrap());
    }
    Value::Text(cell.to_string())
}
