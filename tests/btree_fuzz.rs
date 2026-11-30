use siltdb::storage::btree::BTree;
use siltdb::storage::page::PageId;
use siltdb::storage::store::Storage;
use siltdb::storage::vfs::MemVfs;
use siltdb::types::Value;

use std::collections::BTreeMap;

fn key(n: i64) -> Vec<Value> {
    vec![Value::Text(format!("k{n:05}"))]
}

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn fuzz_against_btreemap() {
    let vfs = MemVfs::new();
    let storage = Storage::open(vfs, "fuzz.db", Some(12)).unwrap();
    let mut meta = PageId(0);
    storage
        .commit_apply(1, |s| {
            let bt = BTree::create(s)?;
            meta = bt.meta_page;
            Ok(())
        })
        .unwrap();
    let bt = BTree::from_meta(meta);
    let mut model: BTreeMap<Vec<Value>, Vec<u8>> = BTreeMap::new();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut cts = 2u64;
    for chunk in 0..80 {
        storage
            .commit_apply(cts, |s| {
                for j in 0..50 {
                    let step = chunk * 50 + j;
                    let n = (next(&mut seed) % 900) as i64;
                    let k = key(n);
                    let op = next(&mut seed) % 100;
                    if op < 55 {
                        let payload =
                            format!("payload-{n}-{}", next(&mut seed) % 1000).into_bytes();
                        bt.insert(s, k.clone(), &payload)?;
                        model.insert(k, payload);
                    } else if op < 95 {
                        let existed = model.remove(&k).is_some();
                        let removed = bt.delete(s, &k)?;
                        assert_eq!(removed, existed, "delete mismatch for {n} at step {step}");
                    } else {
                        let got = bt.get(s, &k)?;
                        assert_eq!(got, model.get(&k).cloned());
                    }
                }
                Ok(())
            })
            .unwrap();
        cts += 1;
        let all = bt.check_invariants(&storage).unwrap();
        let expect: Vec<(Vec<Value>, Vec<u8>)> =
            model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(all, expect, "tree contents differ after chunk {chunk}");
    }
    let all = bt.check_invariants(&storage).unwrap();
    let expect: Vec<(Vec<Value>, Vec<u8>)> =
        model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(all, expect);
    for _ in 0..80 {
        let a = (next(&mut seed) % 900) as i64;
        let b = (next(&mut seed) % 900) as i64;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let got = bt
            .range(&storage, Some(&key(lo)), Some(&key(hi)), None)
            .unwrap();
        let expect: Vec<(Vec<Value>, Vec<u8>)> = model
            .range(key(lo)..=key(hi))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(got, expect, "range {lo}..={hi} differs");
    }
}

#[test]
fn large_keys_split_and_merge() {
    let vfs = MemVfs::new();
    let storage = Storage::open(vfs, "large.db", Some(10)).unwrap();
    let mut meta = PageId(0);
    storage
        .commit_apply(1, |s| {
            let bt = BTree::create(s)?;
            meta = bt.meta_page;
            for i in 0..300i64 {
                let k = vec![Value::Text(format!("{}-{}", "x".repeat(40), i))];
                bt.insert(s, k, &[1u8; 200])?;
            }
            Ok(())
        })
        .unwrap();
    let bt = BTree::from_meta(meta);
    assert_eq!(bt.check_invariants(&storage).unwrap().len(), 300);
    storage
        .commit_apply(2, |s| {
            for i in (0..300i64).step_by(2) {
                let k = vec![Value::Text(format!("{}-{}", "x".repeat(40), i))];
                assert!(bt.delete(s, &k)?);
            }
            Ok(())
        })
        .unwrap();
    let all = bt.check_invariants(&storage).unwrap();
    assert_eq!(all.len(), 150);
    for i in 0..300i64 {
        let k = vec![Value::Text(format!("{}-{}", "x".repeat(40), i))];
        assert_eq!(bt.get(&storage, &k).unwrap().is_some(), i % 2 == 1);
    }
}
