use crate::error::{DbError, DbResult};

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_MAGIC: [u8; 4] = *b"SLT1";
pub const HEADER_SIZE: usize = 24;
pub const CHECKSUM_OFF: usize = 4;
pub const LSN_OFF: usize = 8;
pub const KIND_OFF: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(pub u32);

impl PageId {
    pub const INVALID: PageId = PageId(u32::MAX);

    pub fn is_valid(self) -> bool {
        self.0 != u32::MAX
    }
}

pub const PAGE_META: u16 = 1;
pub const PAGE_HEAP: u16 = 2;
pub const PAGE_BTREE_LEAF: u16 = 3;
pub const PAGE_BTREE_INTERIOR: u16 = 4;
pub const PAGE_OVERFLOW: u16 = 5;
pub const PAGE_HEAP_META: u16 = 6;
pub const PAGE_BTREE_META: u16 = 7;

#[derive(Clone)]
pub struct Page {
    pub data: Vec<u8>,
}

impl Default for Page {
    fn default() -> Self {
        Page::zeroed()
    }
}

impl Page {
    pub fn zeroed() -> Self {
        Page {
            data: vec![0u8; PAGE_SIZE],
        }
    }

    pub fn new(kind: u16) -> Self {
        let mut page = Page::zeroed();
        page.data[0..4].copy_from_slice(&PAGE_MAGIC);
        page.set_kind(kind);
        page.set_lsn(0);
        page.seal();
        page
    }

    pub fn from_bytes(bytes: &[u8]) -> DbResult<Self> {
        if bytes.len() != PAGE_SIZE {
            return Err(DbError::Corrupted(format!(
                "page has {} bytes, expected {PAGE_SIZE}",
                bytes.len()
            )));
        }
        Ok(Page {
            data: bytes.to_vec(),
        })
    }

    pub fn kind(&self) -> u16 {
        u16::from_le_bytes([self.data[KIND_OFF], self.data[KIND_OFF + 1]])
    }

    pub fn set_kind(&mut self, kind: u16) {
        self.data[KIND_OFF..KIND_OFF + 2].copy_from_slice(&kind.to_le_bytes());
    }

    pub fn lsn(&self) -> u64 {
        u64::from_le_bytes(self.data[LSN_OFF..LSN_OFF + 8].try_into().unwrap())
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        self.data[LSN_OFF..LSN_OFF + 8].copy_from_slice(&lsn.to_le_bytes());
    }

    pub fn checksum(&self) -> u32 {
        u32::from_le_bytes(
            self.data[CHECKSUM_OFF..CHECKSUM_OFF + 4]
                .try_into()
                .unwrap(),
        )
    }

    pub fn seal(&mut self) {
        self.data[0..4].copy_from_slice(&PAGE_MAGIC);
        self.data[CHECKSUM_OFF..CHECKSUM_OFF + 4].copy_from_slice(&0u32.to_le_bytes());
        let crc = crc32(&self.data);
        self.data[CHECKSUM_OFF..CHECKSUM_OFF + 4].copy_from_slice(&crc.to_le_bytes());
    }

    pub fn verify(&self) -> bool {
        let stored = self.checksum();
        let mut copy = self.data.clone();
        copy[CHECKSUM_OFF..CHECKSUM_OFF + 4].copy_from_slice(&0u32.to_le_bytes());
        stored != 0 && crc32(&copy) == stored && self.data[0..4] == PAGE_MAGIC
    }

    pub fn read_u16(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.data[off], self.data[off + 1]])
    }

    pub fn read_u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.data[off..off + 4].try_into().unwrap())
    }

    pub fn read_u64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.data[off..off + 8].try_into().unwrap())
    }

    pub fn write_u16(&mut self, off: usize, value: u16) {
        self.data[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    pub fn write_u32(&mut self, off: usize, value: u32) {
        self.data[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    pub fn write_u64(&mut self, off: usize, value: u64) {
        self.data[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    pub fn body(&self) -> &[u8] {
        &self.data[HEADER_SIZE..]
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}
