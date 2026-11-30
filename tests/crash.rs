use siltdb::storage::vfs::{CrashPolicy, MemVfs};
use siltdb::{Database, Value};

const BATCHES: usize = 5;
const PER_BATCH: i64 = 4;

fn is_crash(e: &siltdb::DbError) -> bool {
    e.to_string().contains("simulated crash")
}

/// Runs create + several transaction batches. Returns the batches whose COMMIT
/// returned successfully before the process was interrupted.
fn workload(vfs: &MemVfs, crash_at: Option<usize>, policy: CrashPolicy) -> Vec<usize> {
    vfs.set_policy(policy);
    vfs.set_fail_at(crash_at);
    let mut committed = Vec::new();
    let open = Database::with_vfs(vfs.clone(), "crash.db", Some(16));
    let mut db = match open {
        Ok(db) => db,
        Err(e) => {
            assert!(
                is_crash(&e) || !vfs.crashed(),
                "unexpected open failure: {e}"
            );
            return committed;
        }
    };
    let ddl = db.execute("CREATE TABLE crash (id INTEGER PRIMARY KEY, batch INTEGER NOT NULL)");
    if let Err(e) = ddl {
        assert!(is_crash(&e), "unexpected DDL failure: {e}");
        return committed;
    }
    for b in 0..BATCHES {
        if let Err(e) = db.execute("BEGIN") {
            assert!(is_crash(&e), "unexpected BEGIN failure: {e}");
            return committed;
        }
        let mut result = Ok(());
        for i in 0..PER_BATCH {
            let id = (b as i64) * PER_BATCH + i;
            match db.execute_params(
                "INSERT INTO crash VALUES (?, ?)",
                &[Value::Integer(id), Value::Integer(b as i64)],
            ) {
                Ok(_) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_ok() {
            match db.execute("COMMIT") {
                Ok(_) => committed.push(b),
                Err(e) => {
                    assert!(is_crash(&e), "unexpected commit failure: {e}");
                    return committed;
                }
            }
        } else {
            if let Err(e) = result {
                assert!(is_crash(&e), "unexpected insert failure: {e}");
            }
            return committed;
        }
    }
    if let Err(e) = db.close() {
        assert!(is_crash(&e), "unexpected close failure: {e}");
    }
    committed
}

fn count_ops() -> usize {
    let vfs = MemVfs::new();
    let _ = workload(&vfs, None, CrashPolicy::TearLast);
    vfs.op_count()
}

fn verify(policy: CrashPolicy) {
    let total = count_ops();
    assert!(total > 20, "workload did not exercise storage: {total} ops");
    for point in 1..=total + 1 {
        let vfs = MemVfs::new();
        let committed = workload(&vfs, Some(point), policy);
        let crashed = vfs.crashed();
        vfs.reset_faults();
        let mut db = Database::with_vfs(vfs, "crash.db", Some(16))
            .unwrap_or_else(|e| panic!("recovery failed at point {point}: {e}"));
        let exists = db.catalog().table("crash").is_some();
        if !exists {
            assert!(
                committed.is_empty(),
                "committed batches {committed:?} lost at point {point}"
            );
            continue;
        }
        let result = db
            .execute("SELECT batch, count(*) FROM crash GROUP BY batch ORDER BY batch")
            .unwrap_or_else(|e| panic!("query failed at point {point}: {e}"));
        let mut present = std::collections::BTreeMap::new();
        for row in &result.rows {
            let b = row[0].as_i64().unwrap() as usize;
            let n = row[1].as_i64().unwrap();
            present.insert(b, n);
        }
        for (b, n) in &present {
            assert_eq!(
                *n, PER_BATCH,
                "partial transaction at crash point {point}: batch {b} has {n} rows"
            );
        }
        for b in &committed {
            assert_eq!(
                present.get(b),
                Some(&PER_BATCH),
                "committed batch {b} missing at crash point {point} (crashed={crashed}, policy={policy:?})"
            );
        }
        let total_rows: i64 = result.rows.iter().map(|r| r[1].as_i64().unwrap()).sum();
        assert_eq!(
            total_rows,
            present.len() as i64 * PER_BATCH,
            "unexpected row count at crash point {point}"
        );
        let _ = db.close();
    }
}

#[test]
fn crash_at_every_point_tearing_last_write() {
    verify(CrashPolicy::TearLast);
}

#[test]
fn crash_at_every_point_losing_unsynced_writes() {
    verify(CrashPolicy::LoseAll);
}
