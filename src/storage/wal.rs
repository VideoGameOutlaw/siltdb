use crate::error::{DbError, DbResult};
use crate::storage::page::{crc32, PageId, PAGE_SIZE};
use crate::storage::vfs::{OpenFlags, Vfs, VfsFile};

use std::io::{Seek, SeekFrom, Write};

const REC_HEADER: usize = 32;
const MAX_RECORD: usize = PAGE_SIZE + 64;

pub const REC_PAGE: u8 = 1;
pub const REC_COMMIT: u8 = 2;
pub const REC_CHECKPOINT: u8 = 3;

#[derive(Clone, Debug)]
pub enum WalRecord {
    Page {
        lsn: u64,
        cts: u64,
        page_id: PageId,
        image: Vec<u8>,
    },
    Commit {
        lsn: u64,
        cts: u64,
    },
    Checkpoint {
        lsn: u64,
        cts: u64,
        durable_lsn: u64,
        page_count: u32,
    },
}

impl WalRecord {
    pub fn lsn(&self) -> u64 {
        match self {
            WalRecord::Page { lsn, .. } => *lsn,
            WalRecord::Commit { lsn, .. } => *lsn,
            WalRecord::Checkpoint { lsn, .. } => *lsn,
        }
    }

    pub fn cts(&self) -> u64 {
        match self {
            WalRecord::Page { cts, .. } => *cts,
            WalRecord::Commit { cts, .. } => *cts,
            WalRecord::Checkpoint { cts, .. } => *cts,
        }
    }
}

pub struct Wal<V: Vfs> {
    file: V::File,
    end: u64,
    next_lsn: u64,
}

impl<V: Vfs> Wal<V> {
    pub fn open(vfs: &V, path: &str) -> DbResult<(Self, Vec<WalRecord>)> {
        let mut file = vfs.open(path, OpenFlags::read_write_create())?;
        let (records, _valid_len, safe_len) = scan(&mut file)?;
        let len = file.len()?;
        if safe_len < len {
            file.set_len(safe_len)?;
            file.sync_all()?;
        }
        let max_lsn = records.iter().map(|r| r.lsn()).max().unwrap_or(0);
        let next_lsn = max_lsn.max(safe_len).saturating_add(1);
        file.seek(SeekFrom::Start(safe_len))?;
        Ok((
            Wal {
                file,
                end: safe_len,
                next_lsn,
            },
            records,
        ))
    }

    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }

    pub fn set_next_lsn(&mut self, lsn: u64) {
        self.next_lsn = self.next_lsn.max(lsn);
    }

    pub fn begin_commit(&mut self) -> u64 {
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        lsn
    }

    pub fn append_page(
        &mut self,
        lsn: u64,
        cts: u64,
        page_id: PageId,
        image: &[u8],
    ) -> DbResult<()> {
        let mut payload = Vec::with_capacity(4 + image.len());
        payload.extend_from_slice(&page_id.0.to_le_bytes());
        payload.extend_from_slice(image);
        self.write_record(lsn, cts, REC_PAGE, &payload)
    }

    pub fn append_commit(&mut self, lsn: u64, cts: u64) -> DbResult<()> {
        self.write_record(lsn, cts, REC_COMMIT, &[])
    }

    pub fn append_checkpoint(
        &mut self,
        lsn: u64,
        cts: u64,
        durable_lsn: u64,
        page_count: u32,
    ) -> DbResult<()> {
        let mut payload = Vec::with_capacity(20);
        payload.extend_from_slice(&durable_lsn.to_le_bytes());
        payload.extend_from_slice(&cts.to_le_bytes());
        payload.extend_from_slice(&page_count.to_le_bytes());
        self.write_record(lsn, cts, REC_CHECKPOINT, &payload)
    }

    fn write_record(&mut self, lsn: u64, cts: u64, typ: u8, payload: &[u8]) -> DbResult<()> {
        if payload.len() > MAX_RECORD {
            return Err(DbError::Internal("WAL record too large".into()));
        }
        let mut rec = Vec::with_capacity(REC_HEADER + payload.len());
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        rec.extend_from_slice(&[0u8; 4]);
        rec.extend_from_slice(&lsn.to_le_bytes());
        rec.extend_from_slice(&cts.to_le_bytes());
        rec.push(typ);
        rec.extend_from_slice(&[0u8; 7]);
        rec.extend_from_slice(payload);
        let crc = crc32(&rec[8..]);
        rec[4..8].copy_from_slice(&crc.to_le_bytes());
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&rec)?;
        self.end += rec.len() as u64;
        Ok(())
    }

    pub fn sync(&mut self) -> DbResult<()> {
        self.file.sync_all()?;
        Ok(())
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn truncate(&mut self, offset: u64) -> DbResult<()> {
        self.file.set_len(offset)?;
        self.end = offset;
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }
}

fn scan<F: VfsFile>(file: &mut F) -> DbResult<(Vec<WalRecord>, u64, u64)> {
    let len = file.len()?;
    file.seek(SeekFrom::Start(0))?;
    let mut all = vec![0u8; len as usize];
    file.read_exact(&mut all)?;
    let mut records = Vec::new();
    let mut pos = 0usize;
    let mut safe_len = 0u64;
    while pos + REC_HEADER <= all.len() {
        let payload_len = u32::from_le_bytes(all[pos..pos + 4].try_into().unwrap()) as usize;
        if payload_len > MAX_RECORD || pos + REC_HEADER + payload_len > all.len() {
            break;
        }
        let stored_crc = u32::from_le_bytes(all[pos + 4..pos + 8].try_into().unwrap());
        let end = pos + REC_HEADER + payload_len;
        if crc32(&all[pos + 8..end]) != stored_crc {
            break;
        }
        let lsn = u64::from_le_bytes(all[pos + 8..pos + 16].try_into().unwrap());
        let cts = u64::from_le_bytes(all[pos + 16..pos + 24].try_into().unwrap());
        let typ = all[pos + 24];
        let payload = &all[pos + REC_HEADER..end];
        let record = match typ {
            REC_PAGE => {
                if payload.len() < PAGE_SIZE + 4 {
                    break;
                }
                let page_id = PageId(u32::from_le_bytes(payload[0..4].try_into().unwrap()));
                WalRecord::Page {
                    lsn,
                    cts,
                    page_id,
                    image: payload[4..].to_vec(),
                }
            }
            REC_COMMIT => WalRecord::Commit { lsn, cts },
            REC_CHECKPOINT => {
                if payload.len() < 20 {
                    break;
                }
                WalRecord::Checkpoint {
                    lsn,
                    cts,
                    durable_lsn: u64::from_le_bytes(payload[0..8].try_into().unwrap()),
                    page_count: u32::from_le_bytes(payload[16..20].try_into().unwrap()),
                }
            }
            _ => break,
        };
        let complete = matches!(
            record,
            WalRecord::Commit { .. } | WalRecord::Checkpoint { .. }
        );
        records.push(record);
        pos = end;
        if complete {
            safe_len = pos as u64;
        }
    }
    Ok((records, pos as u64, safe_len))
}
