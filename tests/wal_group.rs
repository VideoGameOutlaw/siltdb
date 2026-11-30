use siltdb::storage::page::{Page, PageId, HEADER_SIZE, PAGE_HEAP, PAGE_META, PAGE_OVERFLOW};
use siltdb::storage::store::{Storage, VERSION};
use siltdb::storage::vfs::{MemVfs, OpenFlags, Vfs};
use siltdb::storage::wal::Wal;

#[test]
fn one_fsync_covers_multiple_commits() {
    let vfs = MemVfs::new();
    let db_path = "group.db";
    let wal_path = "group.db.wal";
    // Create the database file; the WAL below supplies all committed pages.
    {
        let file = vfs.open(db_path, OpenFlags::read_write_create()).unwrap();
        drop(file);
    }

    let mut meta = Page::new(PAGE_META);
    meta.write_u32(HEADER_SIZE, VERSION);
    meta.write_u32(HEADER_SIZE + 4, 3);
    meta.seal();

    let mut first = Page::new(PAGE_HEAP);
    first.write_u64(HEADER_SIZE, 0x1111_2222_3333_4444);
    first.seal();

    let mut second = Page::new(PAGE_OVERFLOW);
    second.write_u64(HEADER_SIZE, 0xaaaa_bbbb_cccc_dddd);
    second.seal();

    {
        let (mut wal, _) = Wal::open(&vfs, wal_path).unwrap();
        let lsn1 = wal.begin_commit();
        wal.append_page(lsn1, 1, PageId(0), &meta.data).unwrap();
        wal.append_page(lsn1, 1, PageId(1), &first.data).unwrap();
        wal.append_commit(lsn1, 1).unwrap();

        let lsn2 = wal.begin_commit();
        wal.append_page(lsn2, 2, PageId(2), &second.data).unwrap();
        wal.append_commit(lsn2, 2).unwrap();

        // One fsync makes both commits durable.
        wal.sync().unwrap();
    }

    let storage = Storage::open(vfs, db_path, Some(8)).unwrap();
    assert_eq!(storage.durable_cts(), 2);
    assert_eq!(
        storage
            .fetch(PageId(1))
            .unwrap()
            .read()
            .read_u64(HEADER_SIZE),
        0x1111_2222_3333_4444
    );
    assert_eq!(
        storage
            .fetch(PageId(2))
            .unwrap()
            .read()
            .read_u64(HEADER_SIZE),
        0xaaaa_bbbb_cccc_dddd
    );
    storage.close().unwrap();
}
