use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::rc::Rc;

pub trait VfsFile: Read + Write + Seek {
    fn sync_all(&mut self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn set_len(&mut self, size: u64) -> io::Result<()>;

    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
}

impl OpenFlags {
    pub fn read_write_create() -> Self {
        OpenFlags {
            read: true,
            write: true,
            create: true,
        }
    }

    pub fn read_only() -> Self {
        OpenFlags {
            read: true,
            write: false,
            create: false,
        }
    }
}

impl VfsFile for std::fs::File {
    fn sync_all(&mut self) -> io::Result<()> {
        std::fs::File::sync_all(self)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(std::fs::File::metadata(self)?.len())
    }

    fn set_len(&mut self, size: u64) -> io::Result<()> {
        std::fs::File::set_len(self, size)
    }
}

pub trait Vfs: Clone {
    type File: VfsFile;

    fn open(&self, path: &str, flags: OpenFlags) -> io::Result<Self::File>;
    fn remove(&self, path: &str) -> io::Result<()>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn exists(&self, path: &str) -> bool;
}

#[derive(Clone, Debug, Default)]
pub struct OsVfs;

impl Vfs for OsVfs {
    type File = std::fs::File;

    fn open(&self, path: &str, flags: OpenFlags) -> io::Result<Self::File> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(flags.read)
            .write(flags.write)
            .create(flags.create);
        opts.open(path)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn exists(&self, path: &str) -> bool {
        std::path::Path::new(path).exists()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPolicy {
    /// Every unsynced write reaches the device except the final one, which is
    /// cut in half. Models a torn page arriving at an unlucky moment.
    TearLast,
    /// No unsynced write survives.
    LoseAll,
    /// All unsynced writes survive (checksums still have to cope with neither
    /// case being ordered).
    KeepAll,
}

#[derive(Clone)]
pub struct MemVfs {
    inner: Rc<RefCell<Inner>>,
}

struct Inner {
    files: HashMap<String, MemFile>,
    ops: usize,
    fail_at: Option<usize>,
    crashed: bool,
    policy: CrashPolicy,
    unsynced: Vec<(String, u64, Vec<u8>)>,
}

struct MemFile {
    data: Vec<u8>,
    durable: Vec<u8>,
}

impl MemVfs {
    pub fn new() -> Self {
        Self::with_policy(CrashPolicy::TearLast)
    }

    pub fn with_policy(policy: CrashPolicy) -> Self {
        MemVfs {
            inner: Rc::new(RefCell::new(Inner {
                files: HashMap::new(),
                ops: 0,
                fail_at: None,
                crashed: false,
                policy,
                unsynced: Vec::new(),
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
        inner.unsynced.clear();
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

fn crash(inner: &mut Inner) {
    let writes = inner.unsynced.clone();
    for file in inner.files.values_mut() {
        file.data = file.durable.clone();
    }
    let keep = match inner.policy {
        CrashPolicy::LoseAll => 0,
        CrashPolicy::KeepAll => writes.len(),
        CrashPolicy::TearLast => writes.len().saturating_sub(1),
    };
    for (path, off, bytes) in writes.iter().take(keep) {
        if let Some(file) = inner.files.get_mut(path) {
            apply_write(&mut file.data, *off, bytes);
        }
    }
    if inner.policy == CrashPolicy::TearLast {
        if let Some((path, off, bytes)) = writes.last() {
            if let Some(file) = inner.files.get_mut(path) {
                let half = (bytes.len() / 2).max(1);
                apply_write(&mut file.data, *off, &bytes[..half]);
            }
        }
    }
    for file in inner.files.values_mut() {
        file.durable = file.data.clone();
    }
    inner.unsynced.clear();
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
        if !inner.files.contains_key(path) {
            if !flags.create {
                return Err(io::Error::new(io::ErrorKind::NotFound, path));
            }
            inner.files.insert(
                path.to_string(),
                MemFile {
                    data: Vec::new(),
                    durable: Vec::new(),
                },
            );
        }
        Ok(MemFileHandle {
            inner: self.inner.clone(),
            path: path.to_string(),
            pos: 0,
        })
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        inner.files.remove(path);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        let file = inner
            .files
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, from.to_string()))?;
        inner.files.remove(to);
        inner.files.insert(to.to_string(), file);
        inner
            .unsynced
            .retain(|(path, _, _)| path != from && path != to);
        Ok(())
    }

    fn exists(&self, path: &str) -> bool {
        self.inner.borrow().files.contains_key(path)
    }
}

pub struct MemFileHandle {
    inner: Rc<RefCell<Inner>>,
    path: String,
    pos: u64,
}

impl Read for MemFileHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let inner = self.inner.borrow();
        let file = inner
            .files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, self.path.clone()))?;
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
        let file = inner
            .files
            .get_mut(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, self.path.clone()))?;
        apply_write(&mut file.data, self.pos, buf);
        inner
            .unsynced
            .push((self.path.clone(), self.pos, buf.to_vec()));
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
        let file = inner
            .files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, self.path.clone()))?;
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
        if let Some(file) = inner.files.get_mut(&self.path) {
            file.durable = file.data.clone();
        }
        inner.unsynced.retain(|(p, _, _)| p != &self.path);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let inner = self.inner.borrow();
        let file = inner
            .files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, self.path.clone()))?;
        Ok(file.data.len() as u64)
    }

    fn set_len(&mut self, size: u64) -> io::Result<()> {
        let mut inner = self.inner.borrow_mut();
        MemVfs::tick(&mut inner)?;
        if let Some(file) = inner.files.get_mut(&self.path) {
            file.data.resize(size as usize, 0);
            file.durable.resize(size as usize, 0);
        }
        Ok(())
    }
}
