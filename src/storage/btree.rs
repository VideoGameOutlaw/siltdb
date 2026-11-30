use crate::error::{DbError, DbResult};
use crate::storage::btree_node::*;
use crate::storage::page::{PageId, HEADER_SIZE, PAGE_BTREE_META, PAGE_SIZE};
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::Value;

use std::cmp::Ordering;

pub type Key = Vec<Value>;

/// No valid tree over 32-bit page ids is this tall; a deeper path is a cycle.
const MAX_DEPTH: usize = 64;

fn too_deep() -> DbError {
    DbError::Corrupted("B-tree is too deep or has a cycle".into())
}

fn check_depth(depth: usize) -> DbResult<()> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    Ok(())
}

#[derive(Clone)]
pub struct BTree {
    pub meta_page: PageId,
}

impl BTree {
    pub fn create<V: Vfs>(storage: &Storage<V>) -> DbResult<BTree> {
        let meta = storage.alloc_page()?;
        {
            let guard = storage.fetch(meta)?;
            let mut page = guard.write();
            page.data.fill(0);
            page.set_kind(PAGE_BTREE_META);
        }
        let root = storage.alloc_page()?;
        {
            let guard = storage.fetch(root)?;
            let mut page = guard.write();
            write_node(
                &mut page,
                &Node::Leaf {
                    keys: Vec::new(),
                    vals: Vec::new(),
                    next: PageId::INVALID,
                    prev: PageId::INVALID,
                    parent: PageId::INVALID,
                },
            )?;
        }
        let tree = BTree { meta_page: meta };
        tree.set_root(storage, root)?;
        Ok(tree)
    }

    pub fn from_meta(meta_page: PageId) -> BTree {
        BTree { meta_page }
    }

    pub fn root<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<PageId> {
        let guard = storage.fetch(self.meta_page)?;
        let page = guard.read();
        if page.kind() != PAGE_BTREE_META {
            return Err(DbError::Corrupted("B-tree meta page has wrong kind".into()));
        }
        let root = PageId(page.read_u32(HEADER_SIZE));
        if root.is_valid() {
            Ok(root)
        } else {
            Err(DbError::Corrupted("B-tree has no root".into()))
        }
    }

    fn set_root<V: Vfs>(&self, storage: &Storage<V>, root: PageId) -> DbResult<()> {
        let guard = storage.fetch(self.meta_page)?;
        let mut page = guard.write();
        page.write_u32(HEADER_SIZE, root.0);
        Ok(())
    }

    pub fn insert<V: Vfs>(&self, storage: &Storage<V>, key: Key, payload: &[u8]) -> DbResult<()> {
        let size = key_len(&key);
        if size > MAX_KEY {
            return Err(DbError::Runtime(format!(
                "index key is {size} bytes, the limit is {MAX_KEY}"
            )));
        }
        // Most inserts fit in their leaf and need neither decoding nor changes
        // to any other page.
        let leaf = self.find_leaf(storage, &key)?;
        {
            let guard = storage.fetch(leaf)?;
            let slot = locate(&guard.read(), &key)?;
            let fits = !slot.found && slot.used + 6 + payload.len() + size <= PAGE_SIZE;
            if fits && insert_in_place(&mut guard.write(), &slot, &key, payload) {
                return Ok(());
            }
        }
        let root = self.root(storage)?;
        let split = self.insert_rec(storage, root, key, payload, 0)?;
        if let Some((sep, right)) = split {
            let new_root = storage.alloc_page()?;
            {
                let guard = storage.fetch(new_root)?;
                let mut page = guard.write();
                write_node(
                    &mut page,
                    &Node::Interior {
                        keys: vec![sep],
                        children: vec![root, right],
                        parent: PageId::INVALID,
                    },
                )?;
            }
            for child in [root, right] {
                let guard = storage.fetch(child)?;
                let mut page = guard.write();
                let mut node = read_node(&page)?;
                node.set_parent(new_root);
                write_node(&mut page, &node)?;
            }
            self.set_root(storage, new_root)?;
        }
        Ok(())
    }

    fn insert_rec<V: Vfs>(
        &self,
        storage: &Storage<V>,
        page_id: PageId,
        key: Key,
        payload: &[u8],
        depth: usize,
    ) -> DbResult<Option<(Key, PageId)>> {
        check_depth(depth)?;
        let guard = storage.fetch(page_id)?;
        let mut page = guard.write();
        let mut node = read_node(&page)?;
        match &mut node {
            Node::Leaf { keys, vals, .. } => {
                let pos = keys.partition_point(|k| *k < key);
                if pos < keys.len() && keys[pos] == key {
                    vals[pos] = payload.to_vec();
                    write_node(&mut page, &node)?;
                    return Ok(None);
                }
                keys.insert(pos, key);
                vals.insert(pos, payload.to_vec());
                if node.size() <= PAGE_SIZE {
                    write_node(&mut page, &node)?;
                    return Ok(None);
                }
                let (mut left, mut right, sep) = split_leaf(node, page_id)?;
                let right_id = storage.alloc_page()?;
                if let Node::Leaf { next: lnext, .. } = &mut left {
                    *lnext = right_id;
                }
                let old_next = if let Node::Leaf {
                    next, prev, parent, ..
                } = &mut right
                {
                    *prev = page_id;
                    *parent = page_id;
                    *next
                } else {
                    PageId::INVALID
                };
                write_node(&mut page, &left)?;
                {
                    let rguard = storage.fetch(right_id)?;
                    let mut rpage = rguard.write();
                    write_node(&mut rpage, &right)?;
                }
                if old_next.is_valid() {
                    let g = storage.fetch(old_next)?;
                    let mut p = g.write();
                    let mut n = read_node(&p)?;
                    if let Node::Leaf { prev, .. } = &mut n {
                        *prev = right_id;
                    }
                    write_node(&mut p, &n)?;
                }
                Ok(Some((sep, right_id)))
            }
            Node::Interior { keys, children, .. } => {
                let idx = keys.partition_point(|k| *k <= key);
                let child = children[idx];
                drop(page);
                drop(guard);
                let split = self.insert_rec(storage, child, key, payload, depth + 1)?;
                if let Some((sep, right)) = split {
                    let guard = storage.fetch(page_id)?;
                    let mut page = guard.write();
                    let mut node = read_node(&page)?;
                    if let Node::Interior { keys, children, .. } = &mut node {
                        let idx = keys.partition_point(|k| *k <= sep);
                        keys.insert(idx, sep);
                        children.insert(idx + 1, right);
                    }
                    if node.size() <= PAGE_SIZE {
                        write_node(&mut page, &node)?;
                        let rguard = storage.fetch(right)?;
                        let mut rpage = rguard.write();
                        let mut rnode = read_node(&rpage)?;
                        rnode.set_parent(page_id);
                        write_node(&mut rpage, &rnode)?;
                        return Ok(None);
                    }
                    let (left, mut new_right, promoted) = split_interior(node, page_id)?;
                    let right_id = storage.alloc_page()?;
                    if let Node::Interior { children, .. } = &left {
                        if children.contains(&right) {
                            let g = storage.fetch(right)?;
                            let mut p = g.write();
                            let mut n = read_node(&p)?;
                            n.set_parent(page_id);
                            write_node(&mut p, &n)?;
                        }
                    }
                    new_right.set_parent(left.parent());
                    let right_children = match &new_right {
                        Node::Interior { children, .. } => children.clone(),
                        _ => unreachable!(),
                    };
                    for child in right_children {
                        let g = storage.fetch(child)?;
                        let mut p = g.write();
                        let mut n = read_node(&p)?;
                        n.set_parent(right_id);
                        write_node(&mut p, &n)?;
                    }
                    write_node(&mut page, &left)?;
                    {
                        let rguard = storage.fetch(right_id)?;
                        let mut rpage = rguard.write();
                        write_node(&mut rpage, &new_right)?;
                    }
                    return Ok(Some((promoted, right_id)));
                }
                Ok(None)
            }
        }
    }

    pub fn get<V: Vfs>(&self, storage: &Storage<V>, key: &Key) -> DbResult<Option<Vec<u8>>> {
        let mut current = self.root(storage)?;
        for depth in 0.. {
            check_depth(depth)?;
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match read_node(&page)? {
                Node::Leaf { keys, vals, .. } => {
                    let pos = keys.partition_point(|k| k < key);
                    if pos < keys.len() && keys[pos] == *key {
                        return Ok(Some(vals[pos].clone()));
                    }
                    return Ok(None);
                }
                Node::Interior { keys, children, .. } => {
                    let idx = keys.partition_point(|k| k <= key);
                    current = children[idx];
                }
            }
        }
        Err(too_deep())
    }

    pub fn delete<V: Vfs>(&self, storage: &Storage<V>, key: &Key) -> DbResult<bool> {
        let (path, leaf_id) = self.find_path(storage, key)?;
        {
            let guard = storage.fetch(leaf_id)?;
            let slot = locate(&guard.read(), key)?;
            if !slot.found {
                return Ok(false);
            }
            if remove_in_place(&mut guard.write(), &slot) {
                return Ok(true);
            }
        }
        let removed = {
            let guard = storage.fetch(leaf_id)?;
            let mut page = guard.write();
            let mut node = read_node(&page)?;
            let mut removed = false;
            match &mut node {
                Node::Leaf { keys, vals, .. } => {
                    let pos = keys.partition_point(|k| k < key);
                    if pos < keys.len() && keys[pos] == *key {
                        keys.remove(pos);
                        vals.remove(pos);
                        removed = true;
                    }
                }
                _ => return Err(DbError::Corrupted("delete found an interior leaf".into())),
            }
            if removed {
                write_node(&mut page, &node)?;
            }
            removed
        };
        if !removed {
            return Ok(false);
        }
        self.rebalance(storage, path, leaf_id)?;
        Ok(true)
    }

    fn find_path<V: Vfs>(
        &self,
        storage: &Storage<V>,
        key: &Key,
    ) -> DbResult<(Vec<PageId>, PageId)> {
        let mut path = Vec::new();
        let mut current = self.root(storage)?;
        for depth in 0.. {
            check_depth(depth)?;
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match child_for(&page, key)? {
                Some(child) => {
                    path.push(current);
                    current = child;
                }
                None => return Ok((path, current)),
            }
        }
        Err(too_deep())
    }

    fn rebalance<V: Vfs>(
        &self,
        storage: &Storage<V>,
        mut path: Vec<PageId>,
        mut child_id: PageId,
    ) -> DbResult<()> {
        let root = self.root(storage)?;
        while let Some(parent_id) = path.pop() {
            if child_id == root {
                break;
            }
            let child = {
                let guard = storage.fetch(child_id)?;
                let page = guard.read();
                read_node(&page)?
            };
            if !underfull(&child) {
                break;
            }
            let mut parent = {
                let guard = storage.fetch(parent_id)?;
                let page = guard.read();
                read_node(&page)?
            };
            let Node::Interior {
                keys: _,
                children: pchildren,
                ..
            } = &mut parent
            else {
                return Err(DbError::Corrupted("parent is a leaf".into()));
            };
            let idx = pchildren
                .iter()
                .position(|&c| c == child_id)
                .ok_or_else(|| DbError::Corrupted("child missing from parent".into()))?;

            let (sib_idx, is_right) = if idx + 1 < pchildren.len() {
                (idx + 1, true)
            } else if idx > 0 {
                (idx - 1, false)
            } else {
                break;
            };
            let sib_id = pchildren[sib_idx];
            let sibling = {
                let guard = storage.fetch(sib_id)?;
                let page = guard.read();
                read_node(&page)?
            };
            if merged_size(&child, &sibling, &parent, idx.min(sib_idx)) > PAGE_SIZE {
                if sibling.nkeys() >= 2
                    && self.redistribute_one(storage, &mut parent, idx, is_right)?
                {
                    let guard = storage.fetch(parent_id)?;
                    let mut page = guard.write();
                    write_node(&mut page, &parent)?;
                }
                // Otherwise variable-length keys leave no legal move. A thin
                // node is still a correct node.
                break;
            }
            if is_right {
                self.merge_nodes(storage, &mut parent, idx, child, sibling, child_id, sib_id)?;
            } else {
                self.merge_nodes(
                    storage,
                    &mut parent,
                    idx - 1,
                    sibling,
                    child,
                    sib_id,
                    child_id,
                )?;
            }
            let guard = storage.fetch(parent_id)?;
            let mut page = guard.write();
            write_node(&mut page, &parent)?;
            child_id = parent_id;
            if parent_id == root {
                if let Node::Interior { keys, children, .. } = &parent {
                    if keys.is_empty() {
                        if let Some(&only) = children.first() {
                            drop(page);
                            drop(guard);
                            let cguard = storage.fetch(only)?;
                            let mut cpage = cguard.write();
                            let mut cnode = read_node(&cpage)?;
                            cnode.set_parent(PageId::INVALID);
                            write_node(&mut cpage, &cnode)?;
                            self.set_root(storage, only)?;
                            storage.free_page(root);
                        }
                    }
                }
                break;
            }
        }
        Ok(())
    }

    fn redistribute_one<V: Vfs>(
        &self,
        storage: &Storage<V>,
        parent: &mut Node,
        idx: usize,
        is_right: bool,
    ) -> DbResult<bool> {
        let Node::Interior {
            keys: pkeys,
            children: pchildren,
            ..
        } = parent
        else {
            return Err(DbError::Internal("redistribute parent is a leaf".into()));
        };
        let child_id = pchildren[idx];
        let sib_id = if is_right {
            pchildren[idx + 1]
        } else {
            pchildren[idx - 1]
        };
        let mut child = {
            let g = storage.fetch(child_id)?;
            let p = g.read();
            read_node(&p)?
        };
        let mut sibling = {
            let g = storage.fetch(sib_id)?;
            let p = g.read();
            read_node(&p)?
        };
        let sep_idx = if is_right { idx } else { idx - 1 };
        let old_sep = pkeys[sep_idx].clone();
        let mut moved_child = None;
        match (&mut child, &mut sibling, is_right) {
            (
                Node::Leaf {
                    keys: ck,
                    vals: cv,
                    next,
                    ..
                },
                Node::Leaf {
                    keys: sk,
                    vals: sv,
                    next: snext,
                    prev,
                    ..
                },
                true,
            ) => {
                *prev = child_id;
                ck.push(sk.remove(0));
                cv.push(sv.remove(0));
                pkeys[idx] = sk[0].clone();
                let old_next = *snext;
                *next = if sk.is_empty() { old_next } else { sib_id };
                let _ = old_next;
            }
            (
                Node::Leaf {
                    keys: ck,
                    vals: cv,
                    prev,
                    ..
                },
                Node::Leaf {
                    keys: sk,
                    vals: sv,
                    next: snext,
                    ..
                },
                false,
            ) => {
                ck.insert(0, sk.pop().unwrap());
                cv.insert(0, sv.pop().unwrap());
                pkeys[idx - 1] = ck[0].clone();
                *prev = sib_id;
                *snext = child_id;
            }
            (
                Node::Interior {
                    keys: ck,
                    children: cc,
                    ..
                },
                Node::Interior {
                    keys: sk,
                    children: sc,
                    ..
                },
                true,
            ) => {
                let sep = pkeys[idx].clone();
                ck.push(sep);
                cc.push(sc.remove(0));
                pkeys[idx] = sk.remove(0);
                moved_child = cc.last().copied();
            }
            (
                Node::Interior {
                    keys: ck,
                    children: cc,
                    ..
                },
                Node::Interior {
                    keys: sk,
                    children: sc,
                    ..
                },
                false,
            ) => {
                let sep = pkeys[idx - 1].clone();
                ck.insert(0, sep);
                let moved = sc.pop().unwrap();
                cc.insert(0, moved);
                pkeys[idx - 1] = sk.pop().unwrap();
                moved_child = Some(moved);
            }
            _ => return Err(DbError::Corrupted("sibling type mismatch".into())),
        }
        if child.size() > PAGE_SIZE || sibling.size() > PAGE_SIZE || parent.size() > PAGE_SIZE {
            if let Node::Interior { keys, .. } = parent {
                keys[sep_idx] = old_sep;
            }
            return Ok(false);
        }
        if let Some(moved) = moved_child {
            let g = storage.fetch(moved)?;
            let mut p = g.write();
            let mut n = read_node(&p)?;
            n.set_parent(child_id);
            write_node(&mut p, &n)?;
        }
        {
            let g = storage.fetch(child_id)?;
            let mut p = g.write();
            write_node(&mut p, &child)?;
        }
        {
            let g = storage.fetch(sib_id)?;
            let mut p = g.write();
            write_node(&mut p, &sibling)?;
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_nodes<V: Vfs>(
        &self,
        storage: &Storage<V>,
        parent: &mut Node,
        sep_idx: usize,
        mut left: Node,
        right: Node,
        left_id: PageId,
        right_id: PageId,
    ) -> DbResult<()> {
        let sep = match parent {
            Node::Interior { keys, children, .. }
                if sep_idx < keys.len() && sep_idx + 1 < children.len() =>
            {
                children.remove(sep_idx + 1);
                keys.remove(sep_idx)
            }
            _ => return Err(DbError::Corrupted("merge without a separator".into())),
        };
        match (&mut left, right) {
            (
                Node::Leaf {
                    keys, vals, next, ..
                },
                Node::Leaf {
                    keys: rk,
                    vals: rv,
                    next: rnext,
                    ..
                },
            ) => {
                keys.extend(rk);
                vals.extend(rv);
                *next = rnext;
                if rnext.is_valid() {
                    let g = storage.fetch(rnext)?;
                    let mut p = g.write();
                    let mut n = read_node(&p)?;
                    if let Node::Leaf { prev, .. } = &mut n {
                        *prev = left_id;
                    }
                    write_node(&mut p, &n)?;
                }
            }
            (
                Node::Interior { keys, children, .. },
                Node::Interior {
                    keys: rk,
                    children: rc,
                    ..
                },
            ) => {
                keys.push(sep);
                keys.extend(rk);
                children.extend(rc);
                for &c in children.iter() {
                    let g = storage.fetch(c)?;
                    let mut p = g.write();
                    let mut n = read_node(&p)?;
                    n.set_parent(left_id);
                    write_node(&mut p, &n)?;
                }
            }
            _ => return Err(DbError::Internal("merge type mismatch".into())),
        }
        {
            let g = storage.fetch(left_id)?;
            let mut p = g.write();
            write_node(&mut p, &left)?;
        }
        storage.free_page(right_id);
        Ok(())
    }

    pub fn range<V: Vfs>(
        &self,
        storage: &Storage<V>,
        lower: Option<&Key>,
        upper: Option<&Key>,
        limit: Option<usize>,
    ) -> DbResult<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut current = match lower {
            Some(k) => self.find_leaf(storage, k)?,
            None => self.leftmost_leaf(storage)?,
        };
        let cap = limit.unwrap_or(usize::MAX);
        let mut pages = 0usize;
        while current.is_valid() && out.len() < cap {
            pages += 1;
            if pages > storage.page_count() as usize + 1 {
                return Err(DbError::Corrupted("leaf chain cycle".into()));
            }
            let guard = storage.fetch(current)?;
            let page = guard.read();
            let Node::Leaf {
                keys, vals, next, ..
            } = read_node(&page)?
            else {
                return Err(DbError::Corrupted("range hit an interior page".into()));
            };
            for (k, v) in keys.into_iter().zip(vals) {
                if let Some(lo) = lower {
                    if k < *lo {
                        continue;
                    }
                }
                if let Some(up) = upper {
                    if k > *up {
                        return Ok(out);
                    }
                }
                out.push((k, v));
                if out.len() >= cap {
                    break;
                }
            }
            current = next;
        }
        Ok(out)
    }

    pub fn scan_all<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<Vec<(Key, Vec<u8>)>> {
        self.range(storage, None, None, None)
    }

    /// Visit payloads in key order: entries starting with `prefix`, or, when it
    /// is empty, entries whose first value lies within the inclusive bounds.
    pub fn scan_from<V: Vfs>(
        &self,
        storage: &Storage<V>,
        prefix: &[Value],
        lower: Option<&Value>,
        upper: Option<&Value>,
        mut visit: impl FnMut(&[u8]) -> DbResult<()>,
    ) -> DbResult<()> {
        let start: Key = if prefix.is_empty() {
            lower.cloned().into_iter().collect()
        } else {
            prefix.to_vec()
        };
        let mut current = if start.is_empty() {
            self.leftmost_leaf(storage)?
        } else {
            self.find_leaf(storage, &start)?
        };
        let mut pages = 0usize;
        while current.is_valid() {
            pages += 1;
            if pages > storage.page_count() as usize + 1 {
                return Err(DbError::Corrupted("leaf chain cycle".into()));
            }
            let guard = storage.fetch(current)?;
            let page = guard.read();
            let mut leaf = LeafReader::new(&page)?;
            while let Some((key, payload)) = leaf.next()? {
                match key_order(key, &start)? {
                    Ordering::Less => continue,
                    Ordering::Greater if !prefix.is_empty() => return Ok(()),
                    _ => {}
                }
                if let Some(up) = upper {
                    if key_order(key, std::slice::from_ref(up))? == Ordering::Greater {
                        return Ok(());
                    }
                }
                visit(payload)?;
            }
            current = leaf.next_leaf();
        }
        Ok(())
    }

    fn leftmost_leaf<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<PageId> {
        let mut current = self.root(storage)?;
        for depth in 0.. {
            check_depth(depth)?;
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match read_node(&page)? {
                Node::Leaf { .. } => return Ok(current),
                Node::Interior { children, .. } => current = children[0],
            }
        }
        Err(too_deep())
    }

    /// Leaf that holds the first entry not below `key`, or the leaf before it.
    fn find_leaf<V: Vfs>(&self, storage: &Storage<V>, key: &Key) -> DbResult<PageId> {
        let mut current = self.root(storage)?;
        for depth in 0.. {
            check_depth(depth)?;
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match child_for(&page, key)? {
                Some(child) => current = child,
                None => return Ok(current),
            }
        }
        Err(too_deep())
    }
}
