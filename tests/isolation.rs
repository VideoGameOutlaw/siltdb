use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, Value};

fn setup() -> Database<MemVfs> {
    let mut db = Database::with_vfs(MemVfs::new(), "iso.db", Some(32)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
    db
}

fn count(db: &mut Database<MemVfs>, txn: u64) -> i64 {
    let r = db.execute_in(txn, "SELECT count(*) FROM t").unwrap();
    r.rows[0][0].as_i64().unwrap()
}

#[test]
fn dirty_read_is_impossible() {
    let mut db = setup();
    let a = db.begin_transaction().unwrap();
    db.execute_in(a, "INSERT INTO t VALUES (3, 30)").unwrap();
    let b = db.begin_transaction().unwrap();
    assert_eq!(count(&mut db, b), 2);
    db.commit_transaction(a).unwrap();
    assert_eq!(count(&mut db, b), 2);
    db.commit_transaction(b).unwrap();
    let fresh = db.execute("SELECT count(*) FROM t").unwrap();
    assert_eq!(fresh.rows[0][0], Value::Integer(3));
}

#[test]
fn repeatable_reads() {
    let mut db = setup();
    let a = db.begin_transaction().unwrap();
    let first = db.execute_in(a, "SELECT v FROM t WHERE id = 1").unwrap();
    let b = db.begin_transaction().unwrap();
    db.execute_in(b, "UPDATE t SET v = 99 WHERE id = 1")
        .unwrap();
    db.commit_transaction(b).unwrap();
    let second = db.execute_in(a, "SELECT v FROM t WHERE id = 1").unwrap();
    assert_eq!(first.rows, second.rows);
    assert_eq!(first.rows[0][0], Value::Integer(10));
    db.commit_transaction(a).unwrap();
    let third = db.execute("SELECT v FROM t WHERE id = 1").unwrap();
    assert_eq!(third.rows[0][0], Value::Integer(99));
}

#[test]
fn first_committer_wins_on_lost_update() {
    let mut db = setup();
    let a = db.begin_transaction().unwrap();
    let b = db.begin_transaction().unwrap();
    db.execute_in(a, "UPDATE t SET v = v + 1 WHERE id = 1")
        .unwrap();
    db.execute_in(b, "UPDATE t SET v = v + 1 WHERE id = 1")
        .unwrap();
    db.commit_transaction(a).unwrap();
    let err = db.commit_transaction(b).unwrap_err();
    assert!(matches!(err, siltdb::DbError::SerializationFailure));
    db.rollback_transaction(b).unwrap();
    let r = db.execute("SELECT v FROM t WHERE id = 1").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(11));
}

#[test]
fn phantom_reads_are_stable_but_predicate_skew_is_allowed() {
    let mut db = setup();
    let a = db.begin_transaction().unwrap();
    assert_eq!(count(&mut db, a), 2);
    let b = db.begin_transaction().unwrap();
    db.execute_in(b, "INSERT INTO t VALUES (3, 30)").unwrap();
    db.commit_transaction(b).unwrap();
    // Snapshot isolation keeps the repeated read stable.
    assert_eq!(count(&mut db, a), 2);
    db.commit_transaction(a).unwrap();

    // Write skew: both transactions read A+B = 2, then each zeroes a
    // different row. No row conflicts, so both commit. Snapshot isolation
    // permits this; the engine does not claim serializability.
    db.execute("UPDATE t SET v = 1 WHERE id IN (1, 2)").unwrap();
    let c = db.begin_transaction().unwrap();
    let d = db.begin_transaction().unwrap();
    db.execute_in(c, "UPDATE t SET v = 0 WHERE id = 1").unwrap();
    db.execute_in(d, "UPDATE t SET v = 0 WHERE id = 2").unwrap();
    db.commit_transaction(c).unwrap();
    db.commit_transaction(d).unwrap();
    let r = db
        .execute("SELECT sum(v) FROM t WHERE id IN (1, 2)")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(0));

    // Phantom inserts: each transaction sees the same predicate result, then
    // inserts a new matching row. Both commits succeed; snapshot isolation
    // allows this predicate-level anomaly.
    let e = db.begin_transaction().unwrap();
    let f = db.begin_transaction().unwrap();
    db.execute_in(e, "INSERT INTO t VALUES (4, 40)").unwrap();
    db.execute_in(f, "INSERT INTO t VALUES (5, 50)").unwrap();
    db.commit_transaction(e).unwrap();
    db.commit_transaction(f).unwrap();
    let r = db
        .execute("SELECT count(*) FROM t WHERE v IN (40, 50)")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(2));
}

#[test]
fn concurrent_unique_violation_is_caught() {
    let mut db = setup();
    let a = db.begin_transaction().unwrap();
    let b = db.begin_transaction().unwrap();
    db.execute_in(a, "INSERT INTO t VALUES (3, 30)").unwrap();
    db.commit_transaction(a).unwrap();
    db.execute_in(b, "INSERT INTO t VALUES (3, 40)").unwrap();
    let err = db.commit_transaction(b).unwrap_err();
    assert!(matches!(err, siltdb::DbError::DuplicateKey(_)));
    db.rollback_transaction(b).unwrap();
    let r = db.execute("SELECT count(*) FROM t WHERE id = 3").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
}

#[test]
fn foreign_keys_use_latest_committed_state() {
    let mut db = Database::with_vfs(MemVfs::new(), "fk.db", Some(16)).unwrap();
    db.execute("CREATE TABLE p (id INTEGER PRIMARY KEY)")
        .unwrap();
    db.execute("CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id))")
        .unwrap();
    db.execute("INSERT INTO p VALUES (1)").unwrap();

    // A parent inserted by another transaction becomes visible for validation
    // even though the child transaction's snapshot predates it.
    let a = db.begin_transaction().unwrap();
    let b = db.begin_transaction().unwrap();
    db.execute_in(a, "INSERT INTO p VALUES (2)").unwrap();
    db.commit_transaction(a).unwrap();
    db.execute_in(b, "INSERT INTO c VALUES (10, 2)").unwrap();
    db.commit_transaction(b).unwrap();

    // Deleting a parent after the child transaction started must make the
    // child insert fail: validation uses the latest committed parent state.
    let c = db.begin_transaction().unwrap();
    let d = db.begin_transaction().unwrap();
    db.execute_in(c, "DELETE FROM p WHERE id = 1").unwrap();
    db.commit_transaction(c).unwrap();
    db.execute_in(d, "INSERT INTO c VALUES (11, 1)").unwrap();
    let err = db.commit_transaction(d).unwrap_err();
    assert!(matches!(err, siltdb::DbError::ConstraintViolation(_)));
    db.rollback_transaction(d).unwrap();
    let r = db.execute("SELECT count(*) FROM c").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
}
