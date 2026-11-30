use crate::error::{DbError, DbResult};
use crate::storage::btree::Key;
use crate::storage::page::{
    Page, PageId, HEADER_SIZE, PAGE_BTREE_INTERIOR, PAGE_BTREE_LEAF, PAGE_SIZE,
};
use crate::types::Value;

pub(crate) const MIN_SIZE: usize = PAGE_SIZE / 6;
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
    4 + key
        .iter()
        .map(|v| {
            let mut tmp = Vec::new();
            v.encode_into(&mut tmp);
            tmp.len()
        })
        .sum::<usize>()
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
    let mut split = keys.len() / 2;
    // Make sure the promoted key is not enormous and the two halves fit.
    while split > 1 && serialized_leaf(&keys[split..], &vals[split..]) > PAGE_SIZE - N_BODY {
        split -= 1;
    }
    while split < keys.len() - 1
        && serialized_leaf(&keys[..split], &vals[..split]) > PAGE_SIZE - N_BODY
    {
        split += 1;
    }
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
    let mid = keys.len() / 2;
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
    page.seal();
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

pub(crate) fn key_starts_with(key: &[Value], prefix: &[Value]) -> bool {
    key.len() >= prefix.len() && key[..prefix.len()] == *prefix
}
