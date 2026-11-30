use siltdb::storage::page::{Page, PAGE_HEAP, PAGE_SIZE};
use siltdb::storage::vfs::{MemVfs, OpenFlags, Vfs, VfsFile};
use siltdb::Database;

use std::io::{Read, Seek, SeekFrom, Write};

fn build(vfs: &MemVfs) {
    let mut db = Database::with_vfs(vfs.clone(), "corrupt.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    for i in 0..40 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[
                siltdb::Value::Integer(i),
                siltdb::Value::Text(format!("value-{i}")),
            ],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.close().unwrap();
}

fn read_file(vfs: &MemVfs, path: &str) -> Vec<u8> {
    let mut file = vfs.open(path, OpenFlags::read_only()).unwrap();
    let len = file.len().unwrap();
    let mut bytes = vec![0u8; len as usize];
    file.read_exact(&mut bytes).unwrap();
    bytes
}

fn write_file(vfs: &MemVfs, path: &str, bytes: &[u8]) {
    let mut file = vfs.open(path, OpenFlags::read_write_create()).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn corrupt_data_page_returns_error() {
    let vfs = MemVfs::new();
    build(&vfs);
    vfs.remove("corrupt.db.wal").unwrap();
    let mut bytes = read_file(&vfs, "corrupt.db");
    let mut target = None;
    for (i, chunk) in bytes.chunks(PAGE_SIZE).enumerate() {
        if chunk.len() == PAGE_SIZE {
            let page = Page::from_bytes(chunk).unwrap();
            if page.kind() == PAGE_HEAP {
                target = Some(i);
            }
        }
    }
    let page = target.expect("no heap page found");
    bytes[page * PAGE_SIZE + 200] ^= 0x5a;
    write_file(&vfs, "corrupt.db", &bytes);

    match Database::with_vfs(vfs, "corrupt.db", Some(16)) {
        Ok(mut db) => {
            let result = db.execute("SELECT count(*) FROM t");
            assert!(result.is_err(), "corrupt page was accepted");
        }
        Err(e) => {
            assert!(
                matches!(e, siltdb::DbError::Corrupted(_)),
                "wrong error {e}"
            );
        }
    }
}

#[test]
fn corrupt_header_is_an_error() {
    let vfs = MemVfs::new();
    build(&vfs);
    vfs.remove("corrupt.db.wal").unwrap();
    let mut bytes = read_file(&vfs, "corrupt.db");
    bytes[10] ^= 0xff;
    write_file(&vfs, "corrupt.db", &bytes);
    let result = Database::with_vfs(vfs, "corrupt.db", Some(16));
    assert!(result.is_err(), "corrupt header was silently reset");
}

#[test]
fn random_byte_flips_never_panic() {
    let mut seed = 0xfeed_face_dead_beefu64;
    for _ in 0..20 {
        let vfs = MemVfs::new();
        build(&vfs);
        vfs.remove("corrupt.db.wal").unwrap();
        let mut bytes = read_file(&vfs, "corrupt.db");
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let offset = (seed as usize) % bytes.len();
        bytes[offset] ^= 1 << ((seed >> 32) % 8);
        write_file(&vfs, "corrupt.db", &bytes);
        if let Ok(mut db) = Database::with_vfs(vfs, "corrupt.db", Some(16)) {
            let _ = db.execute("SELECT count(*) FROM t");
            let _ = db.execute("SELECT * FROM t ORDER BY id");
        }
    }
}
