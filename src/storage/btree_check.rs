use crate::error::{DbError, DbResult};
use crate::storage::btree::{BTree, Key};
use crate::storage::btree_node::{read_node, Node};
use crate::storage::page::PageId;
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;

impl BTree {
    pub fn check_invariants<V: Vfs>(&self, storage: &Storage<V>) -> DbResult<Vec<(Key, Vec<u8>)>> {
        let root = self.root(storage)?;
        let mut leaves = Vec::new();
        let mut all = Vec::new();
        self.check_node(storage, root, PageId::INVALID, &mut leaves, &mut all)?;
        for pair in leaves.windows(2) {
            if pair[0].1 != pair[1].0 {
                return Err(DbError::Internal("leaf links are inconsistent".into()));
            }
        }
        for pair in all.windows(2) {
            if pair[0].0 >= pair[1].0 {
                return Err(DbError::Internal(
                    "B-tree keys are not strictly ordered".into(),
                ));
            }
        }
        Ok(all)
    }

    fn check_node<V: Vfs>(
        &self,
        storage: &Storage<V>,
        page_id: PageId,
        parent: PageId,
        leaves: &mut Vec<(PageId, PageId)>,
        all: &mut Vec<(Key, Vec<u8>)>,
    ) -> DbResult<()> {
        let guard = storage.fetch(page_id)?;
        let page = guard.read();
        let node = read_node(&page)?;
        if node.parent() != parent {
            return Err(DbError::Internal(format!(
                "bad parent pointer on page {}: have {}, want {}",
                page_id.0,
                node.parent().0,
                parent.0
            )));
        }
        match node {
            Node::Leaf {
                keys,
                vals,
                next,
                prev,
                ..
            } => {
                leaves.push((page_id, next));
                if prev.is_valid() {
                    let g = storage.fetch(prev)?;
                    let p = g.read();
                    if let Node::Leaf { next: n, .. } = read_node(&p)? {
                        if n != page_id {
                            return Err(DbError::Internal("prev/next leaf mismatch".into()));
                        }
                    }
                }
                for (k, v) in keys.into_iter().zip(vals) {
                    all.push((k, v));
                }
            }
            Node::Interior { keys, children, .. } => {
                if children.len() != keys.len() + 1 {
                    return Err(DbError::Internal("interior child count mismatch".into()));
                }
                for (i, key) in keys.iter().enumerate() {
                    let left_max = self.max_key(storage, children[i])?;
                    let right_min = self.min_key(storage, children[i + 1])?;
                    if !(left_max < *key && *key <= right_min) {
                        return Err(DbError::Internal(format!(
                            "separator {i} is outside its children"
                        )));
                    }
                }
                for &child in &children {
                    self.check_node(storage, child, page_id, leaves, all)?;
                }
            }
        }
        Ok(())
    }

    fn max_key<V: Vfs>(&self, storage: &Storage<V>, page_id: PageId) -> DbResult<Key> {
        let mut current = page_id;
        loop {
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match read_node(&page)? {
                Node::Leaf { keys, .. } => {
                    return keys
                        .last()
                        .cloned()
                        .ok_or_else(|| DbError::Internal("empty leaf".into()));
                }
                Node::Interior { children, .. } => {
                    current = *children
                        .last()
                        .ok_or_else(|| DbError::Internal("interior without children".into()))?
                }
            }
        }
    }

    fn min_key<V: Vfs>(&self, storage: &Storage<V>, page_id: PageId) -> DbResult<Key> {
        let mut current = page_id;
        loop {
            let guard = storage.fetch(current)?;
            let page = guard.read();
            match read_node(&page)? {
                Node::Leaf { keys, .. } => {
                    return keys
                        .first()
                        .cloned()
                        .ok_or_else(|| DbError::Internal("empty leaf".into()));
                }
                Node::Interior { children, .. } => current = children[0],
            }
        }
    }
}
