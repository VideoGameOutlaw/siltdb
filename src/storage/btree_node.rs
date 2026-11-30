use crate::error::{DbError, DbResult};
use crate::storage::btree::Key;
use crate::storage::page::{
    Page, PageId, HEADER_SIZE, PAGE_BTREE_INTERIOR, PAGE_BTREE_LEAF, PAGE_SIZE,
};
use crate::types::Value;

use std::cmp::Ordering;

pub(crate) const MIN_SIZE: usize = PAGE_SIZE / 6;
/// Largest encoded index key. At least four entries always fit in a node, so
/// every split produces two legal halves.
pub(crate) const MAX_KEY: usize = 990;
const N_FLAGS: usize = HEADER_SIZE;
const N_KEYS: usize = HEADER_SIZE + 2;
const N_NEXT: usize = HEADER_SIZE + 4;
const N_PREV: usize = HEADER_SIZE + 8;
const N_PARENT: usize = HEADER_SIZE + 12;
const N_BODY: usize = HEADER_SIZE + 16;
const FLAG_LEAF: u16 = 1;
pub(crate) enum Node {
    Leaf {
        keys: Vec<Key>,
        vals: Vec<Vec<u8>>,
        next: PageId,
        prev: PageId,
        parent: PageId,
    },
    Interior {
        keys: Vec<Key>,
        children: Vec<PageId>,
        parent: PageId,
    },
}

impl Node {
    pub(crate) fn parent(&self) -> PageId {
        match self {
            Node::Leaf { parent, .. } => *parent,
            Node::Interior { parent, .. } => *parent,
        }
    }

    pub(crate) fn set_parent(&mut self, pid: PageId) {
        match self {
            Node::Leaf { parent, .. } => *parent = pid,
            Node::Interior { parent, .. } => *parent = pid,
        }
    }

    pub(crate) fn nkeys(&self) -> usize {
        match self {
            Node::Leaf { keys, .. } => keys.len(),
            Node::Interior { keys, .. } => keys.len(),
        }
    }

    pub(crate) fn size(&self) -> usize {
        match self {
            Node::Leaf { keys, vals, .. } => {
                N_BODY
                    + keys
                        .iter()
                        .zip(vals)
                        .map(|(k, v)| 2 + 4 + key_len(k) + v.len())
                        .sum::<usize>()
            }
            Node::Interior { keys, children, .. } => {
                N_BODY + children.len() * 4 + keys.iter().map(|k| 2 + key_len(k)).sum::<usize>()
            }
        }
    }
}

pub(crate) fn key_len(key: &Key) -> usize {
    4 + key.iter().map(Value::encoded_len).sum::<usize>()
}

pub(crate) fn encode_key(key: &Key) -> Vec<u8> {
    let mut out = Vec::with_capacity(key_len(key));
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    for v in key {
        v.encode_into(&mut out);
    }
    out
}

pub(crate) fn decode_key(bytes: &[u8]) -> DbResult<Key> {
    if bytes.len() < 4 {
        return Err(DbError::Corrupted("short B-tree key".into()));
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    if count > 1024 {
        return Err(DbError::Corrupted("B-tree key has too many values".into()));
    }
    let mut pos = 4;
    let mut key = Vec::with_capacity(count);
    for _ in 0..count {
        key.push(Value::decode(bytes, &mut pos)?);
    }
    if pos != bytes.len() {
        return Err(DbError::Corrupted("trailing bytes in B-tree key".into()));
    }
    Ok(key)
}

/// Size of the node that merging two siblings would produce.
pub(crate) fn merged_size(child: &Node, sibling: &Node, parent: &Node, sep_idx: usize) -> usize {
    let sep = match (child, parent) {
        (Node::Interior { .. }, Node::Interior { keys, .. }) => {
            2 + keys.get(sep_idx).map_or(0, key_len)
        }
        _ => 0,
    };
    child.size() + sibling.size() + sep - N_BODY
}

pub(crate) fn underfull(node: &Node) -> bool {
    node.nkeys() == 0 || node.size() < MIN_SIZE
}

pub(crate) fn split_leaf(node: Node, page_id: PageId) -> DbResult<(Node, Node, Key)> {
    let Node::Leaf {
        keys,
        vals,
        next,
        parent,
        ..
    } = node
    else {
        return Err(DbError::Internal("split_leaf on interior".into()));
    };
    // The most even split whose halves both fit.
    let split = (1..keys.len())
        .filter(|&s| {
            serialized_leaf(&keys[..s], &vals[..s]) <= PAGE_SIZE
                && serialized_leaf(&keys[s..], &vals[s..]) <= PAGE_SIZE
        })
        .min_by_key(|&s| s.abs_diff(keys.len() / 2))
        .ok_or(DbError::Full)?;
    let right_keys = keys[split..].to_vec();
    let right_vals = vals[split..].to_vec();
    let promoted = right_keys[0].clone();
    let left = Node::Leaf {
        keys: keys[..split].to_vec(),
        vals: vals[..split].to_vec(),
        next: PageId::INVALID,
        prev: PageId::INVALID,
        parent,
    };
    let right = Node::Leaf {
        keys: right_keys,
        vals: right_vals,
        next,
        prev: PageId::INVALID,
        parent,
    };
    let _ = page_id;
    Ok((left, right, promoted))
}

pub(crate) fn serialized_leaf(keys: &[Key], vals: &[Vec<u8>]) -> usize {
    N_BODY
        + keys
            .iter()
            .zip(vals)
            .map(|(k, v)| 2 + 4 + key_len(k) + v.len())
            .sum::<usize>()
}

pub(crate) fn split_interior(node: Node, page_id: PageId) -> DbResult<(Node, Node, Key)> {
    let Node::Interior {
        mut keys,
        mut children,
        parent,
    } = node
    else {
        return Err(DbError::Internal("split_interior on leaf".into()));
    };
    // Split by bytes, not by count: keys differ in length.
    let total: usize = keys.iter().map(|k| 6 + key_len(k)).sum();
    let mut mid = 0;
    let mut before = 0;
    while mid + 2 < keys.len() && before + 6 + key_len(&keys[mid]) < total / 2 {
        before += 6 + key_len(&keys[mid]);
        mid += 1;
    }
    let mid = mid.max(1);
    let promoted = keys[mid].clone();
    let right_keys = keys.split_off(mid + 1);
    keys.pop();
    let right_children = children.split_off(mid + 1);
    let left = Node::Interior {
        keys,
        children,
        parent,
    };
    let right = Node::Interior {
        keys: right_keys,
        children: right_children,
        parent,
    };
    let _ = page_id;
    Ok((left, right, promoted))
}

pub(crate) fn read_node(page: &Page) -> DbResult<Node> {
    let kind = page.kind();
    let flags = page.read_u16(N_FLAGS);
    let nkeys = page.read_u16(N_KEYS) as usize;
    if nkeys > 2048 {
        return Err(DbError::Corrupted("B-tree node has too many keys".into()));
    }
    let next = PageId(page.read_u32(N_NEXT));
    let prev = PageId(page.read_u32(N_PREV));
    let parent = PageId(page.read_u32(N_PARENT));
    if kind == PAGE_BTREE_LEAF || flags & FLAG_LEAF != 0 {
        if kind != PAGE_BTREE_LEAF {
            return Err(DbError::Corrupted("leaf flag on non-leaf page".into()));
        }
        let mut keys = Vec::with_capacity(nkeys);
        let mut vals = Vec::with_capacity(nkeys);
        let mut pos = N_BODY;
        for _ in 0..nkeys {
            let klen = read_u16_at(page, pos)? as usize;
            let vlen = read_u32_at(page, pos + 2)? as usize;
            pos += 6;
            if pos + vlen + klen > PAGE_SIZE {
                return Err(DbError::Corrupted("leaf entry out of bounds".into()));
            }
            let val = page.data[pos..pos + vlen].to_vec();
            pos += vlen;
            let key = decode_key(&page.data[pos..pos + klen])?;
            pos += klen;
            keys.push(key);
            vals.push(val);
        }
        Ok(Node::Leaf {
            keys,
            vals,
            next,
            prev,
            parent,
        })
    } else {
        if kind != PAGE_BTREE_INTERIOR {
            return Err(DbError::Corrupted("unknown B-tree page kind".into()));
        }
        let need = N_BODY + (nkeys + 1) * 4;
        if need > PAGE_SIZE {
            return Err(DbError::Corrupted("interior node too large".into()));
        }
        let mut children = Vec::with_capacity(nkeys + 1);
        for i in 0..=nkeys {
            children.push(PageId(read_u32_at(page, N_BODY + i * 4)?));
        }
        let mut keys = Vec::with_capacity(nkeys);
        let mut pos = need;
        for _ in 0..nkeys {
            let klen = read_u16_at(page, pos)? as usize;
            pos += 2;
            if pos + klen > PAGE_SIZE {
                return Err(DbError::Corrupted("interior key out of bounds".into()));
            }
            keys.push(decode_key(&page.data[pos..pos + klen])?);
            pos += klen;
        }
        Ok(Node::Interior {
            keys,
            children,
            parent,
        })
    }
}

pub(crate) fn write_node(page: &mut Page, node: &Node) -> DbResult<()> {
    page.data.fill(0);
    match node {
        Node::Leaf {
            keys,
            vals,
            next,
            prev,
            parent,
        } => {
            page.set_kind(PAGE_BTREE_LEAF);
            page.write_u16(N_FLAGS, FLAG_LEAF);
            page.write_u16(N_KEYS, keys.len() as u16);
            page.write_u32(N_NEXT, next.0);
            page.write_u32(N_PREV, prev.0);
            page.write_u32(N_PARENT, parent.0);
            let mut pos = N_BODY;
            for (k, v) in keys.iter().zip(vals) {
                let kb = encode_key(k);
                if pos + 6 + v.len() + kb.len() > PAGE_SIZE {
                    return Err(DbError::Full);
                }
                page.write_u16(pos, kb.len() as u16);
                page.write_u32(pos + 2, v.len() as u32);
                pos += 6;
                page.data[pos..pos + v.len()].copy_from_slice(v);
                pos += v.len();
                page.data[pos..pos + kb.len()].copy_from_slice(&kb);
                pos += kb.len();
            }
        }
        Node::Interior {
            keys,
            children,
            parent,
        } => {
            page.set_kind(PAGE_BTREE_INTERIOR);
            page.write_u16(N_FLAGS, 0);
            page.write_u16(N_KEYS, keys.len() as u16);
            page.write_u32(N_PARENT, parent.0);
            let mut pos = N_BODY + children.len() * 4;
            if pos > PAGE_SIZE {
                return Err(DbError::Full);
            }
            for (i, c) in children.iter().enumerate() {
                page.write_u32(N_BODY + i * 4, c.0);
            }
            for k in keys {
                let kb = encode_key(k);
                if pos + 2 + kb.len() > PAGE_SIZE {
                    return Err(DbError::Full);
                }
                page.write_u16(pos, kb.len() as u16);
                pos += 2;
                page.data[pos..pos + kb.len()].copy_from_slice(&kb);
                pos += kb.len();
            }
        }
    }
    Ok(())
}

pub(crate) fn read_u16_at(page: &Page, off: usize) -> DbResult<u16> {
    let b = page
        .data
        .get(off..off + 2)
        .ok_or_else(|| DbError::Corrupted("truncated node".into()))?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

pub(crate) fn read_u32_at(page: &Page, off: usize) -> DbResult<u32> {
    let b = page
        .data
        .get(off..off + 4)
        .ok_or_else(|| DbError::Corrupted("truncated node".into()))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Compare the first `want.len()` values of an encoded key with `want`,
/// decoding nothing that does not have to be.
pub(crate) fn key_order(encoded: &[u8], want: &[Value]) -> DbResult<Ordering> {
    let mut pos = 4;
    for w in want {
        if pos >= encoded.len() {
            return Ok(Ordering::Less);
        }
        match Value::compare_encoded(encoded, &mut pos, w)? {
            Ordering::Equal => {}
            other => return Ok(other),
        }
    }
    Ok(Ordering::Equal)
}

/// Order of a whole encoded key against `want`, a shorter key sorting first.
fn full_order(encoded: &[u8], want: &[Value]) -> DbResult<Ordering> {
    Ok(match key_order(encoded, want)? {
        Ordering::Equal => {
            let count = u32::from_le_bytes(
                encoded
                    .get(0..4)
                    .ok_or_else(|| DbError::Corrupted("short B-tree key".into()))?
                    .try_into()
                    .unwrap(),
            ) as usize;
            count.cmp(&want.len())
        }
        other => other,
    })
}

/// Child to descend into for `key`, or `None` if this page is a leaf.
pub(crate) fn child_for(page: &Page, key: &[Value]) -> DbResult<Option<PageId>> {
    match page.kind() {
        PAGE_BTREE_LEAF => return Ok(None),
        PAGE_BTREE_INTERIOR => {}
        _ => return Err(DbError::Corrupted("unknown B-tree page kind".into())),
    }
    let nkeys = page.read_u16(N_KEYS) as usize;
    let mut pos = N_BODY + (nkeys + 1) * 4;
    let mut idx = 0;
    while idx < nkeys {
        let klen = read_u16_at(page, pos)? as usize;
        pos += 2;
        let encoded = page
            .data
            .get(pos..pos + klen)
            .ok_or_else(|| DbError::Corrupted("interior key out of bounds".into()))?;
        pos += klen;
        if full_order(encoded, key)? == Ordering::Greater {
            break;
        }
        idx += 1;
    }
    Ok(Some(PageId(read_u32_at(page, N_BODY + idx * 4)?)))
}

/// Iterates over the raw entries of a leaf page.
pub(crate) struct LeafReader<'a> {
    page: &'a Page,
    left: usize,
    pos: usize,
}

impl<'a> LeafReader<'a> {
    pub(crate) fn new(page: &'a Page) -> DbResult<Self> {
        if page.kind() != PAGE_BTREE_LEAF {
            return Err(DbError::Corrupted("expected a B-tree leaf".into()));
        }
        Ok(LeafReader {
            page,
            left: page.read_u16(N_KEYS) as usize,
            pos: N_BODY,
        })
    }

    /// Next `(encoded key, payload)`.
    pub(crate) fn next(&mut self) -> DbResult<Option<(&'a [u8], &'a [u8])>> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        let klen = read_u16_at(self.page, self.pos)? as usize;
        let vlen = read_u32_at(self.page, self.pos + 2)? as usize;
        let start = self.pos + 6;
        let entry = self
            .page
            .data
            .get(start..start + vlen + klen)
            .ok_or_else(|| DbError::Corrupted("leaf entry out of bounds".into()))?;
        self.pos = start + vlen + klen;
        let (payload, key) = entry.split_at(vlen);
        Ok(Some((key, payload)))
    }

    pub(crate) fn next_leaf(&self) -> PageId {
        PageId(self.page.read_u32(N_NEXT))
    }
}

/// Where `key` is or belongs in a leaf, without decoding the entries.
pub(crate) struct LeafSlot {
    /// Byte range of the entry if the key is present, else an empty range at
    /// its insertion point.
    pub start: usize,
    pub end: usize,
    /// End of the last entry.
    pub used: usize,
    pub found: bool,
}

pub(crate) fn locate(page: &Page, key: &[Value]) -> DbResult<LeafSlot> {
    let mut leaf = LeafReader::new(page)?;
    let mut slot: Option<(usize, usize, bool)> = None;
    loop {
        let start = leaf.pos;
        let Some((encoded, _)) = leaf.next()? else {
            break;
        };
        if slot.is_none() {
            match full_order(encoded, key)? {
                Ordering::Less => {}
                Ordering::Equal => slot = Some((start, leaf.pos, true)),
                Ordering::Greater => slot = Some((start, start, false)),
            }
        }
    }
    let used = leaf.pos;
    let (start, end, found) = slot.unwrap_or((used, used, false));
    Ok(LeafSlot {
        start,
        end,
        used,
        found,
    })
}

/// Insert into a leaf in place. `false` if the key exists or does not fit.
pub(crate) fn insert_in_place(page: &mut Page, slot: &LeafSlot, key: &Key, payload: &[u8]) -> bool {
    let encoded = encode_key(key);
    let size = 6 + payload.len() + encoded.len();
    if slot.found || slot.used + size > PAGE_SIZE {
        return false;
    }
    page.data
        .copy_within(slot.start..slot.used, slot.start + size);
    page.write_u16(slot.start, encoded.len() as u16);
    page.write_u32(slot.start + 2, payload.len() as u32);
    let at = slot.start + 6;
    page.data[at..at + payload.len()].copy_from_slice(payload);
    page.data[at + payload.len()..slot.start + size].copy_from_slice(&encoded);
    let count = page.read_u16(N_KEYS);
    page.write_u16(N_KEYS, count + 1);
    true
}

/// Remove an entry in place. `false` if that would leave the leaf underfull.
pub(crate) fn remove_in_place(page: &mut Page, slot: &LeafSlot) -> bool {
    let left = slot.used - (slot.end - slot.start);
    let count = page.read_u16(N_KEYS);
    if !slot.found || count <= 1 || left < MIN_SIZE {
        return false;
    }
    page.data.copy_within(slot.end..slot.used, slot.start);
    page.data[left..slot.used].fill(0);
    page.write_u16(N_KEYS, count - 1);
    true
}
