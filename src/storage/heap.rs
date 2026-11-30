use crate::error::{DbError, DbResult};
use crate::storage::overflow::{free_chain, read_chain, write_chain};
use crate::storage::page::{Page, PageId, HEADER_SIZE, PAGE_HEAP, PAGE_HEAP_META, PAGE_SIZE};
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;

use std::borrow::Cow;

const M_FIRST: usize = HEADER_SIZE;
const M_LAST: usize = HEADER_SIZE + 4;
const M_COUNT: usize = HEADER_SIZE + 8;
const M_HINT: usize = HEADER_SIZE + 12;

const D_NEXT: usize = HEADER_SIZE;
const D_PREV: usize = HEADER_SIZE + 4;
const D_SLOTS: usize = HEADER_SIZE + 8;
const D_FREE_START: usize = HEADER_SIZE + 10;
const D_FREE_END: usize = HEADER_SIZE + 12;
const D_BODY: usize = HEADER_SIZE + 16;
const SLOT_SIZE: usize = 4;

pub const RH_XMIN: usize = 0;
pub const RH_XMAX: usize = 8;
const RH_FLAGS: usize = 16;
const RH_OVERFLOW: usize = 20;
const RH_LEN: usize = 24;
pub const RH_SIZE: usize = 32;
const FLAG_OVERFLOW: u8 = 1;
const MAX_INLINE: usize = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rid {
    pub page: u32,
    pub slot: u16,
}

impl Rid {
    pub fn to_i64(self) -> i64 {
        ((self.page as u64) << 16 | self.slot as u64) as i64
    }

    pub fn from_i64(v: i64) -> Option<Rid> {
        if v < 0 {
            return None;
        }
        let u = v as u64;
        Some(Rid {
            page: (u >> 16) as u32,
            slot: u as u16,
        })
    }
}

#[derive(Clone, Debug)]
pub struct StoredRecord {
    pub rid: Rid,
    pub xmin: u64,
    pub xmax: u64,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct Heap {
    pub meta_page: PageId,
}

impl Heap {
    pub fn create<V: Vfs>(storage: &Storage<V>) -> DbResult<Heap> {
        let pid = storage.alloc_page()?;
        let guard = storage.fetch(pid)?;
        {
            let mut page = guard.write();
            page.data.fill(0);
            page.set_kind(PAGE_HEAP_META);
        }
        Ok(Heap { meta_page: pid })
    }

    pub fn from_meta(meta_page: PageId) -> Heap {
        Heap { meta_page }
    }

    fn meta<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<(PageId, PageId, u32, PageId)> {
        let guard = storage.fetch(self.meta_page)?;
        let page = guard.read();
        if page.kind() != PAGE_HEAP_META {
            return Err(DbError::Corrupted("heap meta page has wrong kind".into()));
        }
        Ok((
            PageId(page.read_u32(M_FIRST)),
            PageId(page.read_u32(M_LAST)),
            page.read_u32(M_COUNT),
            PageId(page.read_u32(M_HINT)),
        ))
    }

    fn set_meta<V: Vfs>(
        &self,
        storage: &Storage<V>,
        first: PageId,
        last: PageId,
        count: u32,
        hint: PageId,
    ) -> DbResult<()> {
        let guard = storage.fetch(self.meta_page)?;
        let mut page = guard.write();
        page.write_u32(M_FIRST, first.0);
        page.write_u32(M_LAST, last.0);
        page.write_u32(M_COUNT, count);
        page.write_u32(M_HINT, hint.0);
        Ok(())
    }

    pub fn count<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<u32> {
        Ok(self.meta(storage)?.2)
    }

    pub fn insert<V: Vfs>(
        &self,
        storage: &Storage<V>,
        xmin: u64,
        xmax: u64,
        data: &[u8],
    ) -> DbResult<Rid> {
        let (first, last, count, hint) = self.meta(storage)?;
        let (flags, overflow, stored_len, inline): (u8, PageId, u32, &[u8]) =
            if data.len() > MAX_INLINE {
                let chain = write_chain(storage, data)?;
                (FLAG_OVERFLOW, chain, data.len() as u32, &[])
            } else {
                (0, PageId::INVALID, data.len() as u32, data)
            };
        let rec_len = RH_SIZE + inline.len();
        let mut record = Vec::with_capacity(rec_len);
        record.extend_from_slice(&xmin.to_le_bytes());
        record.extend_from_slice(&xmax.to_le_bytes());
        record.push(flags);
        record.extend_from_slice(&[0u8; 3]);
        record.extend_from_slice(&overflow.0.to_le_bytes());
        record.extend_from_slice(&stored_len.to_le_bytes());
        record.extend_from_slice(&[0u8; 4]);
        record.extend_from_slice(inline);

        let (target, new_first, new_last) = if first.0 == 0 {
            let pid = self.new_data_page(storage, PageId(0), PageId(0))?;
            (pid, pid, pid)
        } else {
            let mut chosen = None;
            if hint.0 != 0 && self.page_has_space(storage, hint, rec_len)? {
                chosen = Some(hint);
            }
            if chosen.is_none() && self.page_has_space(storage, last, rec_len)? {
                chosen = Some(last);
            }
            if chosen.is_none() {
                chosen = storage.take_space(self.meta_page, |pid| {
                    self.page_has_space(storage, pid, rec_len)
                })?;
            }
            match chosen {
                Some(pid) => (pid, first, last),
                None => {
                    let next = self.new_data_page(storage, last, PageId(0))?;
                    let prev_guard = storage.fetch(last)?;
                    {
                        let mut prev = prev_guard.write();
                        prev.write_u32(D_NEXT, next.0);
                    }
                    (next, first, next)
                }
            }
        };

        let slot = {
            let guard = storage.fetch(target)?;
            if guard.read().kind() != PAGE_HEAP {
                return Err(DbError::Corrupted("heap page has wrong kind".into()));
            }
            let mut page = guard.write();
            insert_into_page(&mut page, &record)?
        };
        self.set_meta(
            storage,
            new_first,
            new_last,
            count.saturating_add(1),
            target,
        )?;
        Ok(Rid {
            page: target.0,
            slot,
        })
    }

    fn new_data_page<V: Vfs>(
        &self,
        storage: &Storage<V>,
        prev: PageId,
        next: PageId,
    ) -> DbResult<PageId> {
        let pid = storage.alloc_page()?;
        let guard = storage.fetch(pid)?;
        {
            let mut page = guard.write();
            page.data.fill(0);
            page.set_kind(PAGE_HEAP);
            page.write_u32(D_NEXT, next.0);
            page.write_u32(D_PREV, prev.0);
            page.write_u16(D_SLOTS, 0);
            page.write_u16(D_FREE_START, D_BODY as u16);
            page.write_u16(D_FREE_END, PAGE_SIZE as u16);
        }
        Ok(pid)
    }

    fn page_has_space<V: Vfs>(
        &self,
        storage: &Storage<V>,
        pid: PageId,
        rec_len: usize,
    ) -> DbResult<bool> {
        let guard = storage.fetch(pid)?;
        let page = guard.read();
        if page.kind() != PAGE_HEAP {
            return Err(DbError::Corrupted("heap page has wrong kind".into()));
        }
        Ok(has_space(&page, rec_len))
    }

    pub fn set_xmax<V: Vfs>(&self, storage: &Storage<V>, rid: Rid, xmax: u64) -> DbResult<()> {
        let guard = storage.fetch(PageId(rid.page))?;
        if guard.read().kind() != PAGE_HEAP {
            return Err(DbError::Corrupted("heap page has wrong kind".into()));
        }
        let mut page = guard.write();
        let len = slot_len(&page, rid.slot)?;
        let off = slot_off(&page, rid.slot)?;
        if len < RH_SIZE {
            return Err(DbError::Corrupted("short heap record".into()));
        }
        page.write_u64(off + RH_XMAX, xmax);
        Ok(())
    }

    pub fn read<V: Vfs>(&self, storage: &Storage<V>, rid: Rid) -> DbResult<StoredRecord> {
        let guard = storage.fetch(PageId(rid.page))?;
        let page = guard.read();
        if page.kind() != PAGE_HEAP {
            return Err(DbError::Corrupted("heap page has wrong kind".into()));
        }
        let (xmin, xmax, data) = record_at(storage, &page, rid.slot)?;
        Ok(StoredRecord {
            rid,
            xmin,
            xmax,
            data: data.into_owned(),
        })
    }

    pub fn scan<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<Vec<StoredRecord>> {
        let mut out = Vec::new();
        self.for_each(storage, |rid, (xmin, xmax), data| {
            out.push(StoredRecord {
                rid,
                xmin,
                xmax,
                data: data.to_vec(),
            });
            Ok(())
        })?;
        Ok(out)
    }

    /// Visit every stored version as `(rid, (xmin, xmax), bytes)`.
    pub fn for_each<V: Vfs>(
        &self,
        storage: &Storage<V>,
        mut visit: impl FnMut(Rid, (u64, u64), &[u8]) -> DbResult<()>,
    ) -> DbResult<()> {
        let (first, _last, _count, _hint) = self.meta(storage)?;
        let mut current = first;
        let mut pages = 0u32;
        let limit = storage.page_count();
        while current.0 != 0 {
            pages += 1;
            if pages > limit {
                return Err(DbError::Corrupted("heap page chain cycle".into()));
            }
            let guard = storage.fetch(current)?;
            let page = guard.read();
            if page.kind() != PAGE_HEAP {
                return Err(DbError::Corrupted("heap page has wrong kind".into()));
            }
            for slot in 0..page.read_u16(D_SLOTS) {
                if slot_len(&page, slot)? == 0 {
                    continue;
                }
                let (xmin, xmax, data) = record_at(storage, &page, slot)?;
                let rid = Rid {
                    page: current.0,
                    slot,
                };
                visit(rid, (xmin, xmax), &data)?;
            }
            current = PageId(page.read_u32(D_NEXT));
        }
        Ok(())
    }

    /// Remove a dead version and compact its page. The slot can be reused, so
    /// the caller must first remove every index entry that leads to it.
    pub fn vacuum_row<V: Vfs>(&self, storage: &Storage<V>, rid: Rid) -> DbResult<()> {
        let overflow = {
            let guard = storage.fetch(PageId(rid.page))?;
            let mut page = guard.write();
            if page.kind() != PAGE_HEAP {
                return Err(DbError::Corrupted("heap page has wrong kind".into()));
            }
            let (len, off) = (slot_len(&page, rid.slot)?, slot_off(&page, rid.slot)?);
            if len == 0 {
                return Ok(());
            }
            if len < RH_SIZE {
                return Err(DbError::Corrupted("short heap record".into()));
            }
            let flags = page.data[off + RH_FLAGS];
            let ov = PageId(page.read_u32(off + RH_OVERFLOW));
            page.write_u16(slot_pos(rid.slot), 0);
            page.write_u16(slot_pos(rid.slot) + 2, 0);
            compact(&mut page);
            storage.note_space(self.meta_page, PageId(rid.page));
            if flags & FLAG_OVERFLOW != 0 {
                Some(ov)
            } else {
                None
            }
        };
        if let Some(ov) = overflow {
            if ov.is_valid() {
                free_chain(storage, ov);
            }
        }
        Ok(())
    }
}

/// Structural check for a heap page that just came from disk. A page can carry
/// a valid checksum and still be nonsense if something else wrote the file.
pub(crate) fn check_page(page: &Page) -> DbResult<()> {
    let bad = |what: &str| Err(DbError::Corrupted(format!("heap page has {what}")));
    let slots = page.read_u16(D_SLOTS) as usize;
    if D_BODY + slots * SLOT_SIZE > PAGE_SIZE {
        return bad("too many slots");
    }
    let free_start = page.read_u16(D_FREE_START) as usize;
    let free_end = page.read_u16(D_FREE_END) as usize;
    if free_end != PAGE_SIZE - slots * SLOT_SIZE || free_start < D_BODY || free_start > free_end {
        return bad("bad free space bounds");
    }
    for slot in 0..slots {
        let pos = slot_pos(slot as u16);
        let off = page.read_u16(pos) as usize;
        let len = page.read_u16(pos + 2) as usize;
        if len != 0 && (len < RH_SIZE || off < D_BODY || off + len > free_start) {
            return bad("a record outside its bounds");
        }
    }
    Ok(())
}

fn slot_pos(slot: u16) -> usize {
    PAGE_SIZE - SLOT_SIZE * (slot as usize + 1)
}

fn slot_off(page: &Page, slot: u16) -> DbResult<usize> {
    let slots = page.read_u16(D_SLOTS);
    if slot >= slots {
        return Err(DbError::Corrupted(format!("slot {slot} out of range")));
    }
    Ok(page.read_u16(slot_pos(slot)) as usize)
}

fn slot_len(page: &Page, slot: u16) -> DbResult<usize> {
    let slots = page.read_u16(D_SLOTS);
    if slot >= slots {
        return Err(DbError::Corrupted(format!("slot {slot} out of range")));
    }
    Ok(page.read_u16(slot_pos(slot) + 2) as usize)
}

fn has_space(page: &Page, rec_len: usize) -> bool {
    let free_start = page.read_u16(D_FREE_START) as usize;
    let free_end = page.read_u16(D_FREE_END) as usize;
    let slots = page.read_u16(D_SLOTS);
    let mut free_slot = false;
    for slot in 0..slots {
        if page.read_u16(slot_pos(slot) + 2) == 0 {
            free_slot = true;
            break;
        }
    }
    let slot_cost = if free_slot { 0 } else { SLOT_SIZE };
    free_end >= free_start + rec_len + slot_cost && free_end <= PAGE_SIZE
}

fn insert_into_page(page: &mut Page, record: &[u8]) -> DbResult<u16> {
    if !has_space(page, record.len()) {
        return Err(DbError::Full);
    }
    let free_start = page.read_u16(D_FREE_START) as usize;
    let slots = page.read_u16(D_SLOTS);
    let mut free_slot = None;
    for slot in 0..slots {
        if page.read_u16(slot_pos(slot) + 2) == 0 {
            free_slot = Some(slot);
            break;
        }
    }
    let slot = match free_slot {
        Some(slot) => slot,
        None => {
            let new_end = page.read_u16(D_FREE_END) as usize - SLOT_SIZE;
            page.write_u16(D_FREE_END, new_end as u16);
            page.write_u16(D_SLOTS, slots + 1);
            slots
        }
    };
    page.data[free_start..free_start + record.len()].copy_from_slice(record);
    page.write_u16(slot_pos(slot), free_start as u16);
    page.write_u16(slot_pos(slot) + 2, record.len() as u16);
    page.write_u16(D_FREE_START, (free_start + record.len()) as u16);
    Ok(slot)
}

fn record_at<'a, V: Vfs>(
    storage: &Storage<V>,
    page: &'a Page,
    slot: u16,
) -> DbResult<(u64, u64, Cow<'a, [u8]>)> {
    let len = slot_len(page, slot)?;
    let off = slot_off(page, slot)?;
    if len < RH_SIZE || off < D_BODY || off + len > PAGE_SIZE {
        return Err(DbError::Corrupted("invalid heap record bounds".into()));
    }
    let xmin = page.read_u64(off + RH_XMIN);
    let xmax = page.read_u64(off + RH_XMAX);
    let flags = page.data[off + RH_FLAGS];
    let overflow = PageId(page.read_u32(off + RH_OVERFLOW));
    let total = page.read_u32(off + RH_LEN) as usize;
    let data = if flags & FLAG_OVERFLOW != 0 {
        if !overflow.is_valid() {
            return Err(DbError::Corrupted("overflow flag without page".into()));
        }
        Cow::Owned(read_chain(storage, overflow, total)?)
    } else {
        let inline = &page.data[off + RH_SIZE..off + len];
        if inline.len() != total {
            return Err(DbError::Corrupted("heap record length mismatch".into()));
        }
        Cow::Borrowed(inline)
    };
    Ok((xmin, xmax, data))
}

fn compact(page: &mut Page) {
    let slots = page.read_u16(D_SLOTS);
    let mut live: Vec<(u16, Vec<u8>)> = Vec::new();
    for slot in 0..slots {
        let len = page.read_u16(slot_pos(slot) + 2) as usize;
        if len == 0 {
            continue;
        }
        let off = page.read_u16(slot_pos(slot)) as usize;
        if len >= RH_SIZE && off + len <= PAGE_SIZE {
            live.push((slot, page.data[off..off + len].to_vec()));
        }
    }
    let mut cursor = D_BODY;
    for (slot, bytes) in live {
        page.data[cursor..cursor + bytes.len()].copy_from_slice(&bytes);
        page.write_u16(slot_pos(slot), cursor as u16);
        cursor += bytes.len();
    }
    page.write_u16(D_FREE_START, cursor as u16);
}
