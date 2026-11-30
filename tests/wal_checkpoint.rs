use siltdb::storage::store::WAL_CHECKPOINT_BYTES;
use siltdb::storage::vfs::{MemVfs, OpenFlags, Vfs, VfsFile};
use siltdb::{Database, Value};

fn file_len(vfs: &MemVfs, path: &str) -> u64 {
    let file = vfs.open(path, OpenFlags::read_only()).unwrap();
    file.len().unwrap()
}

#[test]
fn autocommit_inserts_keep_the_wal_bounded() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "bounded.db", Some(32)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    for i in 0..700i64 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[Value::Integer(i), Value::Integer(i * 3)],
        )
        .unwrap();
    }
    let wal = file_len(&vfs, "bounded.db.wal");
    assert!(
        wal < WAL_CHECKPOINT_BYTES + 256 * 1024,
        "WAL grew to {wal} bytes despite the checkpoint threshold"
    );
    db.close().unwrap();
    let wal_after_close = file_len(&vfs, "bounded.db.wal");
    assert!(
        wal_after_close < 4096,
        "close did not compact the WAL: {wal_after_close}"
    );
    drop(db);

    let mut db = Database::with_vfs(vfs.clone(), "bounded.db", Some(32)).unwrap();
    let count = db.execute("SELECT count(*) FROM t").unwrap();
    assert_eq!(count.rows[0][0], Value::Integer(700));
    let wal_after_open = file_len(&vfs, "bounded.db.wal");
    assert!(
        wal_after_open < 4096,
        "open did not compact the WAL: {wal_after_open}"
    );
}

fn build(vfs: MemVfs) -> Database<MemVfs> {
    let mut db = Database::with_vfs(vfs, "ckpt.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    for i in 0..20i64 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[Value::Integer(i), Value::Integer(i)],
        )
        .unwrap();
    }
    db
}

#[test]
fn crash_at_every_checkpoint_write_point() {
    let baseline_vfs = MemVfs::new();
    let mut baseline = Database::with_vfs(baseline_vfs.clone(), "ckpt.db", Some(16)).unwrap();
    baseline
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    for i in 0..20i64 {
        baseline
            .execute_params(
                "INSERT INTO t VALUES (?, ?)",
                &[Value::Integer(i), Value::Integer(i)],
            )
            .unwrap();
    }
    let start = baseline_vfs.op_count();
    baseline.checkpoint().unwrap();
    let total = baseline_vfs.op_count() - start;
    baseline.close().unwrap();
    drop(baseline);
    assert!(total > 3, "checkpoint only performed {total} writes");

    for point in 1..=total + 1 {
        let vfs = MemVfs::new();
        let mut db = build(vfs.clone());
        let start = vfs.op_count();
        vfs.set_fail_at(Some(start + point));
        let result = db.checkpoint();
        let crashed = vfs.crashed();
        if point <= total {
            assert!(crashed, "checkpoint did not crash at write point {point}");
            assert!(result.is_err());
            if let Err(e) = result {
                assert!(
                    e.to_string().contains("simulated crash"),
                    "unexpected checkpoint error at point {point}: {e}"
                );
            }
        }
        vfs.reset_faults();
        drop(db);
        let mut recovered = Database::with_vfs(vfs.clone(), "ckpt.db", Some(16))
            .unwrap_or_else(|e| panic!("recovery failed after checkpoint point {point}: {e}"));
        let count = recovered
            .execute("SELECT count(*), sum(v) FROM t")
            .unwrap_or_else(|e| panic!("query failed after checkpoint point {point}: {e}"));
        assert_eq!(
            count.rows[0][0],
            Value::Integer(20),
            "rows lost at point {point}"
        );
        assert_eq!(
            count.rows[0][1],
            Value::Integer(190),
            "data changed at point {point}"
        );
        let wal = file_len(&vfs, "ckpt.db.wal");
        assert!(
            wal < 4096,
            "WAL not compacted after recovery at point {point}: {wal}"
        );
        recovered.close().unwrap();
    }
}
