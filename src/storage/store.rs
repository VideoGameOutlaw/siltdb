use crate::error::{DbError, DbResult};
use crate::storage::buffer::{BufferGuard, BufferPool};
use crate::storage::page::{Page, PageId, HEADER_SIZE, PAGE_META};
use crate::storage::vfs::Vfs;
use crate::storage::wal::{Wal, WalRecord};

use std::cell::{Cell, RefCell};

pub const VERSION: u32 = 1;
const ROOT_COUNT: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootKind {
    Tables = 0,
    Columns = 1,
    Indexes = 2,
    Constraints = 3,
    Stats = 4,
}

#[derive(Clone, Debug)]
pub struct DbHeader {
    pub version: u32,
    pub page_count: u32,
    pub roots: [u32; ROOT_COUNT],
}

impl DbHeader {
    fn new() -> Self {
        DbHeader {
            version: VERSION,
            page_count: 0,
            roots: [0; ROOT_COUNT],
        }
    }

    fn parse(page: &Page) -> DbResult<Self> {
        if page.kind() != PAGE_META {
            return Err(DbError::Corrupted("page 0 is not a database header".into()));
        }
        let b = HEADER_SIZE;
        let version = page.read_u32(b);
        if version == 0 || version > VERSION {
            return Err(DbError::Corrupted(format!(
                "unsupported database version {version}"
            )));
        }
        let page_count = page.read_u32(b + 4);
        let mut roots = [0u32; ROOT_COUNT];
        for (i, root) in roots.iter_mut().enumerate() {
            *root = page.read_u32(b + 8 + i * 4);
        }
        Ok(DbHeader {
            version,
            page_count,
            roots,
        })
    }

    fn write(&self, page: &mut Page) {
        let b = HEADER_SIZE;
        page.set_kind(PAGE_META);
        page.write_u32(b, self.version);
        page.write_u32(b + 4, self.page_count);
        for (i, root) in self.roots.iter().enumerate() {
            page.write_u32(b + 8 + i * 4, *root);
        }
    }
}

pub struct Storage<V: Vfs> {
    vfs: V,
    path: String,
    wal_path: String,
    pool: BufferPool<V>,
    wal: RefCell<Wal<V>>,
    header: RefCell<DbHeader>,
    next_cts: Cell<u64>,
    durable_cts: Cell<u64>,
    free_pages: RefCell<Vec<PageId>>,
}

pub const WAL_CHECKPOINT_BYTES: u64 = 1 << 20;

impl<V: Vfs> Storage<V> {
    pub fn open(vfs: V, path: &str, pool_size: Option<usize>) -> DbResult<Self> {
        let wal_path = format!("{path}.wal");
        let pool = BufferPool::open(vfs.clone(), path, pool_size)?;
        let (wal, records) = Wal::open(&vfs, &wal_path)?;

        let mut committed = std::collections::HashSet::new();
        let mut max_commit_lsn = 0u64;
        let mut max_durable_lsn = 0u64;
        let mut max_cts = 0u64;
        for rec in &records {
            match rec {
                WalRecord::Commit { lsn, cts } => {
                    committed.insert(*cts);
                    max_commit_lsn = max_commit_lsn.max(*lsn);
                    max_cts = max_cts.max(*cts);
                }
                WalRecord::Checkpoint {
                    cts, durable_lsn, ..
                } => {
                    max_cts = max_cts.max(*cts);
                    max_durable_lsn = max_durable_lsn.max(*durable_lsn);
                }
                WalRecord::Page { .. } => {}
            }
        }
        pool.set_durable_lsn(max_commit_lsn.max(max_durable_lsn));

        let mut max_page = 0u32;
        for rec in &records {
            if let WalRecord::Page {
                lsn,
                cts,
                page_id,
                image,
            } = rec
            {
                if !committed.contains(cts) {
                    continue;
                }
                max_page = max_page.max(page_id.0);
                let current = match pool.cached_lsn(*page_id) {
                    Some(l) => Some(l),
                    None => pool.recovery_read(*page_id)?.map(|p| p.lsn()),
                };
                let needed = match current {
                    Some(l) => l < *lsn,
                    None => true,
                };
                if needed {
                    let page = Page::from_bytes(image)?;
                    if !page.verify() {
                        return Err(DbError::Corrupted("bad page image in WAL".into()));
                    }
                    pool.install_page(*page_id, page)?;
                }
            }
        }

        pool.flush_committed()?;
        pool.sync()?;

        let header = match pool.recovery_read(PageId(0))? {
            Some(page) if page.verify() && page.kind() == PAGE_META => DbHeader::parse(&page)?,
            _ => {
                if committed.is_empty() && pool.page_count() <= 1 {
                    let mut page = Page::new(PAGE_META);
                    let mut h = DbHeader::new();
                    h.page_count = 1;
                    h.write(&mut page);
                    page.seal();
                    pool.install_page(PageId(0), page)?;
                    pool.set_page_count(1);
                    pool.prepare_commit(0);
                    pool.flush_committed()?;
                    pool.sync()?;
                    h
                } else {
                    return Err(DbError::Corrupted("database header is unreadable".into()));
                }
            }
        };

        let highest = max_page.saturating_add(1);
        let page_count = header.page_count.max(pool.page_count()).max(highest);
        pool.set_page_count(page_count);
        let mut header = header;
        header.page_count = page_count;
        let recovered = !committed.is_empty();

        let storage = Storage {
            vfs,
            path: path.to_string(),
            wal_path: wal_path.clone(),
            pool,
            wal: RefCell::new(wal),
            header: RefCell::new(header),
            next_cts: Cell::new(max_cts.saturating_add(1)),
            durable_cts: Cell::new(max_cts),
            free_pages: RefCell::new(Vec::new()),
        };
        if recovered || storage.wal.borrow().end() >= WAL_CHECKPOINT_BYTES {
            storage.checkpoint()?;
        }
        Ok(storage)
    }

    pub fn vfs(&self) -> &V {
        &self.vfs
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn fetch(&self, page_id: PageId) -> DbResult<BufferGuard> {
        self.pool.fetch(page_id)
    }

    pub fn alloc_page(&self) -> DbResult<PageId> {
        if let Some(pid) = self.free_pages.borrow_mut().pop() {
            return Ok(pid);
        }
        self.pool.allocate()
    }

    pub fn free_page(&self, page_id: PageId) {
        if page_id.0 != 0 {
            self.free_pages.borrow_mut().push(page_id);
        }
    }

    pub fn page_count(&self) -> u32 {
        self.pool.page_count()
    }

    pub fn durable_cts(&self) -> u64 {
        self.durable_cts.get()
    }

    pub fn peek_next_cts(&self) -> u64 {
        self.next_cts.get()
    }

    pub fn take_cts(&self) -> u64 {
        let cts = self.next_cts.get();
        self.next_cts.set(cts + 1);
        cts
    }

    pub fn root(&self, kind: RootKind) -> u32 {
        self.header.borrow().roots[kind as usize]
    }

    pub fn set_root(&self, kind: RootKind, page: PageId) {
        self.header.borrow_mut().roots[kind as usize] = page.0;
    }

    fn sync_header_page(&self) -> DbResult<()> {
        let header = self.header.borrow().clone();
        let guard = self.pool.fetch(PageId(0))?;
        {
            let mut page = guard.write();
            header.write(&mut page);
            page.seal();
        }
        self.header.borrow_mut().page_count = self.pool.page_count();
        Ok(())
    }

    fn reload_header(&self) -> DbResult<()> {
        let guard = self.pool.fetch(PageId(0))?;
        let page = guard.read();
        let header = DbHeader::parse(&page)?;
        drop(page);
        drop(guard);
        *self.header.borrow_mut() = header;
        Ok(())
    }

    pub fn commit_apply<F>(&self, cts: u64, apply: F) -> DbResult<()>
    where
        F: FnOnce(&Self) -> DbResult<()>,
    {
        let free_before = self.free_pages.borrow().clone();
        self.pool.begin_apply();
        if let Err(e) = apply(self) {
            self.pool.rollback_apply();
            *self.free_pages.borrow_mut() = free_before;
            let _ = self.reload_header();
            return Err(e);
        }
        self.header.borrow_mut().page_count = self.pool.page_count();
        if let Err(e) = self.sync_header_page() {
            self.pool.rollback_apply();
            *self.free_pages.borrow_mut() = free_before;
            let _ = self.reload_header();
            return Err(e);
        }

        let start = self.wal.borrow().end();
        let lsn = self.wal.borrow_mut().begin_commit();
        let images = self.pool.prepare_commit(lsn);
        let result = {
            let mut wal = self.wal.borrow_mut();
            let mut res = Ok(());
            for (pid, image) in &images {
                if let Err(e) = wal.append_page(lsn, cts, *pid, image) {
                    res = Err(e);
                    break;
                }
            }
            if res.is_ok() {
                if let Err(e) = wal.append_commit(lsn, cts) {
                    res = Err(e);
                }
            }
            if res.is_ok() {
                if let Err(e) = wal.sync() {
                    res = Err(e);
                }
            }
            res
        };
        if let Err(e) = result {
            self.pool.rollback_apply();
            *self.free_pages.borrow_mut() = free_before;
            let _ = self.reload_header();
            let _ = self.wal.borrow_mut().truncate(start);
            return Err(e);
        }
        self.pool.commit_finalize(lsn);
        self.durable_cts.set(cts);
        self.next_cts.set(cts + 1);
        Ok(())
    }

    pub fn checkpoint(&self) -> DbResult<()> {
        self.pool.flush_committed()?;
        self.pool.sync()?;
        let cts = self.durable_cts.get();
        let lsn = self
            .wal
            .borrow()
            .next_lsn()
            .max(self.pool.durable_lsn().saturating_add(1));
        let temp = format!("{}.new", self.wal_path);
        let _ = self.vfs.remove(&temp);
        let checkpoint_lsn = {
            let (mut tmp, _) = Wal::open(&self.vfs, &temp)?;
            tmp.set_next_lsn(lsn);
            let checkpoint_lsn = tmp.begin_commit();
            tmp.append_checkpoint(
                checkpoint_lsn,
                cts,
                self.pool.durable_lsn(),
                self.pool.page_count(),
            )?;
            tmp.sync()?;
            checkpoint_lsn
        };
        self.vfs.rename(&temp, &self.wal_path)?;
        let (new_wal, _) = Wal::open(&self.vfs, &self.wal_path)?;
        *self.wal.borrow_mut() = new_wal;
        self.pool.commit_finalize(checkpoint_lsn);
        Ok(())
    }

    pub fn maybe_checkpoint(&self) -> DbResult<()> {
        if self.wal.borrow().end() >= WAL_CHECKPOINT_BYTES {
            self.checkpoint()?;
        }
        Ok(())
    }

    pub fn close(&self) -> DbResult<()> {
        self.pool.flush_committed()?;
        self.pool.sync()?;
        Ok(())
    }
}
