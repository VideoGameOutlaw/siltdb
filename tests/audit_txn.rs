//! Regression tests for transactions: statement atomicity, visibility through
//! indexes, concurrent writers, vacuum, and work that must not scale with the
//! size of the database.

use siltdb::storage::vfs::MemVfs;
use siltdb::{Database, DbError, Value};

fn db() -> Database<MemVfs> {
    Database::with_vfs(MemVfs::new(), "txn.db", Some(64)).unwrap()
}

fn run(db: &mut Database<MemVfs>, sql: &str) {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn ints(db: &mut Database<MemVfs>, sql: &str) -> Vec<i64> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect()
}

fn ints_in(db: &mut Database<MemVfs>, txn: u64, sql: &str) -> Vec<i64> {
    db.execute_in(txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect()
}

/// A failing statement inside a transaction undoes itself and nothing else,
/// also when it touched rows that earlier statements had already changed.
#[test]
fn failed_statement_restores_earlier_writes() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER CHECK (v < 100))",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
    run(&mut db, "BEGIN");
    run(&mut db, "UPDATE t SET v = v + 10");
    run(&mut db, "INSERT INTO t VALUES (4, 14)");
    run(&mut db, "DELETE FROM t WHERE id = 2");
    assert!(db.execute("UPDATE t SET v = v * 8").is_err());
    assert!(db
        .execute("INSERT INTO t VALUES (5, 50), (6, 600)")
        .is_err());
    assert!(db
        .execute("DELETE FROM t WHERE CAST(id || 'x' AS INTEGER) = 1")
        .is_err());
    assert_eq!(
        ints(&mut db, "SELECT v FROM t ORDER BY id"),
        vec![11, 13, 14]
    );
    run(&mut db, "COMMIT");
    assert_eq!(
        ints(&mut db, "SELECT v FROM t ORDER BY id"),
        vec![11, 13, 14]
    );
}

/// Index scans and index joins inside a transaction see its own writes. Joins
/// used to fail outright with an internal error.
#[test]
fn index_reads_overlay_own_writes() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE a (id INTEGER PRIMARY KEY, k INTEGER)",
    );
    run(
        &mut db,
        "CREATE TABLE b (id INTEGER PRIMARY KEY, k INTEGER)",
    );
    run(&mut db, "CREATE INDEX b_k ON b (k)");
    run(&mut db, "INSERT INTO a VALUES (1, 10), (2, 20)");
    run(&mut db, "INSERT INTO b VALUES (1, 10), (2, 20), (3, 20)");
    run(&mut db, "BEGIN");
    run(&mut db, "UPDATE b SET k = 10 WHERE id = 2");
    run(&mut db, "DELETE FROM b WHERE id = 1");
    run(&mut db, "INSERT INTO b VALUES (9, 10)");
    let sql = "SELECT b.id FROM a JOIN b ON a.k = b.k WHERE a.id = 1 ORDER BY 1";
    assert_eq!(ints(&mut db, sql), vec![2, 9]);
    assert_eq!(ints(&mut db, "SELECT id FROM b WHERE k = 20"), vec![3]);
    assert_eq!(
        ints(&mut db, "SELECT id FROM b WHERE id = 1"),
        Vec::<i64>::new()
    );
    run(&mut db, "UPDATE b SET k = 11 WHERE k = 10");
    assert_eq!(
        ints(&mut db, "SELECT id FROM b WHERE k = 11 ORDER BY id"),
        vec![2, 9]
    );
    run(&mut db, "ROLLBACK");
    assert_eq!(
        ints(&mut db, "SELECT id FROM b WHERE k = 20 ORDER BY id"),
        vec![2, 3]
    );
}

#[test]
fn old_snapshot_reads_old_versions_through_an_index_and_vacuum() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER)",
    );
    run(&mut db, "CREATE INDEX t_k ON t (k)");
    run(&mut db, "INSERT INTO t VALUES (1, 5), (2, 5), (3, 6)");
    let old = db.begin_transaction().unwrap();
    let new = db.begin_transaction().unwrap();
    db.execute_in(new, "UPDATE t SET k = 7 WHERE id = 1")
        .unwrap();
    db.execute_in(new, "DELETE FROM t WHERE id = 2").unwrap();
    db.execute_in(new, "INSERT INTO t VALUES (4, 5)").unwrap();
    db.commit_transaction(new).unwrap();
    assert_eq!(
        db.vacuum().unwrap(),
        0,
        "versions still visible were removed"
    );
    let by_k = "SELECT id FROM t WHERE k = 5 ORDER BY id";
    assert_eq!(ints_in(&mut db, old, by_k), vec![1, 2]);
    assert_eq!(
        ints_in(&mut db, old, "SELECT k FROM t WHERE id = 1"),
        vec![5]
    );
    db.rollback_transaction(old).unwrap();
    assert_eq!(ints(&mut db, by_k), vec![4]);
    assert_eq!(db.vacuum().unwrap(), 2);
    assert_eq!(ints(&mut db, by_k), vec![4]);
    // The freed slots are reused; no stale index entry may lead to them.
    run(&mut db, "INSERT INTO t VALUES (5, 99), (6, 99)");
    assert_eq!(ints(&mut db, by_k), vec![4]);
    assert_eq!(
        ints(&mut db, "SELECT id FROM t WHERE id = 2"),
        Vec::<i64>::new()
    );
}

#[test]
fn concurrent_writers_conflict() {
    let mut db = db();
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER UNIQUE)",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 1), (2, 2)");
    // Same row, update against update and update against delete.
    for second in [
        "UPDATE t SET v = 30 WHERE id = 1",
        "DELETE FROM t WHERE id = 1",
    ] {
        let a = db.begin_transaction().unwrap();
        let b = db.begin_transaction().unwrap();
        db.execute_in(a, "UPDATE t SET v = v + 10 WHERE id = 1")
            .unwrap();
        db.execute_in(b, second).unwrap();
        db.commit_transaction(a).unwrap();
        assert!(matches!(
            db.commit_transaction(b),
            Err(DbError::SerializationFailure)
        ));
        db.rollback_transaction(b).unwrap();
    }
    assert_eq!(ints(&mut db, "SELECT v FROM t WHERE id = 1"), vec![21]);
    // Same new unique value from two transactions, by insert and by update.
    for second in [
        "INSERT INTO t VALUES (8, 77)",
        "UPDATE t SET v = 77 WHERE id = 2",
    ] {
        let a = db.begin_transaction().unwrap();
        let b = db.begin_transaction().unwrap();
        db.execute_in(a, "INSERT INTO t VALUES (7, 77)").unwrap();
        db.execute_in(b, second).unwrap();
        db.commit_transaction(a).unwrap();
        assert!(matches!(
            db.commit_transaction(b),
            Err(DbError::DuplicateKey(_))
        ));
        db.rollback_transaction(b).unwrap();
        run(&mut db, "DELETE FROM t WHERE id = 7");
    }
    // A value freed in the same transaction can be reused.
    run(&mut db, "BEGIN");
    run(&mut db, "DELETE FROM t WHERE id = 2");
    run(&mut db, "INSERT INTO t VALUES (3, 2)");
    run(&mut db, "COMMIT");
}

/// Delete of a parent against insert of a child in another transaction.
#[test]
fn foreign_keys_hold_across_concurrent_transactions() {
    for parent_first in [true, false] {
        let mut db = db();
        run(&mut db, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
        run(
            &mut db,
            "CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p(id))",
        );
        run(&mut db, "INSERT INTO p VALUES (1), (2)");
        let a = db.begin_transaction().unwrap();
        let b = db.begin_transaction().unwrap();
        db.execute_in(a, "DELETE FROM p WHERE id = 1").unwrap();
        db.execute_in(b, "INSERT INTO c VALUES (1, 1)").unwrap();
        let (first, second) = if parent_first { (a, b) } else { (b, a) };
        db.commit_transaction(first).unwrap();
        assert!(matches!(
            db.commit_transaction(second),
            Err(DbError::ConstraintViolation(_))
        ));
        db.rollback_transaction(second).unwrap();
        let orphans = "SELECT count(*) FROM c LEFT JOIN p ON c.p = p.id WHERE p.id IS NULL";
        assert_eq!(ints(&mut db, orphans), vec![0]);
    }
}

#[test]
fn ddl_errors_leave_the_catalog_alone() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "ddl.db", Some(32)).unwrap();
    run(&mut db, "CREATE TABLE t (a INTEGER, s TEXT)");
    run(&mut db, "INSERT INTO t VALUES (1, 'x'), (1, 'y')");
    db.execute_params(
        "INSERT INTO t VALUES (3, ?)",
        &[Value::Text("k".repeat(3000))],
    )
    .unwrap();
    assert!(db.execute("CREATE UNIQUE INDEX t_a ON t (a)").is_err());
    // Fails half-way through building the tree.
    assert!(db.execute("CREATE INDEX t_s ON t (s)").is_err());
    assert!(db.catalog().index("t_s").is_none());
    run(&mut db, "BEGIN");
    assert!(db.execute("CREATE TABLE u (a INTEGER)").is_err());
    run(&mut db, "ROLLBACK");
    run(&mut db, "CREATE TABLE u (a INTEGER)");
    run(&mut db, "INSERT INTO u VALUES (1)");
    drop(db);
    let mut db = Database::with_vfs(vfs, "ddl.db", Some(32)).unwrap();
    assert_eq!(ints(&mut db, "SELECT count(*) FROM t"), vec![3]);
    assert_eq!(ints(&mut db, "SELECT a FROM u"), vec![1]);
    assert_eq!(db.catalog().tables.len(), 2);
}

/// Random interleaved transactions checked against a model that keeps every
/// committed state: each read sees its snapshot plus its own writes.
#[test]
fn interleaved_transactions_match_a_snapshot_model() {
    use std::collections::BTreeMap;
    type State = BTreeMap<i64, i64>;
    for seed0 in 1..=30u64 {
        let mut seed = seed0 * 104_729;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n) as i64
        };
        let mut db = db();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER)",
        );
        run(&mut db, "CREATE INDEX t_k ON t (k)");
        let mut committed = State::new();
        // Open transaction, its private state, and the state it started from.
        let mut open: Vec<(u64, State, State)> = Vec::new();
        for _ in 0..300 {
            let action = next(12);
            if open.len() < 3 && (open.is_empty() || action == 0) {
                let id = db.begin_transaction().unwrap();
                open.push((id, committed.clone(), committed.clone()));
                continue;
            }
            let who = next(open.len() as u64) as usize;
            let (id, key, val) = (open[who].0, next(12), next(5));
            match action {
                1 => {
                    let (id, mine, start) = open.remove(who);
                    // First committer wins on every row this one changed.
                    let mut merged = committed.clone();
                    let mut expect_ok = true;
                    for key in 0..12 {
                        if mine.get(&key) != start.get(&key) {
                            if committed.get(&key) != start.get(&key) {
                                expect_ok = false;
                            }
                            match mine.get(&key) {
                                Some(v) => merged.insert(key, *v),
                                None => merged.remove(&key),
                            };
                        }
                    }
                    match db.commit_transaction(id) {
                        Ok(()) => {
                            assert!(expect_ok, "seed {seed0}: lost update");
                            committed = merged;
                        }
                        // Rewriting a row with equal contents is still a write,
                        // so a conflict can be reported that the model cannot see.
                        Err(_) => db.rollback_transaction(id).unwrap(),
                    }
                }
                2 => {
                    let (id, _, _) = open.remove(who);
                    db.rollback_transaction(id).unwrap();
                }
                3 => {
                    db.vacuum().unwrap();
                }
                4 | 5 => {
                    let mine = &mut open[who].1;
                    mine.entry(key).or_insert_with(|| {
                        db.execute_in(id, &format!("INSERT INTO t VALUES ({key}, {val})"))
                            .unwrap();
                        val
                    });
                }
                6 => {
                    db.execute_in(id, &format!("DELETE FROM t WHERE id = {key}"))
                        .unwrap();
                    open[who].1.remove(&key);
                }
                7 => {
                    db.execute_in(id, &format!("UPDATE t SET k = {val} WHERE id = {key}"))
                        .unwrap();
                    if let Some(v) = open[who].1.get_mut(&key) {
                        *v = val;
                    }
                }
                _ => {
                    let mine = &open[who].1;
                    let want: Vec<i64> = mine
                        .iter()
                        .filter(|(_, v)| **v == val)
                        .map(|(k, _)| *k)
                        .collect();
                    let by_index = format!("SELECT id FROM t WHERE k = {val} ORDER BY id");
                    assert_eq!(ints_in(&mut db, id, &by_index), want, "seed {seed0}");
                    let by_scan = format!("SELECT id FROM t WHERE k + 0 = {val} ORDER BY id");
                    assert_eq!(ints_in(&mut db, id, &by_scan), want, "seed {seed0}");
                }
            }
        }
        for (id, _, _) in open {
            db.rollback_transaction(id).unwrap();
        }
        let want: Vec<i64> = committed.keys().copied().collect();
        assert_eq!(
            ints(&mut db, "SELECT id FROM t ORDER BY id"),
            want,
            "seed {seed0}"
        );
    }
}

/// A one-row commit must not read the whole database. Counting file operations
/// is not possible on a warm pool, so this compares time with a wide margin.
#[test]
fn small_commits_do_not_scan_the_table() {
    let mut db = db();
    run(&mut db, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    run(
        &mut db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p(id))",
    );
    run(&mut db, "INSERT INTO p VALUES (1)");
    run(&mut db, "BEGIN");
    let mut insert = db.prepare("INSERT INTO t VALUES (?, 1)").unwrap();
    for i in 0..20_000i64 {
        insert.bind_all(&[Value::Integer(i)]).unwrap();
        insert.execute(&mut db).unwrap();
    }
    run(&mut db, "COMMIT");
    let t = std::time::Instant::now();
    ints(&mut db, "SELECT count(*) FROM t");
    let one_scan = t.elapsed();
    let t = std::time::Instant::now();
    for i in 0..200i64 {
        insert.bind_all(&[Value::Integer(100_000 + i)]).unwrap();
        insert.execute(&mut db).unwrap();
    }
    let commits = t.elapsed();
    assert!(
        commits < one_scan * 100,
        "200 commits took {commits:?}, one scan takes {one_scan:?}"
    );
}

#[test]
fn ending_a_transaction_through_execute_in() {
    let mut db = db();
    run(&mut db, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
    let t = db.begin_transaction().unwrap();
    db.execute_in(t, "INSERT INTO t VALUES (1)").unwrap();
    db.execute_in(t, "COMMIT").unwrap();
    assert_eq!(db.active_transaction(), None);
    run(&mut db, "INSERT INTO t VALUES (2)");
    run(&mut db, "BEGIN");
    run(&mut db, "ROLLBACK");
    assert_eq!(ints(&mut db, "SELECT id FROM t ORDER BY id"), vec![1, 2]);
}

/// Closing is not committing.
#[test]
fn close_rolls_back_open_transactions() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "close.db", Some(16)).unwrap();
    run(&mut db, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
    run(&mut db, "INSERT INTO t VALUES (1)");
    run(&mut db, "BEGIN");
    run(&mut db, "DELETE FROM t");
    db.close().unwrap();
    drop(db);
    let mut db = Database::with_vfs(vfs, "close.db", Some(16)).unwrap();
    assert_eq!(ints(&mut db, "SELECT id FROM t"), vec![1]);
}
