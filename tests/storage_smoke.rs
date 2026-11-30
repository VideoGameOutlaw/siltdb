use siltdb::storage::btree::BTree;
use siltdb::storage::heap::Heap;
use siltdb::storage::store::Storage;
use siltdb::storage::vfs::MemVfs;
use siltdb::types::Value;

fn key(i: i64) -> Vec<Value> {
    vec![Value::Integer(i)]
}

#[test]
fn crc32_matches_known_value() {
    assert_eq!(siltdb::storage::page::crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn heap_insert_scan_and_overflow_roundtrip() {
    let vfs = MemVfs::new();
    let storage = Storage::open(vfs, "heap.db", Some(8)).unwrap();
    let mut meta = 0u32;
    storage
        .commit_apply(1, |s| {
            let heap = Heap::create(s)?;
            meta = heap.meta_page.0;
            heap.insert(s, 1, 0, b"small")?;
            let big = vec![7u8; 20_000];
            heap.insert(s, 1, 0, &big)?;
            Ok(())
        })
        .unwrap();
    let heap = Heap::from_meta(siltdb::storage::page::PageId(meta));
    let rows = heap.scan(&storage).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].data, b"small");
    assert_eq!(rows[1].data.len(), 20_000);
}

#[test]
fn btree_many_keys_and_deletes() {
    let vfs = MemVfs::new();
    let storage = Storage::open(vfs, "bt.db", Some(8)).unwrap();
    let mut meta = 0u32;
    storage
        .commit_apply(1, |s| {
            let bt = BTree::create(s)?;
            meta = bt.meta_page.0;
            for i in 0..500i64 {
                bt.insert(s, key(i), format!("v{i}").as_bytes())?;
            }
            Ok(())
        })
        .unwrap();
    let bt = BTree::from_meta(siltdb::storage::page::PageId(meta));
    let all = bt.check_invariants(&storage).unwrap();
    assert_eq!(all.len(), 500);
    assert_eq!(
        bt.get(&storage, &key(250)).unwrap().unwrap(),
        b"v250".to_vec()
    );
    let range = bt
        .range(&storage, Some(&key(10)), Some(&key(20)), None)
        .unwrap();
    assert_eq!(range.len(), 11);
    storage
        .commit_apply(2, |s| {
            for i in 0..500i64 {
                if i % 3 == 0 {
                    assert!(bt.delete(s, &key(i))?);
                }
            }
            Ok(())
        })
        .unwrap();
    let all = bt.check_invariants(&storage).unwrap();
    assert_eq!(all.len(), 500 - 167);
    for i in 0..500i64 {
        let got = bt.get(&storage, &key(i)).unwrap();
        if i % 3 == 0 {
            assert!(got.is_none(), "key {i} should be deleted");
        } else {
            assert!(got.is_some(), "key {i} should exist");
        }
    }
}
