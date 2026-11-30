use crate::error::DbResult;
use crate::storage::vfs::{OpenFlags, Vfs, VfsFile};
use crate::types::{decode_row, encode_row, Value};

use std::cmp::Ordering;
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

const IN_MEMORY_RUN: usize = 4096;
static SORT_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug)]
pub struct SortEntry {
    pub keys: Vec<Value>,
    pub row: Vec<Value>,
}

pub fn sort_rows<V: Vfs>(
    vfs: &V,
    base: &str,
    entries: Vec<SortEntry>,
    ascending: &[bool],
) -> DbResult<Vec<SortEntry>> {
    if entries.len() <= IN_MEMORY_RUN {
        let mut entries = entries;
        entries.sort_by(|a, b| cmp_entries(a, b, ascending));
        return Ok(entries);
    }
    let id = SORT_ID.fetch_add(1, AtomicOrdering::Relaxed);
    let prefix = format!("{base}.sort.{}.{}", std::process::id(), id);
    let mut runs = Vec::new();
    let out = spill_and_merge(vfs, &prefix, entries, ascending, &mut runs);
    for run in &runs {
        let _ = vfs.remove(run);
    }
    out
}

fn spill_and_merge<V: Vfs>(
    vfs: &V,
    prefix: &str,
    entries: Vec<SortEntry>,
    ascending: &[bool],
    runs: &mut Vec<String>,
) -> DbResult<Vec<SortEntry>> {
    let mut chunk = entries;
    let mut index = 0usize;
    while chunk.len() > IN_MEMORY_RUN {
        let rest = chunk.split_off(IN_MEMORY_RUN);
        chunk.sort_by(|a, b| cmp_entries(a, b, ascending));
        let path = format!("{prefix}.{index}");
        runs.push(path.clone());
        write_run(vfs, &path, &chunk)?;
        chunk = rest;
        index += 1;
    }
    chunk.sort_by(|a, b| cmp_entries(a, b, ascending));
    let path = format!("{prefix}.{index}");
    runs.push(path.clone());
    write_run(vfs, &path, &chunk)?;

    let mut readers: Vec<Option<RunReader<V::File>>> = Vec::new();
    for path in runs.iter() {
        let text = path.clone();
        let handle = vfs.open(&text, OpenFlags::read_write_create())?;
        readers.push(Some(RunReader::new(handle)));
    }
    let mut heads: Vec<Option<SortEntry>> = Vec::new();
    for r in readers.iter_mut() {
        heads.push(match r {
            Some(rd) => rd.next()?,
            None => None,
        });
    }
    let mut out = Vec::new();
    loop {
        let mut best: Option<usize> = None;
        for (i, head) in heads.iter().enumerate() {
            if let Some(h) = head {
                match best {
                    None => best = Some(i),
                    Some(b) => {
                        let hb = heads[b].as_ref().unwrap();
                        let ord = cmp_entries(h, hb, ascending);
                        if ord == Ordering::Less {
                            best = Some(i);
                        }
                    }
                }
            }
        }
        let Some(i) = best else { break };
        out.push(heads[i].take().unwrap());
        heads[i] = match readers[i].as_mut() {
            Some(rd) => rd.next()?,
            None => None,
        };
    }
    Ok(out)
}

fn cmp_entries(a: &SortEntry, b: &SortEntry, ascending: &[bool]) -> Ordering {
    for (i, asc) in ascending.iter().enumerate() {
        let av = a.keys.get(i).unwrap_or(&Value::Null);
        let bv = b.keys.get(i).unwrap_or(&Value::Null);
        let mut ord = av.cmp(bv);
        if !*asc {
            ord = ord.reverse();
        }
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn write_run<V: Vfs>(vfs: &V, path: &str, entries: &[SortEntry]) -> DbResult<()> {
    // A run is scratch: it is never synced, and a leftover from a dead process
    // with the same id must not add rows to this one.
    let _ = vfs.remove(path);
    let mut file =
        BufWriter::with_capacity(1 << 16, vfs.open(path, OpenFlags::read_write_create())?);
    for e in entries {
        let keys = encode_row(&e.keys);
        let row = encode_row(&e.row);
        file.write_all(&(keys.len() as u32).to_le_bytes())?;
        file.write_all(&keys)?;
        file.write_all(&(row.len() as u32).to_le_bytes())?;
        file.write_all(&row)?;
    }
    file.flush()?;
    Ok(())
}

struct RunReader<F: VfsFile> {
    file: BufReader<F>,
}

impl<F: VfsFile> RunReader<F> {
    fn new(file: F) -> Self {
        RunReader {
            file: BufReader::with_capacity(1 << 16, file),
        }
    }

    fn next(&mut self) -> DbResult<Option<SortEntry>> {
        let mut first = [0u8; 4];
        match self.file.read(&mut first)? {
            0 => return Ok(None),
            n => self.file.read_exact(&mut first[n..])?,
        }
        let keys = self.block(u32::from_le_bytes(first) as usize)?;
        let mut len = [0u8; 4];
        self.file.read_exact(&mut len)?;
        let row = self.block(u32::from_le_bytes(len) as usize)?;
        Ok(Some(SortEntry {
            keys: decode_row(&keys)?,
            row: decode_row(&row)?,
        }))
    }

    fn block(&mut self, len: usize) -> DbResult<Vec<u8>> {
        let mut out = vec![0u8; len];
        self.file.read_exact(&mut out)?;
        Ok(out)
    }
}
