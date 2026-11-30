use crate::error::{DbError, DbResult};
use crate::storage::page::{PageId, HEADER_SIZE, PAGE_OVERFLOW, PAGE_SIZE};
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;

const OV_NEXT: usize = HEADER_SIZE;
const OV_LEN: usize = HEADER_SIZE + 4;
const OV_DATA: usize = HEADER_SIZE + 8;
const CHUNK: usize = PAGE_SIZE - OV_DATA;
/// Largest encoded row. Enforced on write so that a stored row can be read back.
pub const MAX_ROW: usize = 64 * 1024 * 1024;
const MAX_PAGES: usize = 1 << 16;

pub fn write_chain<V: Vfs>(storage: &Storage<V>, data: &[u8]) -> DbResult<PageId> {
    if data.len() > MAX_ROW {
        return Err(DbError::Runtime(format!(
            "row is {} bytes, the limit is {MAX_ROW}",
            data.len()
        )));
    }
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(CHUNK).collect()
    };
    let mut ids = Vec::with_capacity(chunks.len());
    for _ in &chunks {
        ids.push(storage.alloc_page()?);
    }
    for (i, chunk) in chunks.iter().enumerate() {
        let next = ids.get(i + 1).copied().unwrap_or(PageId::INVALID);
        let guard = storage.fetch(ids[i])?;
        let mut page = guard.write();
        page.set_kind(PAGE_OVERFLOW);
        page.write_u32(OV_NEXT, next.0);
        page.write_u16(OV_LEN, chunk.len() as u16);
        page.data[OV_DATA..OV_DATA + chunk.len()].copy_from_slice(chunk);
    }
    Ok(ids[0])
}

pub fn read_chain<V: Vfs>(
    storage: &Storage<V>,
    first: PageId,
    expected: usize,
) -> DbResult<Vec<u8>> {
    if expected > MAX_ROW {
        return Err(DbError::Corrupted("overflow value is too large".into()));
    }
    let mut out = Vec::with_capacity(expected.min(1 << 20));
    let mut current = first;
    let mut visited = 0usize;
    while current.is_valid() {
        if visited >= MAX_PAGES {
            return Err(DbError::Corrupted("overflow chain cycle".into()));
        }
        visited += 1;
        let guard = storage.fetch(current)?;
        let page = guard.read();
        if page.kind() != PAGE_OVERFLOW {
            return Err(DbError::Corrupted("not an overflow page".into()));
        }
        let next = PageId(page.read_u32(OV_NEXT));
        let len = page.read_u16(OV_LEN) as usize;
        if len > CHUNK {
            return Err(DbError::Corrupted("overflow chunk too large".into()));
        }
        out.extend_from_slice(&page.data[OV_DATA..OV_DATA + len]);
        if out.len() > expected {
            return Err(DbError::Corrupted(
                "overflow chain longer than expected".into(),
            ));
        }
        drop(page);
        drop(guard);
        current = next;
    }
    if out.len() != expected {
        return Err(DbError::Corrupted(format!(
            "overflow length {} does not match expected {expected}",
            out.len()
        )));
    }
    Ok(out)
}

pub fn free_chain<V: Vfs>(storage: &Storage<V>, first: PageId) {
    let mut current = first;
    let mut visited = 0usize;
    while current.is_valid() && visited < MAX_PAGES {
        visited += 1;
        let next = match storage.fetch(current) {
            Ok(guard) => {
                let page = guard.read();
                let next = PageId(page.read_u32(OV_NEXT));
                drop(page);
                drop(guard);
                next
            }
            Err(_) => return,
        };
        storage.free_page(current);
        current = next;
    }
}
