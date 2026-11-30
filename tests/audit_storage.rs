//! Regression tests for storage defects: durability, torn and foreign files,
//! locking, failed commits, and B+trees with variable-length keys.

use siltdb::storage::btree::BTree;
use siltdb::storage::page::{Page, PAGE_SIZE};
use siltdb::storage::store::Storage;
use siltdb::storage::vfs::{CrashPolicy, MemVfs, OpenFlags, Vfs, VfsFile};
use siltdb::{Database, DbError, Value};

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};

fn rng(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn read_file(vfs: &MemVfs, path: &str) -> Vec<u8> {
    let mut file = vfs.open(path, OpenFlags::read_only()).unwrap();
    let mut bytes = vec![0u8; file.len().unwrap() as usize];
    file.read_exact(&mut bytes).unwrap();
    bytes
}

fn write_file(vfs: &MemVfs, path: &str, bytes: &[u8]) {
    let mut file = vfs.open(path, OpenFlags::read_write_create()).unwrap();
    file.set_len(bytes.len() as u64).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

fn temp_path(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("siltdb-audit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name).to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{path}.wal"));
    path
}

fn ints(db: &mut Database<MemVfs>, sql: &str) -> Vec<i64> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect()
}

/// Inserts, deletes, updates, vacuums and checkpoints on a tiny pool, so that
/// index splits, merges and checkpoints all happen near commit boundaries.
/// Returns the sums reported by successful statements, oldest first.
fn busy_workload(vfs: &MemVfs) -> Vec<(i64, i64)> {
    let mut states = vec![];
    let mut run = || -> Result<(), DbError> {
        let mut db = Database::with_vfs(vfs.clone(), "busy.db", Some(8))?;
        states.push((0, 0));
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT, v INTEGER)")?;
        db.execute("CREATE INDEX t_k ON t (k, v)")?;
        let mut next = 0i64;
        let (mut count, mut sum) = (0i64, 0i64);
        states.push((count, sum));
        for round in 0..6 {
            let pad = "k".repeat(150);
            let values: Vec<String> = (0..25)
                .map(|i| format!("({}, '{pad}{}', {round})", next + i, (i * 7) % 25))
                .collect();
            // From here the new state may or may not be durable.
            states.push((count + 25, sum + 25 * round));
            db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))?;
            next += 25;
            count += 25;
            sum += 25 * round;
            if round % 2 == 1 {
                states.push((count, sum + count));
                db.execute("UPDATE t SET v = v + 1")?;
                sum += count;
                db.vacuum()?;
            }
            if round == 3 {
                db.checkpoint()?;
            }
        }
        db.close()
    };
    if let Err(e) = run() {
        assert!(vfs.crashed(), "workload failed without a crash: {e}");
        // The last state was in flight; the one before it was acknowledged.
        return states;
    }
    states
}

#[test]
fn reordered_and_torn_writes_recover_to_an_acknowledged_state() {
    let vfs = MemVfs::new();
    busy_workload(&vfs);
    let total = vfs.op_count();
    assert!(total > 300, "only {total} operations");
    let mut points = 0;
    for point in 1..=total {
        // Every point under one random outcome, plus the harshest policy.
        for policy in [
            CrashPolicy::Random(point as u64 * 31 + 7),
            CrashPolicy::LoseAll,
        ] {
            let vfs = MemVfs::with_policy(policy);
            vfs.set_fail_at(Some(point));
            let states = busy_workload(&vfs);
            vfs.reset_faults();
            let mut db = Database::with_vfs(vfs.clone(), "busy.db", Some(8))
                .unwrap_or_else(|e| panic!("recovery failed at {point} {policy:?}: {e}"));
            points += 1;
            if states.len() < 2 && db.catalog().table("t").is_none() {
                continue;
            }
            let r = db
                .execute("SELECT count(*), coalesce(sum(v), 0) FROM t")
                .unwrap_or_else(|e| panic!("query failed at {point} {policy:?}: {e}"));
            let got = (
                r.rows[0][0].as_i64().unwrap(),
                r.rows[0][1].as_i64().unwrap(),
            );
            let allowed = &states[states.len().saturating_sub(2)..];
            assert!(
                allowed.contains(&got),
                "point {point} {policy:?}: {got:?} is not one of {allowed:?}"
            );
            // The index must agree with the heap, and the tree must be sound.
            if let Some(idx) = db.catalog().index("t_k").cloned() {
                let hits = ints(&mut db, "SELECT count(*) FROM t WHERE k >= 'k' AND k < 'l'");
                assert_eq!(hits[0], got.0, "index lost rows at {point} {policy:?}");
                drop(db);
                let storage = Storage::open(vfs, "busy.db", Some(8)).unwrap();
                BTree::from_meta(idx.meta_page)
                    .check_invariants(&storage)
                    .unwrap_or_else(|e| panic!("broken tree at {point} {policy:?}: {e}"));
            }
        }
    }
    println!("{points} crash outcomes verified");
}

/// Renaming the new log over the old one is only durable once the directory is
/// synced. Commits acknowledged after a checkpoint used to be lost with it.
#[test]
fn commits_after_a_checkpoint_survive_a_lost_rename() {
    let vfs = MemVfs::with_policy(CrashPolicy::LoseAll);
    let mut db = Database::with_vfs(vfs.clone(), "a.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    db.checkpoint().unwrap();
    db.execute("INSERT INTO t VALUES (2)").unwrap();
    vfs.set_fail_at(Some(vfs.op_count() + 1));
    assert!(db.execute("INSERT INTO t VALUES (3)").is_err());
    drop(db);
    vfs.reset_faults();
    let mut db = Database::with_vfs(vfs, "a.db", Some(16)).unwrap();
    assert_eq!(ints(&mut db, "SELECT id FROM t ORDER BY id"), vec![1, 2]);
}

/// The commit timestamp and LSN used to live only in the log: copying just the
/// `.db` file of a closed database gave one whose rows were all invisible.
#[test]
fn closed_database_is_complete_without_its_log() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "a.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
    db.close().unwrap();
    drop(db);
    vfs.remove("a.db.wal").unwrap();
    let mut db = Database::with_vfs(vfs.clone(), "a.db", Some(16)).unwrap();
    assert_eq!(ints(&mut db, "SELECT v FROM t ORDER BY id"), vec![10, 20]);
    db.execute("UPDATE t SET v = 99 WHERE id = 1").unwrap();
    // No close: the next open has to replay the fresh log over older pages.
    drop(db);
    let mut db = Database::with_vfs(vfs, "a.db", Some(16)).unwrap();
    assert_eq!(ints(&mut db, "SELECT v FROM t ORDER BY id"), vec![99, 20]);
}

#[test]
fn a_file_that_is_not_a_database_is_left_alone() {
    let path = temp_path("notes.txt");
    let text = b"shopping list: eggs, milk\n";
    std::fs::write(&path, text).unwrap();
    assert!(matches!(Database::open(&path), Err(DbError::Corrupted(_))));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        text,
        "the file was overwritten"
    );
    assert!(!std::path::Path::new(&format!("{path}.wal")).exists());
}

#[test]
fn second_opener_is_refused_until_the_first_is_gone() {
    let path = temp_path("locked.db");
    let mut first = Database::open(&path).unwrap();
    first.execute("CREATE TABLE t (a INTEGER)").unwrap();
    assert!(matches!(Database::open(&path), Err(DbError::Locked(_))));
    drop(first);
    Database::open(&path)
        .unwrap()
        .execute("SELECT * FROM t")
        .unwrap();
}

/// A second process, not just a second handle.
#[test]
fn second_process_is_refused() {
    let path = temp_path("process.db");
    let mut first = Database::open(&path).unwrap();
    first.execute("CREATE TABLE t (a INTEGER)").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_siltdb"))
        .args([&path, "-c", "INSERT INTO t VALUES (1)"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("in use by another process"), "{stderr}");
    drop(first);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_siltdb"))
        .args([&path, "-c", "INSERT INTO t VALUES (1)"])
        .output()
        .unwrap();
    assert!(out.status.success());
}

/// A commit that fails while being applied (index key too large) must leave no
/// trace, including pages it had allocated: their ids are handed out again.
#[test]
fn failed_apply_leaves_no_stale_pages() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "a.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT, big TEXT)")
        .unwrap();
    db.execute("CREATE INDEX t_k ON t (k)").unwrap();
    for round in 0..20i64 {
        // The large value allocates overflow pages before the key is rejected.
        let bad = db.execute_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[
                Value::Integer(1000 + round),
                Value::Text("x".repeat(5000)),
                Value::Text("y".repeat(20_000)),
            ],
        );
        assert!(bad.is_err());
        db.execute_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[
                Value::Integer(round),
                Value::Text(format!("k{round}")),
                Value::Text("z".repeat(3000 + round as usize * 700)),
            ],
        )
        .unwrap();
    }
    drop(db);
    let mut db = Database::with_vfs(vfs, "a.db", Some(16)).unwrap();
    assert_eq!(
        ints(&mut db, "SELECT count(*) FROM t WHERE id >= 0"),
        vec![20]
    );
    let lens = ints(&mut db, "SELECT length(big) FROM t ORDER BY id");
    let want: Vec<i64> = (0..20).map(|r| 3000 + r * 700).collect();
    assert_eq!(lens, want);
}

/// Text keys between 1 and about 900 bytes. Redistribution used to overflow
/// parents and panic on one-entry siblings.
#[test]
fn btree_with_variable_length_keys_matches_a_model() {
    for seed0 in 1..=6u64 {
        let vfs = MemVfs::new();
        let storage = Storage::open(vfs, "b.db", Some(64)).unwrap();
        let cts = storage.take_cts();
        let mut tree = None;
        storage
            .commit_apply(cts, |s| {
                tree = Some(BTree::create(s)?);
                Ok(())
            })
            .unwrap();
        let tree = tree.unwrap();
        let mut model: BTreeMap<Vec<Value>, Vec<u8>> = BTreeMap::new();
        let mut seed = seed0 * 7919;
        for step in 0..1500 {
            let grow = (step / 300) % 2 == 0;
            let cts = storage.take_cts();
            storage
                .commit_apply(cts, |s| {
                    if rng(&mut seed) % 10 < if grow { 8 } else { 2 } || model.is_empty() {
                        let len = match rng(&mut seed) % 4 {
                            0 => 900,
                            1 => 1 + rng(&mut seed) as usize % 900,
                            _ => 1 + rng(&mut seed) as usize % 20,
                        };
                        let ch = (b'a' + (rng(&mut seed) % 26) as u8) as char;
                        let key = vec![
                            Value::Text(ch.to_string().repeat(len)),
                            Value::Integer(rng(&mut seed) as i64 % 1000),
                        ];
                        let payload = step.to_string().into_bytes();
                        tree.insert(s, key.clone(), &payload)?;
                        model.insert(key, payload);
                    } else {
                        let n = rng(&mut seed) as usize % model.len();
                        let key = model.keys().nth(n).unwrap().clone();
                        assert!(tree.delete(s, &key)?);
                        model.remove(&key);
                    }
                    Ok(())
                })
                .unwrap_or_else(|e| panic!("seed {seed0} step {step}: {e}"));
            if step % 50 == 0 {
                let all = tree
                    .check_invariants(&storage)
                    .unwrap_or_else(|e| panic!("seed {seed0} step {step}: {e}"));
                assert!(
                    all.into_iter().eq(model.clone()),
                    "seed {seed0} step {step}"
                );
            }
        }
    }
}

#[test]
fn large_and_wide_rows_round_trip() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "a.db", Some(16)).unwrap();
    let cols: Vec<String> = (0..1500).map(|i| format!("c{i} INTEGER")).collect();
    db.execute(&format!("CREATE TABLE w ({})", cols.join(", ")))
        .unwrap();
    let vals: Vec<String> = (0..1500).map(|i| i.to_string()).collect();
    db.execute(&format!("INSERT INTO w VALUES ({})", vals.join(", ")))
        .unwrap();
    db.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, t TEXT, x BLOB)")
        .unwrap();
    // Around every inline/overflow/chain boundary.
    let sizes = [
        0,
        1,
        560,
        561,
        575,
        600,
        601,
        4063,
        4064,
        4065,
        8128,
        8129,
        1 << 20,
    ];
    for (i, n) in sizes.iter().enumerate() {
        db.execute_params(
            "INSERT INTO b VALUES (?, ?, ?)",
            &[
                Value::Integer(i as i64),
                Value::Text("é".repeat(*n / 2)),
                Value::Blob((0..*n).map(|j| (j * 31 + i) as u8).collect()),
            ],
        )
        .unwrap();
    }
    drop(db);
    let mut db = Database::with_vfs(vfs, "a.db", Some(16)).unwrap();
    let r = db.execute("SELECT * FROM w").unwrap();
    assert_eq!(r.rows[0].len(), 1500);
    assert_eq!(r.rows[0][1499], Value::Integer(1499));
    let r = db.execute("SELECT id, t, x FROM b ORDER BY id").unwrap();
    for (i, n) in sizes.iter().enumerate() {
        assert_eq!(r.rows[i][1], Value::Text("é".repeat(*n / 2)), "size {n}");
        let want: Vec<u8> = (0..*n).map(|j| (j * 31 + i) as u8).collect();
        assert_eq!(r.rows[i][2], Value::Blob(want), "size {n}");
    }
    // Over the row limit: refused on write, not discovered on read.
    let huge = Value::Text("x".repeat(65 * 1024 * 1024));
    assert!(db
        .execute_params("INSERT INTO b VALUES (100, ?, NULL)", &[huge])
        .is_err());
    assert_eq!(
        ints(&mut db, "SELECT count(*) FROM b"),
        vec![sizes.len() as i64]
    );
}

fn corruption_target(vfs: &MemVfs) -> Vec<u8> {
    let mut db = Database::with_vfs(vfs.clone(), "c.db", Some(16)).unwrap();
    db.execute("CREATE TABLE p (id INTEGER PRIMARY KEY, n TEXT)")
        .unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, p INTEGER REFERENCES p(id))")
        .unwrap();
    db.execute("CREATE INDEX t_v ON t (v)").unwrap();
    db.execute("INSERT INTO p VALUES (1, 'x'), (2, 'y')")
        .unwrap();
    let values: Vec<String> = (0..300)
        .map(|i| format!("({i}, '{}', {})", "v".repeat(1 + (i * 37) % 900), 1 + i % 2))
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    db.execute("DELETE FROM t WHERE id % 7 = 0").unwrap();
    db.execute("ANALYZE").unwrap();
    db.close().unwrap();
    drop(db);
    vfs.remove("c.db.wal").unwrap();
    read_file(vfs, "c.db")
}

/// Use everything the file has. Errors are fine; panics and hangs are not.
fn exercise(bytes: &[u8]) -> Result<Vec<Vec<Value>>, DbError> {
    let vfs = MemVfs::new();
    write_file(&vfs, "c.db", bytes);
    let mut db = Database::with_vfs(vfs, "c.db", Some(16))?;
    let mut first_error = None;
    let mut rows = Vec::new();
    for sql in [
        "SELECT id, length(v), p FROM t ORDER BY id",
        "SELECT count(*) FROM t JOIN p ON t.p = p.id",
        "SELECT id FROM t WHERE id = 100",
        "SELECT id FROM t WHERE v > 'vvvv' AND v < 'vvvvvvv'",
        "INSERT INTO t VALUES (9999, 'new', 1)",
        "UPDATE t SET v = v || 'z' WHERE id < 40",
        "DELETE FROM t WHERE id > 200",
        "CREATE INDEX t_p ON t (p, v)",
    ] {
        match db.execute(sql) {
            Ok(r) if sql.starts_with("SELECT id, len") => rows = r.rows,
            Ok(_) => {}
            Err(e) => first_error = first_error.or(Some(e)),
        }
    }
    if let Err(e) = db.vacuum() {
        first_error = first_error.or(Some(e));
    }
    let _ = db.close();
    match first_error {
        Some(e) => Err(e),
        None => Ok(rows),
    }
}

/// Plain damage: the checksum has to catch it or the data has to be unharmed.
#[test]
fn flipped_bytes_are_an_error_or_harmless() {
    let clean = corruption_target(&MemVfs::new());
    let want = exercise(&clean).unwrap();
    assert_eq!(want.len(), 300 - 43);
    let mut seed = 0x0dd_ba11_cafe;
    let mut detected = 0;
    for _ in 0..400 {
        let mut bytes = clean.clone();
        for _ in 0..1 + rng(&mut seed) % 3 {
            let at = rng(&mut seed) as usize % bytes.len();
            bytes[at] ^= 1 << (rng(&mut seed) % 8);
        }
        match exercise(&bytes) {
            Ok(rows) => assert_eq!(rows, want, "damage changed an answer silently"),
            Err(_) => detected += 1,
        }
    }
    assert!(detected > 150, "only {detected} of 400 detected");
    // Truncation, at page boundaries and inside pages.
    for cut in 0..60 {
        let len = clean.len() * cut / 60;
        if let Ok(rows) = exercise(&clean[..len]) {
            panic!("a file cut to {len} bytes gave {} rows", rows.len());
        }
    }
}

/// Damage with the checksum recomputed, as a bug or an attacker would leave it.
/// Answers may differ; the process must survive.
#[test]
fn resealed_garbage_never_panics_or_hangs() {
    let clean = corruption_target(&MemVfs::new());
    let pages = clean.len() / PAGE_SIZE;
    let mut seed = 0xbad_c0de_5eed;
    for _ in 0..300 {
        let mut bytes = clean.clone();
        for _ in 0..1 + rng(&mut seed) % 3 {
            let start = rng(&mut seed) as usize % pages * PAGE_SIZE;
            let mut page = Page::from_bytes(&bytes[start..start + PAGE_SIZE]).unwrap();
            for _ in 0..1 + rng(&mut seed) % 4 {
                // Mostly the structural fields at the front of the page.
                let at = match rng(&mut seed) % 3 {
                    0 => 16 + rng(&mut seed) as usize % 60,
                    1 => PAGE_SIZE - 1 - rng(&mut seed) as usize % 120,
                    _ => 16 + rng(&mut seed) as usize % (PAGE_SIZE - 16),
                };
                page.data[at] = match rng(&mut seed) % 4 {
                    0 => 0xff,
                    1 => 0,
                    _ => rng(&mut seed) as u8,
                };
            }
            page.seal();
            bytes[start..start + PAGE_SIZE].copy_from_slice(&page.data);
        }
        let _ = exercise(&bytes);
    }
}

/// Damage inside the log is reported; only the last commit can pass for torn.
#[test]
fn damaged_log_is_reported() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "w.db", Some(16)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    db.checkpoint().unwrap();
    let base = read_file(&vfs, "w.db");
    for i in 0..12 {
        db.execute(&format!("INSERT INTO t VALUES ({i})")).unwrap();
    }
    drop(db);
    let wal = read_file(&vfs, "w.db.wal");
    let mut seed = 99;
    let mut reported = 0;
    for _ in 0..300 {
        let mut bytes = wal.clone();
        let at = rng(&mut seed) as usize % bytes.len();
        bytes[at] ^= 1 << (rng(&mut seed) % 8);
        let vfs = MemVfs::new();
        write_file(&vfs, "w.db", &base);
        write_file(&vfs, "w.db.wal", &bytes);
        let mut db = match Database::with_vfs(vfs, "w.db", Some(16)) {
            Ok(db) => db,
            Err(e) => {
                assert!(matches!(e, DbError::Corrupted(_)), "{e}");
                reported += 1;
                continue;
            }
        };
        let ids = ints(&mut db, "SELECT id FROM t ORDER BY id");
        // Undetectable only in the last commit, which looks like a torn tail.
        assert!(
            ids.len() >= 11,
            "{} of 12 commits vanished silently",
            12 - ids.len()
        );
        let want: Vec<i64> = (0..ids.len() as i64).collect();
        assert_eq!(ids, want);
    }
    assert!(reported > 200, "only {reported} of 300 reported");
}

/// Interior merges used to remove the parent separator twice and drop a whole
/// subtree. Needs three levels: about 250 leaves.
#[test]
fn deep_tree_survives_sequential_and_random_deletes() {
    for mode in 0..3 {
        let vfs = MemVfs::new();
        let storage = Storage::open(vfs, "b.db", Some(64)).unwrap();
        let mut tree = None;
        let n = 14_000i64;
        let mut seed = 77 + mode;
        let mut model: BTreeMap<Vec<Value>, Vec<u8>> = BTreeMap::new();
        storage
            .commit_apply(storage.take_cts(), |s| {
                let t = BTree::create(s)?;
                for i in 0..n {
                    let k = if mode == 2 { (i * 7919) % n } else { i };
                    let key = vec![Value::Integer(k), Value::Integer(k)];
                    t.insert(s, key.clone(), &k.to_le_bytes())?;
                    model.insert(key, k.to_le_bytes().to_vec());
                }
                tree = Some(t);
                Ok(())
            })
            .unwrap();
        let tree = tree.unwrap();
        tree.check_invariants(&storage).unwrap();
        for batch in 0..14i64 {
            storage
                .commit_apply(storage.take_cts(), |s| {
                    for i in 0..950i64 {
                        let k = match mode {
                            0 => batch * 950 + i,
                            1 => n - 1 - (batch * 950 + i),
                            _ => rng(&mut seed) as i64 & 0x3fff,
                        };
                        let key = vec![Value::Integer(k), Value::Integer(k)];
                        assert_eq!(tree.delete(s, &key)?, model.remove(&key).is_some());
                    }
                    Ok(())
                })
                .unwrap_or_else(|e| panic!("mode {mode} batch {batch}: {e}"));
            let all = tree
                .check_invariants(&storage)
                .unwrap_or_else(|e| panic!("mode {mode} batch {batch}: {e}"));
            assert!(
                all.into_iter().eq(model.clone()),
                "mode {mode} batch {batch}"
            );
        }
    }
}

/// Small entries on the left, large ones on the right: a legal split exists.
#[test]
fn uneven_leaf_splits_find_a_legal_point() {
    for (small, large, size) in [(4, 4, 950), (11, 11, 334), (1, 8, 900), (30, 5, 940)] {
        for reversed in [false, true] {
            let mut db = Database::with_vfs(MemVfs::new(), "s.db", Some(16)).unwrap();
            db.execute("CREATE TABLE t (k TEXT PRIMARY KEY)").unwrap();
            let mut keys: Vec<String> = (0..small).map(|i| format!("a{i:03}")).collect();
            keys.extend((0..large).map(|i| format!("b{i:03}{}", "x".repeat(size))));
            if reversed {
                keys.reverse();
            }
            for k in &keys {
                db.execute(&format!("INSERT INTO t VALUES ('{k}')"))
                    .unwrap();
            }
            let got = ints(&mut db, "SELECT count(*) FROM t WHERE k >= 'a' AND k < 'c'");
            assert_eq!(got, vec![small + large]);
        }
    }
}

/// Updates plus vacuum on a fixed set of rows must not grow the file forever.
#[test]
fn vacuumed_space_is_reused() {
    let vfs = MemVfs::new();
    let mut db = Database::with_vfs(vfs.clone(), "v.db", Some(32)).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, big TEXT)")
        .unwrap();
    for i in 0..200 {
        db.execute(&format!(
            "INSERT INTO t VALUES ({i}, '{}', '{}')",
            "s".repeat(300),
            "b".repeat(if i % 10 == 0 { 9000 } else { 10 })
        ))
        .unwrap();
    }
    let mut sizes = Vec::new();
    for _ in 0..12 {
        db.execute("UPDATE t SET s = s || ''").unwrap();
        assert_eq!(db.vacuum().unwrap(), 200);
        db.checkpoint().unwrap();
        sizes.push(read_file(&vfs, "v.db").len());
    }
    assert!(
        sizes[11] <= sizes[2] + 4 * PAGE_SIZE,
        "file keeps growing: {sizes:?}"
    );
    assert_eq!(
        ints(&mut db, "SELECT count(*) FROM t WHERE id >= 0"),
        vec![200]
    );
}
