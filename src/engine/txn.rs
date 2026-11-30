use crate::storage::heap::Rid;
use crate::types::Value;

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRef {
    Stored(Rid),
    Local(u64),
}

#[derive(Clone, Debug)]
pub struct TableRow {
    pub reference: RowRef,
    /// `(xmin, xmax)` of the stored version when it was read.
    pub version: (u64, u64),
    pub values: Vec<Value>,
}

/// Pending change to a committed row.
#[derive(Clone, Debug)]
pub struct StoredWrite {
    /// Version the transaction read; commit fails if it has moved on.
    pub expect: (u64, u64),
    /// New contents, or `None` for a delete.
    pub values: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Default)]
pub struct TableWrites {
    pub stored: BTreeMap<Rid, StoredWrite>,
    pub inserts: BTreeMap<u64, Vec<Value>>,
}

impl TableWrites {
    /// Rows this transaction would leave behind, other than untouched ones.
    pub fn new_rows(&self) -> impl Iterator<Item = &Vec<Value>> {
        self.stored
            .values()
            .filter_map(|w| w.values.as_ref())
            .chain(self.inserts.values())
    }
}

enum Undo {
    Stored(String, Rid, Option<StoredWrite>),
    Insert(String, u64, Option<Vec<Value>>),
}

/// A transaction's buffered writes, kept per table and keyed by row, so reads
/// can overlay them without scanning the whole write set.
pub struct TxnState {
    pub snapshot: u64,
    pub explicit: bool,
    tables: BTreeMap<String, TableWrites>,
    next_local: u64,
    /// Previous values, newest last, since the current statement began.
    undo: Vec<Undo>,
}

impl TxnState {
    pub fn new(snapshot: u64, explicit: bool) -> Self {
        TxnState {
            snapshot,
            explicit,
            tables: BTreeMap::new(),
            next_local: 1,
            undo: Vec::new(),
        }
    }

    pub fn writes(&self, table: &str) -> Option<&TableWrites> {
        self.tables.get(table)
    }

    pub fn all_writes(&self) -> &BTreeMap<String, TableWrites> {
        &self.tables
    }

    pub fn take_writes(&mut self) -> BTreeMap<String, TableWrites> {
        self.undo.clear();
        std::mem::take(&mut self.tables)
    }

    pub fn put_writes(&mut self, writes: BTreeMap<String, TableWrites>) {
        self.tables = writes;
    }

    pub fn is_empty(&self) -> bool {
        self.tables
            .values()
            .all(|t| t.stored.is_empty() && t.inserts.is_empty())
    }

    fn table_mut(&mut self, table: &str) -> &mut TableWrites {
        if !self.tables.contains_key(table) {
            self.tables
                .insert(table.to_string(), TableWrites::default());
        }
        self.tables.get_mut(table).expect("just inserted")
    }

    pub fn insert(&mut self, table: &str, values: Vec<Value>) {
        let id = self.next_local;
        self.next_local += 1;
        self.undo.push(Undo::Insert(table.to_string(), id, None));
        self.table_mut(table).inserts.insert(id, values);
    }

    /// Buffer new contents (`Some`) or a delete (`None`) for a row.
    pub fn write(&mut self, table: &str, row: &TableRow, values: Option<Vec<Value>>) {
        match row.reference {
            RowRef::Stored(rid) => {
                let writes = self.table_mut(table);
                let old = writes.stored.remove(&rid);
                let expect = old.as_ref().map_or(row.version, |w| w.expect);
                writes.stored.insert(rid, StoredWrite { expect, values });
                self.undo.push(Undo::Stored(table.to_string(), rid, old));
            }
            RowRef::Local(id) => {
                let writes = self.table_mut(table);
                let old = writes.inserts.remove(&id);
                if let Some(v) = values {
                    writes.inserts.insert(id, v);
                }
                self.undo.push(Undo::Insert(table.to_string(), id, old));
            }
        }
    }

    /// Begin a statement: everything from here on can be undone by `rollback_statement`.
    pub fn begin_statement(&mut self) {
        self.undo.clear();
    }

    pub fn rollback_statement(&mut self) {
        while let Some(undo) = self.undo.pop() {
            match undo {
                Undo::Stored(table, rid, old) => {
                    let map = &mut self.table_mut(&table).stored;
                    match old {
                        Some(w) => map.insert(rid, w),
                        None => map.remove(&rid),
                    };
                }
                Undo::Insert(table, id, old) => {
                    let map = &mut self.table_mut(&table).inserts;
                    match old {
                        Some(v) => map.insert(id, v),
                        None => map.remove(&id),
                    };
                }
            }
        }
    }
}
