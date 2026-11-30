//! Regression tests for wrong answers and crashes in the SQL layer. Expected
//! values are fixed by the SQL standard or by SQLite.

use siltdb::sql::parser::{parse_expression, parse_statement};
use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};

fn db() -> Database<MemVfs> {
    Database::with_vfs(MemVfs::new(), "audit.db", Some(64)).unwrap()
}

fn run(db: &mut Database<MemVfs>, sql: &str) {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// First row as SQL literals.
fn row(db: &mut Database<MemVfs>, sql: &str) -> String {
    let r = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows
        .first()
        .map(|r| {
            r.iter()
                .map(Value::sql_literal)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn ints(db: &mut Database<MemVfs>, sql: &str) -> Vec<i64> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect()
}

#[test]
fn literal_before_column_is_not_a_lower_bound() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
    run(&mut db, "INSERT INTO t VALUES (1), (2), (3), (4), (5)");
    assert_eq!(ints(&mut db, "SELECT id FROM t WHERE 3 > id"), vec![1, 2]);
    assert_eq!(
        ints(&mut db, "SELECT id FROM t WHERE 3 >= id"),
        vec![1, 2, 3]
    );
    assert_eq!(ints(&mut db, "SELECT id FROM t WHERE 3 < id"), vec![4, 5]);
    assert_eq!(
        ints(&mut db, "SELECT id FROM t WHERE 2 <= id AND 4 > id"),
        vec![2, 3]
    );
}

#[test]
fn multi_column_index_finds_rows_with_nulls() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (a INTEGER, b INTEGER)");
    run(&mut db, "CREATE INDEX t_ab ON t (a, b)");
    run(&mut db, "INSERT INTO t VALUES (1, NULL), (1, 2), (NULL, 2)");
    assert_eq!(ints(&mut db, "SELECT count(*) FROM t WHERE a = 1"), vec![2]);
    // NULLs do not collide in a unique index.
    run(&mut db, "CREATE UNIQUE INDEX t_u ON t (b, a)");
    run(&mut db, "INSERT INTO t VALUES (1, NULL), (NULL, 2)");
    assert!(db.execute("INSERT INTO t VALUES (1, 2)").is_err());
}

#[test]
fn merge_join_handles_gaps_nulls_and_duplicates() {
    let mut db = db();
    run(&mut db, "CREATE TABLE a (k INTEGER, x INTEGER)");
    run(&mut db, "CREATE TABLE b (k INTEGER, y INTEGER)");
    run(&mut db, "BEGIN");
    let mut want = 0i64;
    for i in 0..1500i64 {
        let ak = (i % 5 != 0).then_some(i / 2 * 3);
        let bk = (i % 7 != 0).then_some(i / 3 * 2);
        let lit = |v: Option<i64>| v.map_or("NULL".to_string(), |v| v.to_string());
        run(&mut db, &format!("INSERT INTO a VALUES ({}, {i})", lit(ak)));
        run(&mut db, &format!("INSERT INTO b VALUES ({}, {i})", lit(bk)));
    }
    run(&mut db, "COMMIT");
    run(&mut db, "ANALYZE");
    for i in 0..1500i64 {
        for j in 0..1500i64 {
            if i % 5 != 0 && j % 7 != 0 && i / 2 * 3 == j / 3 * 2 {
                want += 1;
            }
        }
    }
    let sql = "SELECT count(*) FROM a JOIN b ON a.k = b.k";
    let plan = db.execute(&format!("EXPLAIN {sql}")).unwrap();
    let text: String = plan.rows.iter().map(|r| r[0].to_string()).collect();
    assert!(text.contains("merge"), "{text}");
    assert_eq!(ints(&mut db, sql), vec![want]);
}

#[test]
fn null_in_empty_set_is_false() {
    let mut db = db();
    run(&mut db, "CREATE TABLE e (x INTEGER)");
    assert_eq!(
        row(
            &mut db,
            "SELECT NULL IN (SELECT x FROM e), NULL NOT IN (SELECT x FROM e)"
        ),
        "FALSE TRUE"
    );
    assert_eq!(
        row(&mut db, "SELECT NULL NOT IN (), 1 NOT IN ()"),
        "TRUE TRUE"
    );
    run(&mut db, "INSERT INTO e VALUES (1), (NULL)");
    assert_eq!(
        row(
            &mut db,
            "SELECT 1 IN (SELECT x FROM e), 2 IN (SELECT x FROM e), 2 NOT IN (SELECT x FROM e)"
        ),
        "TRUE NULL NULL"
    );
}

#[test]
fn integer_edges() {
    let mut db = db();
    assert_eq!(
        row(&mut db, "SELECT -9223372036854775808, 9223372036854775807"),
        "-9223372036854775808 9223372036854775807"
    );
    // Past 64 bits arithmetic continues in REAL rather than wrapping.
    assert_eq!(
        row(
            &mut db,
            "SELECT - (-9223372036854775808), 9223372036854775807 + 1"
        ),
        "9.223372036854776e18 9.223372036854776e18"
    );
    assert_eq!(
        row(
            &mut db,
            "SELECT -9223372036854775808 / -1, -9223372036854775808 % -1"
        ),
        "9.223372036854776e18 0"
    );
    assert!(db.execute("SELECT abs(-9223372036854775808)").is_err());
    assert_eq!(
        row(&mut db, "SELECT 1 / 0, 1 % 0, 1.0 / 0"),
        "NULL NULL NULL"
    );
    assert_eq!(row(&mut db, "SELECT -7 / 2, -7 % 2, 7 / -2"), "-3 -1 -3");
    // Infinity minus infinity is not a number, so it is NULL.
    assert_eq!(row(&mut db, "SELECT 9e999 - 9e999, 9e999"), "NULL 9e999");
    assert_eq!(
        row(&mut db, "SELECT substr('hello', 2, 9223372036854775807)"),
        "'ello'"
    );
    assert_eq!(
        row(
            &mut db,
            "SELECT substr('abc', 0, 2), substr('abc', -5, 3), substr('abc', 3, -2)"
        ),
        "'a' 'a' 'ab'"
    );
}

#[test]
fn storing_a_number_never_changes_it_silently() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (i INTEGER, r REAL, b BOOLEAN, s TEXT)",
    );
    assert!(db.execute("INSERT INTO t (i) VALUES (1.5)").is_err());
    assert!(db.execute("INSERT INTO t (i) VALUES (1e300)").is_err());
    assert!(db.execute("INSERT INTO t (i) VALUES ('x')").is_err());
    assert!(db.execute("INSERT INTO t (r) VALUES ('nan')").is_err());
    run(
        &mut db,
        "INSERT INTO t VALUES (2.0, 3, 1, 42), ('7', '2.5', 'false', 1.5)",
    );
    let r = db.execute("SELECT * FROM t").unwrap();
    assert_eq!(
        r.rows[0].iter().map(Value::sql_literal).collect::<Vec<_>>(),
        ["2", "3.0", "TRUE", "'42'"]
    );
    assert_eq!(
        r.rows[1].iter().map(Value::sql_literal).collect::<Vec<_>>(),
        ["7", "2.5", "FALSE", "'1.5'"]
    );
    assert_eq!(
        row(
            &mut db,
            "SELECT CAST(1.9 AS INTEGER), CAST(-1.9 AS INTEGER)"
        ),
        "1 -1"
    );
}

#[test]
fn like_and_escape() {
    let mut db = db();
    for (expr, want) in [
        ("'100%' LIKE '100!%' ESCAPE '!'", "TRUE"),
        ("'100x' LIKE '100!%' ESCAPE '!'", "FALSE"),
        ("'a_b' LIKE 'a\\_b' ESCAPE '\\'", "TRUE"),
        ("'axb' NOT LIKE 'a\\_b' ESCAPE '\\'", "TRUE"),
        ("'a!' LIKE 'a!!' ESCAPE '!'", "TRUE"),
        ("'a' LIKE 'a!' ESCAPE '!'", "FALSE"),
        ("NULL LIKE 'a' ESCAPE '!'", "NULL"),
        ("'' LIKE ''", "TRUE"),
        ("'' LIKE '%'", "TRUE"),
        ("'abcbd' LIKE '%b%d'", "TRUE"),
        ("'a%c' LIKE 'a%d%'", "FALSE"),
        ("42 LIKE '4%'", "TRUE"),
        ("'日本語' LIKE '__語'", "TRUE"),
    ] {
        assert_eq!(row(&mut db, &format!("SELECT {expr}")), want, "{expr}");
    }
    assert!(db.execute("SELECT 'a' LIKE 'a' ESCAPE 'xy'").is_err());
    // Quadratic matching on this took gigabytes and minutes.
    let text = Value::Text("a".repeat(200_000));
    let pattern = Value::Text(format!("%{}b", "a".repeat(50)));
    let r = db
        .execute_params("SELECT ? LIKE ?", &[text, pattern])
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Boolean(false));
}

#[test]
fn update_and_delete_see_a_stable_table() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
    run(&mut db, "UPDATE t SET v = (SELECT max(v) FROM t) + 1");
    assert_eq!(ints(&mut db, "SELECT v FROM t"), vec![4, 4, 4]);
    run(&mut db, "UPDATE t SET v = id * 10");
    run(&mut db, "DELETE FROM t WHERE v < (SELECT avg(v) FROM t)");
    assert_eq!(ints(&mut db, "SELECT id FROM t ORDER BY id"), vec![2, 3]);
    run(&mut db, "INSERT INTO t SELECT id + 10, v FROM t");
    assert_eq!(ints(&mut db, "SELECT count(*) FROM t"), vec![4]);
    // Swapping unique keys is legal: uniqueness holds at commit.
    run(&mut db, "UPDATE t SET id = 25 - id");
    assert_eq!(
        ints(&mut db, "SELECT id FROM t ORDER BY id"),
        vec![12, 13, 22, 23]
    );
}

#[test]
fn unknown_columns_are_errors_on_empty_tables() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (a INTEGER)");
    for sql in [
        "SELECT nope FROM t",
        "SELECT a FROM t WHERE nope = 1",
        "SELECT a FROM t ORDER BY nope",
        "SELECT count(nope) FROM t",
        "UPDATE t SET a = nope",
        "DELETE FROM t WHERE nope",
        "SELECT a FROM t ORDER BY 2",
        "SELECT count(a, a) FROM t",
        "SELECT sum(*) FROM t",
        "SELECT 1 IN (SELECT 1, 2)",
        "CREATE TABLE u (a INTEGER CHECK (b > 1))",
        "CREATE TABLE u (a INTEGER DEFAULT (SELECT 1))",
    ] {
        assert!(db.execute(sql).is_err(), "accepted: {sql}");
    }
}

#[test]
fn aggregates_in_odd_places() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (g INTEGER, v INTEGER)");
    run(&mut db, "CREATE TABLE u (g INTEGER)");
    assert_eq!(
        row(&mut db, "SELECT count(*), sum(v), avg(v), min(v) FROM t"),
        "0 NULL NULL NULL"
    );
    assert_eq!(row(&mut db, "SELECT count(*) FROM t GROUP BY g"), "");
    run(
        &mut db,
        "INSERT INTO t VALUES (1, 5), (1, 6), (2, 7), (NULL, 1), (NULL, 2)",
    );
    run(&mut db, "INSERT INTO u VALUES (1), (1), (3)");
    // NULLs form one group.
    assert_eq!(
        row(&mut db, "SELECT g, sum(v) FROM t GROUP BY g ORDER BY g"),
        "NULL 3"
    );
    // Aggregate on the left of IN, and a subquery over a grouping column.
    assert_eq!(
        ints(
            &mut db,
            "SELECT g FROM t GROUP BY g HAVING count(*) IN (SELECT 1) ORDER BY g"
        ),
        vec![2]
    );
    assert_eq!(
        row(
            &mut db,
            "SELECT t.g, (SELECT count(*) FROM u WHERE u.g = t.g) FROM t \
             WHERE g = 1 GROUP BY t.g"
        ),
        "1 2"
    );
}

#[test]
fn nulls_sort_first_and_limits_behave() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (v INTEGER)");
    run(&mut db, "INSERT INTO t VALUES (2), (NULL), (1)");
    assert_eq!(row(&mut db, "SELECT v FROM t ORDER BY v"), "NULL");
    assert_eq!(
        row(&mut db, "SELECT v FROM t ORDER BY v DESC LIMIT 1 OFFSET 2"),
        "NULL"
    );
    assert_eq!(
        db.execute("SELECT v FROM t LIMIT -1").unwrap().rows.len(),
        3
    );
    assert_eq!(db.execute("SELECT v FROM t LIMIT 0").unwrap().rows.len(), 0);
}

#[test]
fn cte_is_visible_in_subqueries_and_shadows_tables() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (v INTEGER)");
    run(&mut db, "INSERT INTO t VALUES (1), (2), (3)");
    assert_eq!(
        ints(
            &mut db,
            "WITH m AS (SELECT avg(v) AS a FROM t) SELECT v FROM t WHERE v > (SELECT a FROM m)"
        ),
        vec![3]
    );
    run(&mut db, "CREATE TABLE s (v INTEGER)");
    run(&mut db, "INSERT INTO s VALUES (100)");
    assert_eq!(
        ints(
            &mut db,
            "WITH s AS (SELECT 2 AS v) SELECT v FROM t WHERE v IN (SELECT v FROM s)"
        ),
        vec![2]
    );
}

#[test]
fn subquery_results_are_not_confused_between_rows() {
    let mut db = db();
    run(&mut db, "CREATE TABLE a (id INTEGER PRIMARY KEY)");
    run(
        &mut db,
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
    );
    run(&mut db, "CREATE INDEX b_a ON b (a)");
    run(&mut db, "INSERT INTO a VALUES (1), (2), (3)");
    run(
        &mut db,
        "INSERT INTO b VALUES (1, 1, 10), (2, 1, 20), (3, 2, 5)",
    );
    assert_eq!(
        ints(
            &mut db,
            "SELECT (SELECT count(*) FROM b WHERE b.a = a.id) FROM a ORDER BY id"
        ),
        vec![2, 1, 0]
    );
    // Constant inner subquery inside a correlated one.
    assert_eq!(
        ints(
            &mut db,
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a = a.id \
             AND v = (SELECT max(v) FROM b))"
        ),
        vec![1]
    );
    // Correlated with the outermost query from two levels down.
    assert_eq!(
        ints(
            &mut db,
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b AS x WHERE x.v IN \
             (SELECT v FROM b AS y WHERE y.a = a.id AND y.v > 10))"
        ),
        vec![1]
    );
}

#[test]
fn joins_beyond_the_enumeration_limit() {
    let mut db = db();
    let mut from = String::new();
    let mut cond = Vec::new();
    for i in 0..12 {
        run(&mut db, &format!("CREATE TABLE j{i} (k INTEGER)"));
        run(
            &mut db,
            &format!("INSERT INTO j{i} VALUES (1), (2), (3), (4), (5), (6), (7), (8)"),
        );
        from.push_str(&format!("{}j{i}", if i > 0 { ", " } else { "" }));
        if i > 0 {
            cond.push(format!("j{i}.k = j{}.k", i - 1));
        }
    }
    // As a cross product this is 8^12 rows.
    let sql = format!("SELECT count(*) FROM {from} WHERE {}", cond.join(" AND "));
    assert_eq!(ints(&mut db, &sql), vec![8]);
    let many: Vec<String> = (0..80).map(|i| format!("j0 AS x{i}")).collect();
    assert!(db
        .execute(&format!("SELECT 1 FROM {}", many.join(", ")))
        .is_err());
}

#[test]
fn deep_nesting_is_an_error_not_a_stack_overflow() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (a INTEGER)");
    run(&mut db, "INSERT INTO t VALUES (1)");
    let n = 50_000;
    for sql in [
        format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n)),
        format!("SELECT {}1", "-".repeat(n).replace("-", "- ")),
        format!("SELECT {}1", "NOT ".repeat(n)),
        format!("SELECT 1{}", " + 1".repeat(n)),
        format!("SELECT 1 WHERE 1{}", " OR 1".repeat(n)),
        format!("SELECT 1{}", " UNION ALL SELECT 1".repeat(n)),
        format!("SELECT {}1{}", "(SELECT ".repeat(n), ")".repeat(n)),
        format!(
            "SELECT * FROM {}t{}",
            "(SELECT * FROM ".repeat(n),
            ")".repeat(n)
        ),
        format!(
            "SELECT {}1{}",
            "CASE WHEN 1 THEN ".repeat(n),
            " END".repeat(n)
        ),
        format!("SELECT {}1{}", "abs(".repeat(n), ")".repeat(n)),
        format!("SELECT 1{}", " IS NULL".repeat(n)),
        format!("SELECT * FROM t{}", " JOIN t ON 1".repeat(n)),
        format!("{}SELECT 1", "EXPLAIN ".repeat(n)),
    ] {
        assert!(db.execute(&sql).is_err(), "accepted {}", &sql[..40]);
    }
    // What is accepted must also run.
    let nest = |open: &str, close: &str, n: usize| {
        format!("SELECT {}1{}", open.repeat(n), close.repeat(n))
    };
    assert_eq!(row(&mut db, &nest("(", ")", 30)), "1");
    assert_eq!(row(&mut db, &nest("(SELECT ", ")", 20)), "1");
    assert_eq!(
        row(&mut db, &format!("SELECT 1{}", " + 1".repeat(390))),
        "391"
    );
    let ors: Vec<String> = (0..390).map(|i| format!("a = {i}")).collect();
    assert_eq!(
        row(
            &mut db,
            &format!("SELECT a FROM t WHERE {}", ors.join(" OR "))
        ),
        "1"
    );
}

#[test]
fn parser_survives_token_soup() {
    const WORDS: [&str; 64] = [
        "SELECT", "FROM", "WHERE", "t", "a", "1", "(", ")", ",", "*", "+", "-", "'x'", "NULL",
        "JOIN", "LEFT", "ON", "GROUP", "BY", "HAVING", "ORDER", "LIMIT", "UNION", "ALL", "WITH",
        "AS", "CASE", "WHEN", "THEN", "ELSE", "END", "NOT", "IN", "BETWEEN", "AND", "OR", "LIKE",
        "ESCAPE", "EXISTS", "CAST", "INTEGER", ".", ";", "INSERT", "INTO", "VALUES", "UPDATE",
        "SET", "DELETE", "CREATE", "TABLE", "INDEX", "UNIQUE", "PRIMARY", "KEY", "DROP", "?", "=",
        "<>", "||", "x'00'", "\"q\"", "DISTINCT", "count",
    ];
    let mut seed = 0x51ed_2701u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as usize
    };
    let mut db = db();
    run(&mut db, "CREATE TABLE t (a INTEGER)");
    let mut parsed = 0;
    for _ in 0..60_000 {
        let n = 1 + next() % 14;
        let mut words: Vec<&str> = vec!["SELECT", "a", "FROM", "t"];
        words.truncate(next() % 5);
        words.extend((0..n).map(|_| WORDS[next() % WORDS.len()]));
        let sql = words.join(" ");
        if let Ok(stmt) = parse_statement(&sql) {
            parsed += 1;
            // Printing and reading back is the identity, and running is safe.
            let text = stmt.to_string();
            let again = parse_statement(&text).unwrap_or_else(|e| panic!("{sql} -> {text}: {e}"));
            assert_eq!(again.to_string(), text, "{sql}");
            let _ = db.execute(&sql);
            let _ = db.execute("ROLLBACK");
        }
    }
    assert!(parsed > 500, "only {parsed} statements parsed");
    // NOT binds looser than comparison; the printed form has to keep that.
    let e = parse_expression("(NOT (1)) = 2").unwrap();
    assert_eq!(parse_expression(&e.to_string()).unwrap(), e);
}

#[test]
fn dump_reloads_with_foreign_keys_and_special_values() {
    let dir = std::env::temp_dir().join(format!("siltdb-dump-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
    for f in ["a.db", "a.db.wal", "b.db", "b.db.wal"] {
        let _ = std::fs::remove_file(path(f));
    }
    let shell = |db: &str, input: &str| {
        use std::io::Write;
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_siltdb"))
            .arg(path(db))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "stderr from {db}");
        String::from_utf8(out.stdout).unwrap()
    };
    std::fs::write(
        path("in.csv"),
        "id,note\n5,\"two\nlines, \"\"quoted\"\"\"\n",
    )
    .unwrap();
    shell(
        "a.db",
        &format!(
            "CREATE TABLE zparent (id INTEGER PRIMARY KEY, note TEXT);\n\
             CREATE TABLE achild (id INTEGER, p INTEGER REFERENCES zparent(id), r REAL, i INTEGER);\n\
             .import {} zparent --header\n\
             INSERT INTO zparent VALUES (1, 'it''s; -- fine');\n\
             INSERT INTO achild VALUES (1, 5, 9e999, -9223372036854775808);\n\
             BEGIN;\nINSERT INTO zparent VALUES (7, 'never committed');\n",
            path("in.csv")
        ),
    );
    let dump = |text: String| -> String {
        text.lines()
            .filter(|l| !l.starts_with("SiltDB") && !l.starts_with("Type"))
            .map(|l| l.trim_start_matches("siltdb> "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first = dump(shell("a.db", ".dump\n"));
    assert!(first.contains("two\nlines, \"quoted\""), "{first}");
    // Closing the shell does not commit an open transaction.
    assert!(!first.contains("never committed"), "{first}");
    shell("b.db", &first);
    assert_eq!(dump(shell("b.db", ".dump\n")), first);
}

#[test]
fn star_lists_columns_in_from_order() {
    let mut db = db();
    run(&mut db, "CREATE TABLE a (x INTEGER)");
    run(&mut db, "CREATE TABLE b (y INTEGER, x INTEGER)");
    run(&mut db, "CREATE TABLE c (z INTEGER PRIMARY KEY)");
    run(&mut db, "INSERT INTO a VALUES (1)");
    run(&mut db, "INSERT INTO b VALUES (2, 1)");
    run(&mut db, "INSERT INTO c VALUES (2), (3), (4), (5), (6), (7)");
    assert_eq!(row(&mut db, "SELECT * FROM a, b"), "1 2 1");
    assert_eq!(row(&mut db, "SELECT * FROM b, a"), "2 1 1");
    assert_eq!(
        row(
            &mut db,
            "SELECT * FROM c JOIN b ON c.z = b.y JOIN a ON a.x = b.x"
        ),
        "2 2 1 1"
    );
    assert_eq!(
        row(&mut db, "SELECT b.*, c.*, a.* FROM c, a, b WHERE c.z = b.y"),
        "2 1 2 1"
    );
    run(&mut db, "CREATE TABLE d (p INTEGER, q INTEGER, r INTEGER)");
    run(&mut db, "INSERT INTO d SELECT * FROM a CROSS JOIN b");
    assert_eq!(row(&mut db, "SELECT p, q, r FROM d"), "1 2 1");
    // Duplicate names in a derived table are fine until one is referenced.
    assert_eq!(
        row(&mut db, "SELECT * FROM (SELECT a.x, b.x FROM a, b) AS s"),
        "1 1"
    );
    assert!(db
        .execute("SELECT s.x FROM (SELECT a.x, b.x FROM a, b) AS s")
        .is_err());
}

#[test]
fn syntax_that_used_to_be_rejected() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER, \"order\" VARCHAR(10), n DECIMAL(8, 2), \
         CONSTRAINT pk PRIMARY KEY (id), CONSTRAINT pos CHECK (n > 0))",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 'x', 2.5), (2, 'x', 1)");
    assert!(db.execute("INSERT INTO t VALUES (1, 'y', 1)").is_err());
    assert!(db.execute("INSERT INTO t VALUES (3, 'y', -1)").is_err());
    assert_eq!(
        row(&mut db, "SELECT \"order\", t.\"order\" FROM t"),
        "'x' 'x'"
    );
    assert_eq!(
        ints(&mut db, "SELECT DISTINCT * FROM t ORDER BY n"),
        vec![2, 1]
    );
    for sql in [
        "SELECT id FROM t ORDER BY 2, n",
        "SELECT id FROM t LIMIT 'abc'",
        "WITH c (a, b) AS (SELECT 1) SELECT * FROM c",
    ] {
        assert!(db.execute(sql).is_err(), "accepted: {sql}");
    }
    run(&mut db, "CREATE TABLE z (r REAL)");
    run(&mut db, "INSERT INTO z VALUES (0.0), (-0.0)");
    assert!(db.execute("CREATE UNIQUE INDEX z_r ON z (r)").is_err());
}
