use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};

fn db() -> Database<MemVfs> {
    Database::with_vfs(MemVfs::new(), "test.db", Some(32)).unwrap()
}

fn rows(db: &mut Database<MemVfs>, sql: &str) -> Vec<Vec<Value>> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
}

#[test]
fn crud_roundtrip() {
    let mut db = db();
    db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)")
        .unwrap();
    db.execute("INSERT INTO users VALUES (1, 'Ada', 36), (2, 'Linus', 54)")
        .unwrap();
    let r = rows(&mut db, "SELECT name, age FROM users ORDER BY id");
    assert_eq!(
        r,
        vec![
            vec![Value::Text("Ada".into()), Value::Integer(36)],
            vec![Value::Text("Linus".into()), Value::Integer(54)],
        ]
    );
    db.execute("UPDATE users SET age = age + 1 WHERE name = 'Ada'")
        .unwrap();
    let r = rows(&mut db, "SELECT age FROM users WHERE id = 1");
    assert_eq!(r, vec![vec![Value::Integer(37)]]);
    db.execute("DELETE FROM users WHERE id = 2").unwrap();
    let r = rows(&mut db, "SELECT count(*) FROM users");
    assert_eq!(r, vec![vec![Value::Integer(1)]]);
}

#[test]
fn joins_aggregates_subqueries() {
    let mut db = db();
    db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    db.execute("CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, amount REAL)")
        .unwrap();
    db.execute("INSERT INTO users VALUES (1, 'a'), (2, 'b'), (3, 'c')")
        .unwrap();
    db.execute("INSERT INTO orders VALUES (1, 1, 10.0), (2, 1, 5.5), (3, 2, 7.0)")
        .unwrap();
    let r = rows(
        &mut db,
        "SELECT u.name, sum(o.amount) AS total FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.name ORDER BY u.name",
    );
    assert_eq!(r.len(), 3);
    assert_eq!(r[0][0], Value::Text("a".into()));
    assert_eq!(r[0][1], Value::Real(15.5));
    assert_eq!(r[2][1], Value::Null);
    let r = rows(
        &mut db,
        "SELECT name FROM users WHERE id IN (SELECT user_id FROM orders) ORDER BY name",
    );
    assert_eq!(r.len(), 2);
    let r = rows(
        &mut db,
        "SELECT name FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id) ORDER BY name",
    );
    assert_eq!(r.len(), 2);
    let r = rows(
        &mut db,
        "WITH big AS (SELECT user_id, sum(amount) AS s FROM orders GROUP BY user_id) SELECT user_id FROM big WHERE s > 10",
    );
    assert_eq!(r, vec![vec![Value::Integer(1)]]);
}

#[test]
fn reopen_preserves_data() {
    let vfs = MemVfs::new();
    {
        let mut db = Database::with_vfs(vfs.clone(), "persist.db", Some(16)).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'one'), (2, 'two')")
            .unwrap();
        db.close().unwrap();
    }
    let mut db = Database::with_vfs(vfs, "persist.db", Some(16)).unwrap();
    let r = rows(&mut db, "SELECT v FROM t ORDER BY id");
    assert_eq!(
        r,
        vec![
            vec![Value::Text("one".into())],
            vec![Value::Text("two".into())],
        ]
    );
}

#[test]
fn constraints_are_enforced() {
    let mut db = db();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER CHECK (v > 0))")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 5)").unwrap();
    assert!(db.execute("INSERT INTO t VALUES (1, 6)").is_err());
    assert!(db.execute("INSERT INTO t VALUES (2, -1)").is_err());
    assert!(db.execute("INSERT INTO t VALUES (NULL, 5)").is_err());
    db.execute("INSERT INTO t VALUES (2, NULL)").unwrap();
    let r = rows(&mut db, "SELECT count(*) FROM t");
    assert_eq!(r, vec![vec![Value::Integer(2)]]);
}
