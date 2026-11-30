use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};

fn db() -> Database<MemVfs> {
    Database::with_vfs(MemVfs::new(), "features.db", Some(64)).unwrap()
}

#[test]
fn index_is_used_and_explained() {
    let mut db = db();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)")
        .unwrap();
    db.execute("ANALYZE").unwrap();
    let plan = db.execute("EXPLAIN SELECT * FROM t WHERE id = 2").unwrap();
    let text = plan
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("using index"), "{text}");
    let analyzed = db
        .execute("EXPLAIN ANALYZE SELECT * FROM t WHERE id = 2")
        .unwrap();
    let text = analyzed
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("actual rows"), "{text}");
}

#[test]
fn foreign_keys_restrict() {
    let mut db = db();
    db.execute("CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    db.execute("CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id))")
        .unwrap();
    db.execute("INSERT INTO p VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    db.execute("INSERT INTO c VALUES (10, 1)").unwrap();
    assert!(db.execute("INSERT INTO c VALUES (11, 9)").is_err());
    assert!(db.execute("DELETE FROM p WHERE id = 1").is_err());
    assert!(db.execute("UPDATE p SET id = 5 WHERE id = 1").is_err());
    db.execute("DELETE FROM c WHERE id = 10").unwrap();
    db.execute("DELETE FROM p WHERE id = 1").unwrap();
    let r = db.execute("SELECT count(*) FROM p").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
}

#[test]
fn three_valued_logic() {
    let mut db = db();
    let r = db
        .execute("SELECT NULL = NULL, NULL AND FALSE, NULL OR TRUE, NOT NULL")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Null);
    assert_eq!(r.rows[0][1], Value::Boolean(false));
    assert_eq!(r.rows[0][2], Value::Boolean(true));
    assert_eq!(r.rows[0][3], Value::Null);
    let r = db
        .execute("SELECT 1 IN (2, NULL), 3 NOT IN (1, 2)")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Null);
    assert_eq!(r.rows[0][1], Value::Boolean(true));
}

#[test]
fn hidden_order_by_columns() {
    let mut db = db();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, score INTEGER)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 'a', 30), (2, 'b', 10), (3, 'c', 20)")
        .unwrap();
    let r = db
        .execute("SELECT name FROM t ORDER BY score DESC")
        .unwrap();
    let names: Vec<String> = r
        .rows
        .iter()
        .map(|row| row[0].as_text().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["a", "c", "b"]);
}

#[test]
fn aggregate_edge_cases() {
    let mut db = db();
    db.execute("CREATE TABLE t (g INTEGER, v INTEGER)").unwrap();
    let r = db
        .execute("SELECT count(*), sum(v), avg(v), min(v), max(v) FROM t")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(0));
    assert_eq!(r.rows[0][1], Value::Null);
    assert_eq!(r.rows[0][2], Value::Null);
    db.execute("INSERT INTO t VALUES (1, NULL), (1, 2), (2, 3)")
        .unwrap();
    let r = db
        .execute("SELECT g, count(*), count(v), sum(v) FROM t GROUP BY g ORDER BY g")
        .unwrap();
    assert_eq!(
        r.rows[0],
        vec![
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(1),
            Value::Integer(2)
        ]
    );
    assert!(db.execute("SELECT * FROM t GROUP BY g").is_err());
    let r = db
        .execute("SELECT * FROM t GROUP BY g, v ORDER BY g, v")
        .unwrap();
    assert_eq!(r.rows.len(), 3);
    let r = db
        .execute("SELECT g FROM t GROUP BY g ORDER BY sum(v) DESC")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(2));
    let r = db
        .execute("SELECT count(*) FROM t HAVING count(*) > 0")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(3));
    let r = db.execute("SELECT 1 FROM t HAVING count(*) > 100").unwrap();
    assert!(r.rows.is_empty());
}

#[test]
fn external_sort_spills() {
    let mut db = db();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    let mut insert = db.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
    for i in 0..4_300i64 {
        let v = (i * 7919) % 4300;
        insert
            .bind_all(&[Value::Integer(i), Value::Integer(v)])
            .unwrap();
        insert.execute(&mut db).unwrap();
    }
    db.execute("COMMIT").unwrap();
    let r = db
        .execute("SELECT v FROM t ORDER BY v DESC, id DESC LIMIT 5")
        .unwrap();
    let vals: Vec<i64> = r.rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
    assert_eq!(vals, vec![4299, 4298, 4297, 4296, 4295]);
}

#[test]
fn prepared_parameters_require_binding() {
    let mut db = db();
    let mut stmt = db.prepare("SELECT ? + ?").unwrap();
    assert_eq!(stmt.parameter_count(), 2);
    assert!(stmt.query(&mut db).is_err());
    stmt.bind(0, Value::Integer(4)).unwrap();
    assert!(stmt.query(&mut db).is_err());
    stmt.bind(1, Value::Integer(5)).unwrap();
    let r = stmt.query(&mut db).unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(9));
    assert!(stmt.bind(2, Value::Integer(1)).is_err());
}

#[test]
fn qualified_order_by_uses_input_scope() {
    let mut db = db();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)")
        .unwrap();
    db.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, aid INTEGER, w INTEGER)")
        .unwrap();
    db.execute("INSERT INTO a VALUES (1, 1), (2, 2), (3, 4), (4, 4)")
        .unwrap();
    db.execute("INSERT INTO b VALUES (10, 1, 7), (11, 2, 8), (12, 3, 9), (13, 4, 10)")
        .unwrap();
    let r = db
        .execute(
            "SELECT a.id, b.id, b.w FROM a JOIN b ON a.id = b.aid WHERE a.x > 3 ORDER BY a.id, b.id",
        )
        .unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], Value::Integer(3));
    assert_eq!(r.rows[0][1], Value::Integer(12));
    assert_eq!(r.rows[1][0], Value::Integer(4));
    assert_eq!(r.rows[1][1], Value::Integer(13));
    let r = db
        .execute(
            "SELECT a.x, count(*) FROM a JOIN b ON a.id = b.aid GROUP BY a.x HAVING a.x > 3 ORDER BY a.x",
        )
        .unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0], Value::Integer(4));
    assert_eq!(r.rows[0][1], Value::Integer(2));
    let r = db
        .execute("SELECT x.id, y.id FROM a x JOIN a y ON x.id = y.id ORDER BY x.id, y.id")
        .unwrap();
    assert_eq!(r.rows.len(), 4);
    assert_eq!(r.rows[0], vec![Value::Integer(1), Value::Integer(1)]);
    let r = db
        .execute("SELECT a.id, b.id FROM a JOIN b ON a.id = b.aid ORDER BY b.id DESC, a.id")
        .unwrap();
    assert_eq!(r.rows[0][1], Value::Integer(13));
    let r = db
        .execute("SELECT a.id, b.w FROM a JOIN b ON a.id = b.aid ORDER BY a.x + b.w DESC")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(4));
}

#[test]
fn join_methods_are_selected() {
    let mut db = db();
    db.execute("CREATE TABLE l (id INTEGER PRIMARY KEY, k INTEGER)")
        .unwrap();
    db.execute("CREATE TABLE r (id INTEGER PRIMARY KEY, k INTEGER, v INTEGER)")
        .unwrap();
    db.execute("CREATE INDEX r_k ON r (k)").unwrap();
    db.execute("BEGIN").unwrap();
    let mut ins_l = db.prepare("INSERT INTO l VALUES (?, ?)").unwrap();
    for i in 0..5i64 {
        ins_l
            .bind_all(&[Value::Integer(i), Value::Integer(i)])
            .unwrap();
        ins_l.execute(&mut db).unwrap();
    }
    let mut ins_r = db.prepare("INSERT INTO r VALUES (?, ?, ?)").unwrap();
    for i in 0..600i64 {
        ins_r
            .bind_all(&[Value::Integer(i), Value::Integer(i % 5), Value::Integer(i)])
            .unwrap();
        ins_r.execute(&mut db).unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("ANALYZE").unwrap();
    let plan = db
        .execute("EXPLAIN SELECT l.id, r.id FROM l JOIN r ON l.k = r.k")
        .unwrap();
    let text = plan
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("index nested loop"), "{text}");

    db.execute("CREATE TABLE m1 (id INTEGER PRIMARY KEY, k INTEGER)")
        .unwrap();
    db.execute("CREATE TABLE m2 (id INTEGER PRIMARY KEY, k INTEGER)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    let mut i1 = db.prepare("INSERT INTO m1 VALUES (?, ?)").unwrap();
    let mut i2 = db.prepare("INSERT INTO m2 VALUES (?, ?)").unwrap();
    for i in 0..600i64 {
        i1.bind_all(&[Value::Integer(i), Value::Integer(i)])
            .unwrap();
        i1.execute(&mut db).unwrap();
        i2.bind_all(&[Value::Integer(i), Value::Integer(i % 600)])
            .unwrap();
        i2.execute(&mut db).unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("ANALYZE").unwrap();
    let plan = db
        .execute("EXPLAIN SELECT m1.id, m2.id FROM m1 JOIN m2 ON m1.k = m2.k")
        .unwrap();
    let text = plan
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("merge"), "{text}");

    db.execute("CREATE TABLE h1 (id INTEGER PRIMARY KEY, k INTEGER)")
        .unwrap();
    db.execute("CREATE TABLE h2 (id INTEGER PRIMARY KEY, k INTEGER)")
        .unwrap();
    db.execute("INSERT INTO h1 VALUES (1, 1), (2, 2)").unwrap();
    db.execute("INSERT INTO h2 VALUES (1, 1), (2, 2)").unwrap();
    let plan = db
        .execute("EXPLAIN SELECT h1.id, h2.id FROM h1 JOIN h2 ON h1.k = h2.k")
        .unwrap();
    let text = plan
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("hash"), "{text}");
}

#[test]
fn vacuum_reclaims_old_versions() {
    let mut db = db();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    for i in 0..100 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[Value::Integer(i), Value::Integer(0)],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("UPDATE t SET v = v + 1").unwrap();
    let reclaimed = db.vacuum().unwrap();
    assert!(reclaimed >= 100, "reclaimed {reclaimed}");
    let r = db.execute("SELECT sum(v) FROM t").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(100));
    let r = db.execute("SELECT count(*) FROM t WHERE id = 50").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
}

#[test]
fn numeric_types_join_and_count_distinct() {
    let mut db = db();
    db.execute("CREATE TABLE i (id INTEGER)").unwrap();
    db.execute("CREATE TABLE r (x REAL)").unwrap();
    db.execute("INSERT INTO i VALUES (1), (2)").unwrap();
    db.execute("INSERT INTO r VALUES (1.0), (2.0)").unwrap();
    let r = db
        .execute("SELECT count(*) FROM i JOIN r ON i.id = r.x")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(2));
    let r = db
        .execute(
            "SELECT count(DISTINCT v) FROM (SELECT id AS v FROM i UNION ALL SELECT x FROM r) AS u",
        )
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(2));
    db.execute("CREATE TABLE p (id REAL PRIMARY KEY)").unwrap();
    db.execute("CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id))")
        .unwrap();
    db.execute("INSERT INTO p VALUES (1.0)").unwrap();
    db.execute("INSERT INTO c VALUES (1, 1)").unwrap();
}
