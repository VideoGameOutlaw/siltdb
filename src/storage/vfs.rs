pub use crate::storage::memvfs::{CrashPolicy, MemFileHandle, MemVfs};

use std::io::{self, Read, Seek, Write};

pub trait VfsFile: Read + Write + Seek {
    fn sync_all(&mut self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn set_len(&mut self, size: u64) -> io::Result<()>;

    /// Take an exclusive advisory lock. `Ok(false)` means another handle,
    /// usually another process, already holds it. The lock lasts until the
    /// handle is dropped or the process dies.
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        Ok(true)
    }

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

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        match self.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {
                Ok(true)
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

pub trait Vfs: Clone {
    type File: VfsFile;

    fn open(&self, path: &str, flags: OpenFlags) -> io::Result<Self::File>;
    fn remove(&self, path: &str) -> io::Result<()>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn exists(&self, path: &str) -> bool;
    /// Make directory changes (creation, rename, removal) around `path`
    /// durable. Without this a rename can be undone by a power failure even
    /// though the renamed file itself was synced.
    fn sync_parent(&self, path: &str) -> io::Result<()>;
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

    fn sync_parent(&self, path: &str) -> io::Result<()> {
        if cfg!(not(unix)) {
            return Ok(());
        }
        let parent = match std::path::Path::new(path).parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => std::path::Path::new("."),
        };
        std::fs::File::open(parent)?.sync_all()
    }
}
