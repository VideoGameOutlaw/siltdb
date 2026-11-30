use siltdb::sql::parse_statement;

fn roundtrip(sql: &str) {
    let stmt = parse_statement(sql).unwrap_or_else(|e| panic!("parse {sql}: {e}"));
    let printed = stmt.to_string();
    let reparsed = parse_statement(&printed)
        .unwrap_or_else(|e| panic!("reparse [{printed}] from [{sql}]: {e}"));
    assert_eq!(stmt, reparsed, "round trip changed AST for [{sql}]");
}

#[test]
fn roundtrip_statement_forms() {
    let cases = [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER DEFAULT 0, score REAL, ok BOOLEAN, payload BLOB)",
        "CREATE TABLE IF NOT EXISTS t (a INTEGER, b TEXT, PRIMARY KEY (a, b), UNIQUE (b), CHECK (a > 0), FOREIGN KEY (b) REFERENCES p (x))",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx ON users (name, age)",
        "DROP TABLE IF EXISTS users",
        "DROP INDEX idx",
        "INSERT INTO t (a, b) VALUES (1, 'x'), (2, NULL)",
        "INSERT INTO t SELECT * FROM u WHERE a > 2",
        "UPDATE t SET a = a + 1, b = 'z' WHERE a < 10",
        "DELETE FROM t WHERE a IS NOT NULL",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "EXPLAIN SELECT * FROM t",
        "EXPLAIN ANALYZE SELECT count(*) FROM t",
        "ANALYZE t",
        "SELECT * FROM t",
        "WITH x AS (SELECT a FROM t) SELECT * FROM x",
        "SELECT a, b AS bee, a + b * 2 FROM t WHERE a IN (1, 2, 3) AND b NOT LIKE 'z%' ORDER BY a DESC LIMIT 10 OFFSET 2",
        "SELECT DISTINCT u.name FROM users AS u LEFT JOIN orders AS o ON u.id = o.user_id WHERE o.id IS NULL",
        "SELECT count(*), sum(x), avg(x) FROM t GROUP BY y HAVING count(*) > 1",
        "SELECT a FROM t UNION ALL SELECT b FROM u",
        "SELECT (SELECT max(x) FROM t), EXTRACTED FROM (SELECT 1 AS EXTRACTED) q",
        "SELECT CASE WHEN a > 0 THEN 'p' ELSE 'n' END FROM t",
        "SELECT CAST(a AS REAL), -a, NOT a = 1 FROM t",
        "SELECT EXISTS (SELECT 1 FROM t WHERE t.a = u.a) FROM u",
        "SELECT * FROM t WHERE a BETWEEN 1 AND 9 OR b = 'x'",
        "SELECT x'00ff', TRUE, FALSE, NULL FROM t",
        "SELECT * FROM (SELECT a FROM t) AS s",
    ];
    for sql in cases {
        roundtrip(sql);
    }
}

#[test]
fn error_spans_point_at_problem() {
    let err = parse_statement("SELECT FROM").unwrap_err();
    match err {
        siltdb::DbError::ParseError { position, .. } => assert!(position > 0),
        other => panic!("wrong error {other:?}"),
    }
    assert!(parse_statement("SELECT (1 + )").is_err());
    assert!(parse_statement("CREATE TABLE t (a NOTATYPE)").is_err());
    assert!(parse_statement("SELECT * FROM t WHERE").is_err());
}

#[test]
fn never_panics_on_noise() {
    let mut seed = 0x1234_5678_9abc_def0u64;
    let alphabet = b" SELECTFROMWHERE()*,.;'\"?<>=+-/%abc123\n\t";
    for _ in 0..4000 {
        let mut bytes = Vec::new();
        let len = (next(&mut seed) % 80) as usize;
        for _ in 0..len {
            let idx = (next(&mut seed) as usize) % alphabet.len();
            bytes.push(alphabet[idx]);
        }
        let text = String::from_utf8_lossy(&bytes);
        let _ = parse_statement(&text);
    }
}

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}
