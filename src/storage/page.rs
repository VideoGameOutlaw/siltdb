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
        let crc = page_crc(&self.data);
        self.data[CHECKSUM_OFF..CHECKSUM_OFF + 4].copy_from_slice(&crc.to_le_bytes());
    }

    pub fn verify(&self) -> bool {
        let stored = self.checksum();
        self.data[0..4] == PAGE_MAGIC && page_crc(&self.data) == stored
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

/// CRC-32 (IEEE, reflected) lookup tables for the slicing-by-8 method.
const CRC_TABLES: [[u32; 256]; 8] = crc_tables();

const fn crc_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            bit += 1;
        }
        t[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

/// Feed more bytes into a running (non-inverted) CRC state.
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        crc = t[7][(lo & 0xFF) as usize]
            ^ t[6][(lo >> 8 & 0xFF) as usize]
            ^ t[5][(lo >> 16 & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][c[4] as usize]
            ^ t[2][c[5] as usize]
            ^ t[1][c[6] as usize]
            ^ t[0][c[7] as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ b as u32) & 0xFF) as usize];
    }
    crc
}

pub fn crc32(data: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFF, data)
}

/// Page checksum: CRC-32 of the page with the checksum field read as zero.
fn page_crc(data: &[u8]) -> u32 {
    let mut crc = crc32_update(0xFFFF_FFFF, &data[..CHECKSUM_OFF]);
    crc = crc32_update(crc, &[0u8; 4]);
    !crc32_update(crc, &data[CHECKSUM_OFF + 4..])
}
