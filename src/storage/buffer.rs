use crate::error::{DbError, DbResult};
use crate::storage::page::{Page, PageId, PAGE_SIZE};
use crate::storage::vfs::{OpenFlags, Vfs, VfsFile};

use std::cell::{Ref, RefCell, RefMut};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::rc::Rc;

const DEFAULT_POOL_SIZE: usize = 256;

pub struct BufferPool<V: Vfs> {
    state: Rc<RefCell<PoolState<V>>>,
}

struct PoolState<V: Vfs> {
    frames: Vec<Rc<RefCell<Frame>>>,
    map: HashMap<PageId, usize>,
    clock: usize,
    file: V::File,
    page_count: u32,
    durable_lsn: u64,
    undo_page_count: u32,
}

struct Frame {
    page: Rc<RefCell<Page>>,
    page_id: PageId,
    pin: u32,
    ref_bit: bool,
    dirty: bool,
    needs_log: bool,
    lsn: u64,
    undo: Option<Undo>,
}

struct Undo {
    page: Page,
    lsn: u64,
    dirty: bool,
    needs_log: bool,
}

impl Frame {
    fn empty() -> Self {
        Frame {
            page: Rc::new(RefCell::new(Page::zeroed())),
            page_id: PageId::INVALID,
            pin: 0,
            ref_bit: false,
            dirty: false,
            needs_log: false,
            lsn: 0,
            undo: None,
        }
    }
}

impl<V: Vfs> BufferPool<V> {
    pub fn open(vfs: V, path: &str, pool_size: Option<usize>) -> DbResult<Self> {
        let file = vfs.open(path, OpenFlags::read_write_create())?;
        let len = file.len()?;
        let page_count = (len / PAGE_SIZE as u64) as u32;
        let size = pool_size.unwrap_or(DEFAULT_POOL_SIZE).max(4);
        let frames = (0..size)
            .map(|_| Rc::new(RefCell::new(Frame::empty())))
            .collect();
        Ok(BufferPool {
            state: Rc::new(RefCell::new(PoolState {
                frames,
                map: HashMap::new(),
                clock: 0,
                file,
                page_count,
                durable_lsn: 0,
                undo_page_count: 0,
            })),
        })
    }

    pub fn page_count(&self) -> u32 {
        self.state.borrow().page_count
    }

    pub fn set_page_count(&self, count: u32) {
        self.state.borrow_mut().page_count = count;
    }

    pub fn durable_lsn(&self) -> u64 {
        self.state.borrow().durable_lsn
    }

    pub fn cached_lsn(&self, page_id: PageId) -> Option<u64> {
        let st = self.state.borrow();
        st.map.get(&page_id).map(|&idx| st.frames[idx].borrow().lsn)
    }

    pub fn set_durable_lsn(&self, lsn: u64) {
        self.state.borrow_mut().durable_lsn = lsn;
    }

    pub fn fetch(&self, page_id: PageId) -> DbResult<BufferGuard> {
        let mut st = self.state.borrow_mut();
        if let Some(&idx) = st.map.get(&page_id) {
            let fr = st.frames[idx].clone();
            {
                let mut f = fr.borrow_mut();
                f.pin += 1;
                f.ref_bit = true;
            }
            let page = fr.borrow().page.clone();
            return Ok(BufferGuard { frame: fr, page });
        }
        if page_id.0 >= st.page_count {
            return Err(DbError::Internal(format!(
                "fetch of page {} beyond page count {}",
                page_id.0, st.page_count
            )));
        }
        let idx = Self::victim(&mut st)?;
        if st.frames[idx].borrow().dirty {
            Self::flush_frame(&mut st, idx)?;
        }
        let old = st.frames[idx].borrow().page_id;
        st.map.remove(&old);
        let mut page = Page::zeroed();
        let off = page_id.0 as u64 * PAGE_SIZE as u64;
        st.file.seek(SeekFrom::Start(off))?;
        st.file.read_exact(&mut page.data)?;
        if !page.verify() {
            return Err(DbError::Corrupted(format!(
                "checksum mismatch on page {}",
                page_id.0
            )));
        }
        let lsn = page.lsn();
        let fr = st.frames[idx].clone();
        let page_rc = Rc::new(RefCell::new(page));
        {
            let mut f = fr.borrow_mut();
            f.page = page_rc.clone();
            f.page_id = page_id;
            f.pin = 1;
            f.ref_bit = true;
            f.dirty = false;
            f.needs_log = false;
            f.lsn = lsn;
            f.undo = None;
        }
        st.map.insert(page_id, idx);
        Ok(BufferGuard {
            frame: fr,
            page: page_rc,
        })
    }

    fn victim(st: &mut PoolState<V>) -> DbResult<usize> {
        let len = st.frames.len();
        let max_attempts = len * 3;
        let mut attempts = 0usize;
        while attempts < max_attempts {
            attempts += 1;
            let idx = st.clock;
            st.clock = (st.clock + 1) % len;
            let mut f = st.frames[idx].borrow_mut();
            if f.pin > 0 {
                continue;
            }
            if f.dirty && (f.needs_log || f.lsn > st.durable_lsn) {
                continue;
            }
            if f.ref_bit {
                f.ref_bit = false;
                continue;
            }
            return Ok(idx);
        }
        let idx = st.frames.len();
        st.frames.push(Rc::new(RefCell::new(Frame::empty())));
        st.clock = idx;
        Ok(idx)
    }

    fn flush_frame(st: &mut PoolState<V>, idx: usize) -> DbResult<()> {
        let fr = st.frames[idx].clone();
        let mut f = fr.borrow_mut();
        if !f.dirty || f.page_id == PageId::INVALID {
            f.dirty = false;
            return Ok(());
        }
        if f.pin > 0 {
            return Err(DbError::Internal("flush of pinned page".into()));
        }
        if f.needs_log || f.lsn > st.durable_lsn {
            return Err(DbError::Internal(
                "refusing to flush unlogged or non-durable page".into(),
            ));
        }
        {
            let mut page = f.page.borrow_mut();
            page.seal();
            let off = f.page_id.0 as u64 * PAGE_SIZE as u64;
            st.file.seek(SeekFrom::Start(off))?;
            st.file.write_all(&page.data)?;
        }
        f.dirty = false;
        Ok(())
    }

    pub fn allocate(&self) -> DbResult<PageId> {
        let mut st = self.state.borrow_mut();
        let page_id = PageId(st.page_count);
        st.page_count += 1;
        let len = st.page_count as u64 * PAGE_SIZE as u64;
        st.file.set_len(len)?;
        let idx = Self::victim(&mut st)?;
        if st.frames[idx].borrow().dirty {
            Self::flush_frame(&mut st, idx)?;
        }
        let old = st.frames[idx].borrow().page_id;
        st.map.remove(&old);
        let mut page = Page::new(0);
        page.seal();
        let fr = st.frames[idx].clone();
        let page_rc = Rc::new(RefCell::new(page));
        {
            let mut f = fr.borrow_mut();
            f.page = page_rc;
            f.page_id = page_id;
            f.pin = 0;
            f.ref_bit = true;
            f.dirty = true;
            f.needs_log = true;
            f.lsn = 0;
            f.undo = None;
        }
        st.map.insert(page_id, idx);
        Ok(page_id)
    }

    pub fn begin_apply(&self) {
        let mut st = self.state.borrow_mut();
        st.undo_page_count = st.page_count;
    }

    pub fn rollback_apply(&self) {
        let mut st = self.state.borrow_mut();
        for fr in &st.frames {
            let mut f = fr.borrow_mut();
            if let Some(u) = f.undo.take() {
                *f.page.borrow_mut() = u.page;
                f.lsn = u.lsn;
                f.dirty = u.dirty;
                f.needs_log = u.needs_log;
            }
        }
        st.page_count = st.undo_page_count;
    }

    pub fn prepare_commit(&self, lsn: u64) -> Vec<(PageId, Vec<u8>)> {
        let st = self.state.borrow();
        let mut out = Vec::new();
        for fr in &st.frames {
            let mut f = fr.borrow_mut();
            if !f.needs_log || f.page_id == PageId::INVALID {
                continue;
            }
            let image = {
                let mut page = f.page.borrow_mut();
                page.set_lsn(lsn);
                page.seal();
                page.data.clone()
            };
            out.push((f.page_id, image));
            f.lsn = lsn;
            f.needs_log = false;
        }
        out
    }

    pub fn commit_finalize(&self, lsn: u64) {
        let mut st = self.state.borrow_mut();
        for fr in &st.frames {
            let mut f = fr.borrow_mut();
            if f.undo.is_some() {
                f.undo = None;
            }
        }
        if lsn > st.durable_lsn {
            st.durable_lsn = lsn;
        }
    }

    pub fn flush_committed(&self) -> DbResult<()> {
        let indices: Vec<usize> = {
            let st = self.state.borrow();
            st.frames
                .iter()
                .enumerate()
                .filter(|(_, fr)| {
                    let f = fr.borrow();
                    f.dirty && !f.needs_log && f.lsn <= st.durable_lsn && f.pin == 0
                })
                .map(|(i, _)| i)
                .collect()
        };
        let mut st = self.state.borrow_mut();
        for idx in indices {
            Self::flush_frame(&mut st, idx)?;
        }
        Ok(())
    }

    pub fn sync(&self) -> DbResult<()> {
        let mut st = self.state.borrow_mut();
        st.file.sync_all()?;
        Ok(())
    }

    pub fn close(&self) -> DbResult<()> {
        self.flush_committed()?;
        self.sync()
    }

    pub fn recovery_read(&self, page_id: PageId) -> DbResult<Option<Page>> {
        let mut st = self.state.borrow_mut();
        let off = page_id.0 as u64 * PAGE_SIZE as u64;
        let len = st.file.len()?;
        if off + PAGE_SIZE as u64 > len {
            return Ok(None);
        }
        let mut page = Page::zeroed();
        st.file.seek(SeekFrom::Start(off))?;
        st.file.read_exact(&mut page.data)?;
        if page.verify() {
            Ok(Some(page))
        } else {
            Ok(None)
        }
    }

    pub fn install_page(&self, page_id: PageId, page: Page) -> DbResult<()> {
        let mut st = self.state.borrow_mut();
        if page_id.0 >= st.page_count {
            st.page_count = page_id.0 + 1;
            let len = st.page_count as u64 * PAGE_SIZE as u64;
            st.file.set_len(len)?;
        }
        let idx = match st.map.get(&page_id) {
            Some(&idx) => idx,
            None => {
                let idx = Self::victim(&mut st)?;
                if st.frames[idx].borrow().dirty {
                    Self::flush_frame(&mut st, idx)?;
                }
                let old = st.frames[idx].borrow().page_id;
                st.map.remove(&old);
                st.map.insert(page_id, idx);
                idx
            }
        };
        let lsn = page.lsn();
        let fr = st.frames[idx].clone();
        {
            let mut f = fr.borrow_mut();
            *f.page.borrow_mut() = page;
            f.page_id = page_id;
            f.dirty = true;
            f.needs_log = false;
            f.lsn = lsn;
            f.undo = None;
        }
        Ok(())
    }
}

pub struct BufferGuard {
    frame: Rc<RefCell<Frame>>,
    page: Rc<RefCell<Page>>,
}

impl BufferGuard {
    pub fn page_id(&self) -> PageId {
        self.frame.borrow().page_id
    }

    pub fn read(&self) -> Ref<'_, Page> {
        self.page.borrow()
    }

    pub fn write(&self) -> RefMut<'_, Page> {
        {
            let mut f = self.frame.borrow_mut();
            if f.undo.is_none() {
                let snapshot = f.page.borrow().clone();
                f.undo = Some(Undo {
                    page: snapshot,
                    lsn: f.lsn,
                    dirty: f.dirty,
                    needs_log: f.needs_log,
                });
            }
            f.dirty = true;
            f.needs_log = true;
        }
        self.page.borrow_mut()
    }

    pub fn modify(&self, f: impl FnOnce(&mut Page)) {
        f(&mut self.write());
    }

    pub fn lsn(&self) -> u64 {
        self.frame.borrow().lsn
    }
}

impl Drop for BufferGuard {
    fn drop(&mut self) {
        let mut f = self.frame.borrow_mut();
        if f.pin > 0 {
            f.pin -= 1;
        }
    }
}
