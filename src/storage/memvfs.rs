//! In-memory filesystem with fault injection. File contents, file lengths and
//! directory entries each have a live copy and a durable copy; a simulated
//! crash keeps only what the policy says could have reached the device.

use crate::storage::vfs::{OpenFlags, Vfs, VfsFile};

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPolicy {
    /// Every unsynced change reaches the device except the final write, which
    /// is cut in half. Models a torn page arriving at an unlucky moment.
    TearLast,
    /// No unsynced write, truncation, rename or file creation survives.
    LoseAll,
    /// All unsynced changes survive.
    KeepAll,
    /// Each unsynced write independently survives, is lost, or is torn at a
    /// 512-byte sector, so later writes can land without earlier ones. The
    /// directory change set survives or is lost as a whole.
    Random(u64),
}

#[derive(Clone)]
pub struct MemVfs {
    inner: Rc<RefCell<Inner>>,
}

struct Inner {
    files: HashMap<u64, MemFile>,
    dir: HashMap<String, u64>,
    durable_dir: HashMap<String, u64>,
    next_inode: u64,
    ops: usize,
    fail_at: Option<usize>,
    crashed: bool,
    policy: CrashPolicy,
    pending: Vec<(u64, Pending)>,
}

#[derive(Default)]
struct MemFile {
    data: Vec<u8>,
    durable: Vec<u8>,
}

#[derive(Clone)]
enum Pending {
    Write(u64, Vec<u8>),
    SetLen(u64),
}

impl MemVfs {
    pub fn new() -> Self {
        Self::with_policy(CrashPolicy::TearLast)
    }

    pub fn with_policy(policy: CrashPolicy) -> Self {
        MemVfs {
            inner: Rc::new(RefCell::new(Inner {
                files: HashMap::new(),
                dir: HashMap::new(),
                durable_dir: HashMap::new(),
                next_inode: 1,
                ops: 0,
                fail_at: None,
                crashed: false,
                policy,
                pending: Vec::new(),
            })),
        }
    }

    /// Crash before operation number `n` (1-based). `None` disables injection.
    pub fn set_fail_at(&self, n: Option<usize>) {
        let mut inner = self.inner.borrow_mut();
        inner.fail_at = n;
        inner.crashed = false;
    }

    pub fn reset_faults(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.fail_at = None;
        inner.crashed = false;
        inner.ops = 0;
        inner.pending.clear();
        for file in inner.files.values_mut() {
            file.durable = file.data.clone();
        }
        inner.durable_dir = inner.dir.clone();
    }

    pub fn op_count(&self) -> usize {
        self.inner.borrow().ops
    }

    pub fn crashed(&self) -> bool {
        self.inner.borrow().crashed
    }

    pub fn set_policy(&self, policy: CrashPolicy) {
        self.inner.borrow_mut().policy = policy;
    }

    fn tick(inner: &mut Inner) -> io::Result<()> {
        if inner.crashed {
            return Err(io::Error::other("simulated crash"));
        }
        inner.ops += 1;
        if inner.fail_at == Some(inner.ops) {
            crash(inner);
            return Err(io::Error::other("simulated crash"));
        }
        Ok(())
    }
}

impl Default for MemVfs {
    fn default() -> Self {
        Self::new()
    }
}

/// splitmix64, so that a crash outcome is a pure function of the seed.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn crash(inner: &mut Inner) {
    let pending = std::mem::take(&mut inner.pending);
    for file in inner.files.values_mut() {
        file.data = file.durable.clone();
    }
    let policy = inner.policy;
    let mut rng = match policy {
        CrashPolicy::Random(seed) => seed ^ (inner.ops as u64) << 32,
        _ => 0,
    };
    let last = pending.len().saturating_sub(1);
    for (i, (inode, op)) in pending.iter().enumerate() {
        let Some(file) = inner.files.get_mut(inode) else {
            continue;
        };
        match op {
            Pending::SetLen(len) => {
                let keep = match policy {
                    CrashPolicy::LoseAll => false,
                    CrashPolicy::Random(_) => next_random(&mut rng) & 1 == 0,
                    _ => true,
                };
                if keep {
                    file.data.resize(*len as usize, 0);
                }
            }
            Pending::Write(off, bytes) => {
                let keep = match policy {
                    CrashPolicy::LoseAll => 0,
                    CrashPolicy::KeepAll => bytes.len(),
                    CrashPolicy::TearLast if i == last => (bytes.len() / 2).max(1),
                    CrashPolicy::TearLast => bytes.len(),
                    CrashPolicy::Random(_) => match next_random(&mut rng) % 4 {
                        0 | 1 => bytes.len(),
                        2 => 0,
                        _ => {
                            let sectors = bytes.len() as u64 / 512 + 1;
                            (next_random(&mut rng) % sectors) as usize * 512
                        }
                    },
                };
                if keep > 0 {
                    apply_write(&mut file.data, *off, &bytes[..keep.min(bytes.len())]);
                }
            }
        }
    }
    let keep_dir = match policy {
        CrashPolicy::LoseAll => false,
        CrashPolicy::Random(_) => next_random(&mut rng) & 1 == 0,
        _ => true,
    };
    if !keep_dir {
        inner.dir = inner.durable_dir.clone();
    }
    inner.durable_dir = inner.dir.clone();
    for file in inner.files.values_mut() {
        file.durable = file.data.clone();
    }
    inner.crashed = true;
}

fn apply_write(data: &mut Vec<u8>, off: u64, bytes: &[u8]) {
    let end = off as usize + bytes.len();
    if data.len() < end {
        data.resize(end, 0);
    }
    data[off as usize..end].copy_from_slice(bytes);
}

impl Vfs for MemVfs {
    type File = MemFileHandle;

    fn open(&self, path: &str, flags: OpenFlags) -> io::Result<Self::File> {
        let mut inner = self.inner.borrow_mut();
        if inner.crashed {
            return Err(io::Error::other("simulated crash"));
        }
        let inode = match inner.dir.get(path) {
            Some(&inode) => inode,
            None => {
                if !flags.create {
                    return Err(io::Error::new(io::ErrorKind::NotFound, path));
                }
                let inode = inner.next_inode;
                inner.next_inode += 1;
                inner.files.insert(inode, MemFile::default());
                inner.dir.insert(path.to_string(), inode);
                inode
            }
        };
        Ok(MemFileHandle {
            inner: self.inner.clone(),
            inode,
            pos: 0,
        })
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        inner
            .dir
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.to_string()))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        let inode = inner
            .dir
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, from.to_string()))?;
        inner.dir.insert(to.to_string(), inode);
        Ok(())
    }

    fn exists(&self, path: &str) -> bool {
        self.inner.borrow().dir.contains_key(path)
    }

    fn sync_parent(&self, _path: &str) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        inner.durable_dir = inner.dir.clone();
        Ok(())
    }
}

pub struct MemFileHandle {
    inner: Rc<RefCell<Inner>>,
    inode: u64,
    pos: u64,
}

fn missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "file is gone")
}

impl Read for MemFileHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let inner = self.inner.borrow();
        let file = inner.files.get(&self.inode).ok_or_else(missing)?;
        let start = (self.pos as usize).min(file.data.len());
        let end = (start + buf.len()).min(file.data.len());
        let n = end - start;
        buf[..n].copy_from_slice(&file.data[start..end]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for MemFileHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        let file = inner.files.get_mut(&self.inode).ok_or_else(missing)?;
        apply_write(&mut file.data, self.pos, buf);
        inner
            .pending
            .push((self.inode, Pending::Write(self.pos, buf.to_vec())));
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for MemFileHandle {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let inner = self.inner.borrow();
        let file = inner.files.get(&self.inode).ok_or_else(missing)?;
        let new = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(n) => self.pos as i64 + n,
            SeekFrom::End(n) => file.data.len() as i64 + n,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

impl VfsFile for MemFileHandle {
    fn sync_all(&mut self) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        // Replay this file's pending changes instead of copying all of it.
        let inode = self.inode;
        let pending = std::mem::take(&mut inner.pending);
        let (mine, others): (Vec<_>, Vec<_>) = pending.into_iter().partition(|(i, _)| *i == inode);
        inner.pending = others;
        if let Some(file) = inner.files.get_mut(&inode) {
            for (_, op) in mine {
                match op {
                    Pending::SetLen(len) => file.durable.resize(len as usize, 0),
                    Pending::Write(off, bytes) => apply_write(&mut file.durable, off, &bytes),
                }
            }
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let inner = self.inner.borrow();
        let file = inner.files.get(&self.inode).ok_or_else(missing)?;
        Ok(file.data.len() as u64)
    }

    fn set_len(&mut self, size: u64) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        if let Some(file) = inner.files.get_mut(&self.inode) {
            file.data.resize(size as usize, 0);
        }
        inner.pending.push((self.inode, Pending::SetLen(size)));
        Ok(())
    }
}
