use crate::error::{DbError, DbResult};
use crate::storage::buffer::{BufferGuard, BufferPool};
use crate::storage::page::{Page, PageId, HEADER_SIZE, PAGE_MAGIC, PAGE_META, PAGE_SIZE};
use crate::storage::vfs::Vfs;
use crate::storage::wal::{Wal, WalRecord};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};

/// Version 2 stores index entries for rows with NULL key columns. Version 1
/// files are upgraded on open by rebuilding their indexes.
pub const VERSION: u32 = 2;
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
    /// Timestamp of the last commit. Together with the page's own LSN this
    /// makes a cleanly closed database file complete without its log.
    pub commit_ts: u64,
}

/// Offset of `commit_ts` within the header body.
const H_COMMIT_TS: usize = 8 + ROOT_COUNT * 4 + 4;

impl DbHeader {
    fn new() -> Self {
        DbHeader {
            version: VERSION,
            page_count: 0,
            roots: [0; ROOT_COUNT],
            commit_ts: 0,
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
            commit_ts: page.read_u64(b + H_COMMIT_TS),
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
        page.write_u64(b + H_COMMIT_TS, self.commit_ts);
    }
}

fn initial_header() -> (DbHeader, Page) {
    let mut page = Page::new(PAGE_META);
    let mut header = DbHeader::new();
    header.page_count = 1;
    header.write(&mut page);
    page.seal();
    (header, page)
}

/// True if the first page is what an interrupted creation can leave behind:
/// nothing, zeros, or a torn copy of the initial header. Anything else belongs
/// to someone and must not be overwritten.
fn is_unfinished(prefix: &[u8]) -> bool {
    let (_, page) = initial_header();
    prefix
        .iter()
        .zip(&page.data)
        .all(|(b, expected)| *b == 0 || b == expected)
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
    /// Heap pages that vacuum made room in, by heap. A hint only: it is not
    /// stored, and an entry is checked before it is used.
    space: RefCell<HashMap<PageId, BTreeSet<PageId>>>,
    /// Set when the log state on disk is unknown; every later write is refused.
    poisoned: Cell<bool>,
}

pub const WAL_CHECKPOINT_BYTES: u64 = 1 << 20;

impl<V: Vfs> Storage<V> {
    pub fn open(vfs: V, path: &str, pool_size: Option<usize>) -> DbResult<Self> {
        let wal_path = format!("{path}.wal");
        let pool = BufferPool::open(vfs.clone(), path, pool_size)?;
        let prefix = pool.raw_prefix()?;
        if !vfs.exists(&wal_path) && !prefix.starts_with(&PAGE_MAGIC) && !is_unfinished(&prefix) {
            return Err(DbError::Corrupted(format!(
                "{path} is not a SiltDB database"
            )));
        }
        let file_len = pool.file_len()?;
        let (mut wal, records) = Wal::open(&vfs, &wal_path)?;
        vfs.sync_parent(path)?;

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
            Some(page) if page.kind() == PAGE_META => {
                // The header is part of every commit, so no page has a newer
                // LSN. A log that starts over must continue from here.
                wal.set_next_lsn(page.lsn().saturating_add(1));
                let lsn = pool.durable_lsn().max(page.lsn());
                pool.set_durable_lsn(lsn);
                DbHeader::parse(&page)?
            }
            _ => {
                if committed.is_empty() && is_unfinished(&prefix) && file_len <= PAGE_SIZE as u64 {
                    let (h, page) = initial_header();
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

        if header.page_count > pool.page_count() {
            return Err(DbError::Corrupted(format!(
                "file has {} pages, the header says {}",
                pool.page_count(),
                header.page_count
            )));
        }
        let highest = max_page.saturating_add(1);
        let page_count = header.page_count.max(pool.page_count()).max(highest);
        pool.set_page_count(page_count);
        let mut header = header;
        header.page_count = page_count;
        max_cts = max_cts.max(header.commit_ts);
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
            space: RefCell::new(HashMap::new()),
            poisoned: Cell::new(false),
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

    pub fn note_space(&self, heap: PageId, page: PageId) {
        self.space
            .borrow_mut()
            .entry(heap)
            .or_default()
            .insert(page);
    }

    /// A page with room, judged by `fits`. Pages that turn out too full are
    /// dropped from the hints.
    pub fn take_space(
        &self,
        heap: PageId,
        fits: impl Fn(PageId) -> DbResult<bool>,
    ) -> DbResult<Option<PageId>> {
        loop {
            let candidate = match self.space.borrow_mut().get_mut(&heap) {
                Some(pages) => pages.pop_first(),
                None => None,
            };
            match candidate {
                // The heap's own hint takes over for the inserts that follow.
                Some(page) if fits(page)? => return Ok(Some(page)),
                Some(_) => {}
                None => return Ok(None),
            }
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

    /// Make timestamps up to `cts` count as committed.
    pub fn raise_cts(&self, cts: u64) {
        self.durable_cts.set(self.durable_cts.get().max(cts));
        self.next_cts.set(self.next_cts.get().max(cts + 1));
    }

    pub fn version(&self) -> u32 {
        self.header.borrow().version
    }

    pub fn set_version(&self, version: u32) {
        self.header.borrow_mut().version = version;
    }

    fn check_usable(&self) -> DbResult<()> {
        if self.poisoned.get() {
            return Err(DbError::Io(std::io::Error::other(
                "an earlier log write failed; reopen the database to recover",
            )));
        }
        Ok(())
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
        self.check_usable()?;
        let free_before = self.free_pages.borrow().clone();
        self.pool.begin_apply();
        if let Err(e) = apply(self) {
            self.pool.rollback_apply();
            *self.free_pages.borrow_mut() = free_before;
            let _ = self.reload_header();
            return Err(e);
        }
        {
            let mut header = self.header.borrow_mut();
            header.page_count = self.pool.page_count();
            header.commit_ts = cts;
        }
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
                    // After a failed fsync nobody knows what is on disk, and a
                    // retry can report success for data that was dropped.
                    self.poisoned.set(true);
                    res = Err(e);
                }
            }
            res
        };
        if let Err(e) = result {
            self.pool.rollback_apply();
            *self.free_pages.borrow_mut() = free_before;
            let _ = self.reload_header();
            if self.wal.borrow_mut().truncate(start, lsn).is_err() {
                self.poisoned.set(true);
            }
            return Err(e);
        }
        self.pool.commit_finalize(lsn);
        self.durable_cts.set(cts);
        self.next_cts.set(cts + 1);
        Ok(())
    }

    pub fn checkpoint(&self) -> DbResult<()> {
        self.check_usable()?;
        self.pool.flush_committed()?;
        if let Err(e) = self.pool.sync() {
            self.poisoned.set(true);
            return Err(e);
        }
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
        // From the rename on, the open WAL handle may point at an unlinked
        // file, so any failure has to stop further commits.
        let switched = self.switch_wal(&temp);
        if switched.is_err() {
            self.poisoned.set(true);
        }
        switched?;
        self.pool.commit_finalize(checkpoint_lsn);
        Ok(())
    }

    fn switch_wal(&self, temp: &str) -> DbResult<()> {
        self.vfs.rename(temp, &self.wal_path)?;
        self.vfs.sync_parent(&self.wal_path)?;
        let (new_wal, _) = Wal::open(&self.vfs, &self.wal_path)?;
        *self.wal.borrow_mut() = new_wal;
        Ok(())
    }

    /// Checkpoint if the log has grown. Called after a commit is already
    /// durable, so a failure here is not a failure of that commit: the log
    /// still has everything and the next commit tries again.
    pub fn checkpoint_if_needed(&self) {
        let _ = self.maybe_checkpoint();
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
