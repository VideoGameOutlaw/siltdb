use siltdb::storage::page::Page;
use siltdb::storage::vfs::MemVfs;
use siltdb::storage::wal::{Wal, WalRecord};
use siltdb::Database;

#[test]
fn wal_images_verify() {
    let vfs = MemVfs::new();
    {
        let mut db = Database::with_vfs(vfs.clone(), "persist.db", Some(16)).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'one'), (2, 'two')")
            .unwrap();
        db.close().unwrap();
    }
    let (_wal, records) = Wal::open(&vfs, "persist.db.wal").unwrap();
    let mut bad = 0;
    let mut total = 0;
    for r in &records {
        if let WalRecord::Page {
            page_id,
            image,
            cts,
            ..
        } = r
        {
            total += 1;
            let page = Page::from_bytes(image).unwrap();
            if !page.verify() {
                bad += 1;
                let mut copy = page.data.clone();
                copy[4..8].copy_from_slice(&0u32.to_le_bytes());
                eprintln!(
                    "bad image page {} cts {} kind {} stored {:08x} computed {:08x} lsn {} magic {:?}",
                    page_id.0,
                    cts,
                    page.kind(),
                    page.checksum(),
                    siltdb::storage::page::crc32(&copy),
                    page.lsn(),
                    &page.data[0..4]
                );
            }
        }
    }
    eprintln!("records {} pages {} bad {}", records.len(), total, bad);
    assert_eq!(bad, 0);
}
