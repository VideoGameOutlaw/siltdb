use crate::error::{DbError, DbResult};
use crate::storage::heap::Rid;
use crate::types::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRef {
    Stored(Rid),
    Local(i64),
}

#[derive(Clone, Debug)]
pub struct TableRow {
    pub reference: RowRef,
    pub values: Vec<Value>,
}

#[derive(Clone, Debug)]
pub enum WriteOp {
    Insert {
        table: String,
        local_id: i64,
        values: Vec<Value>,
    },
    Update {
        table: String,
        rid: Rid,
        expect_xmin: u64,
        expect_xmax: u64,
        values: Vec<Value>,
    },
    Delete {
        table: String,
        rid: Rid,
        expect_xmin: u64,
        expect_xmax: u64,
    },
}

pub struct TxnState {
    pub snapshot: u64,
    pub explicit: bool,
    pub writes: Vec<WriteOp>,
    next_local: i64,
}

impl TxnState {
    pub fn new(snapshot: u64, explicit: bool) -> Self {
        TxnState {
            snapshot,
            explicit,
            writes: Vec::new(),
            next_local: -1,
        }
    }

    pub fn insert(&mut self, table: &str, values: Vec<Value>) -> i64 {
        let id = self.next_local;
        self.next_local -= 1;
        self.writes.push(WriteOp::Insert {
            table: table.to_string(),
            local_id: id,
            values,
        });
        id
    }

    pub fn update_stored(
        &mut self,
        table: &str,
        rid: Rid,
        xmin: u64,
        xmax: u64,
        values: Vec<Value>,
    ) -> DbResult<()> {
        if let Some(op) = self.writes.iter_mut().find(|w| match w {
            WriteOp::Update {
                table: t, rid: r, ..
            }
            | WriteOp::Delete {
                table: t, rid: r, ..
            } => t == table && *r == rid,
            _ => false,
        }) {
            match op {
                WriteOp::Update { values: v, .. } => *v = values,
                WriteOp::Delete { .. } => {
                    return Err(DbError::Internal("update of deleted row".into()))
                }
                _ => unreachable!(),
            }
            return Ok(());
        }
        self.writes.push(WriteOp::Update {
            table: table.to_string(),
            rid,
            expect_xmin: xmin,
            expect_xmax: xmax,
            values,
        });
        Ok(())
    }

    pub fn delete_stored(&mut self, table: &str, rid: Rid, xmin: u64, xmax: u64) {
        if let Some(op) = self.writes.iter_mut().find(|w| match w {
            WriteOp::Update {
                table: t, rid: r, ..
            }
            | WriteOp::Delete {
                table: t, rid: r, ..
            } => t == table && *r == rid,
            _ => false,
        }) {
            *op = WriteOp::Delete {
                table: table.to_string(),
                rid,
                expect_xmin: xmin,
                expect_xmax: xmax,
            };
            return;
        }
        self.writes.push(WriteOp::Delete {
            table: table.to_string(),
            rid,
            expect_xmin: xmin,
            expect_xmax: xmax,
        });
    }

    pub fn update_local(&mut self, local_id: i64, values: Vec<Value>) -> DbResult<()> {
        for w in &mut self.writes {
            if let WriteOp::Insert {
                local_id: id,
                values: v,
                ..
            } = w
            {
                if *id == local_id {
                    *v = values;
                    return Ok(());
                }
            }
        }
        Err(DbError::Internal("update of missing local row".into()))
    }

    pub fn delete_local(&mut self, local_id: i64) {
        self.writes
            .retain(|w| !matches!(w, WriteOp::Insert { local_id: id, .. } if *id == local_id));
    }

    pub fn stored_op(&self, table: &str, rid: Rid) -> Option<&WriteOp> {
        self.writes.iter().find(|w| match w {
            WriteOp::Update {
                table: t, rid: r, ..
            }
            | WriteOp::Delete {
                table: t, rid: r, ..
            } => t == table && *r == rid,
            _ => false,
        })
    }

    pub fn local_op(&self, id: i64) -> Option<&WriteOp> {
        self.writes
            .iter()
            .find(|w| matches!(w, WriteOp::Insert { local_id, .. } if *local_id == id))
    }

    pub fn inserts_for(&self, table: &str) -> Vec<(i64, Vec<Value>)> {
        self.writes
            .iter()
            .filter_map(|w| match w {
                WriteOp::Insert {
                    table: t,
                    local_id,
                    values,
                } if t == table => Some((*local_id, values.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn updates_for(&self, table: &str) -> Vec<(Rid, Vec<Value>)> {
        self.writes
            .iter()
            .filter_map(|w| match w {
                WriteOp::Update {
                    table: t,
                    rid,
                    values,
                    ..
                } if t == table => Some((*rid, values.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn deletes_for(&self, table: &str) -> Vec<Rid> {
        self.writes
            .iter()
            .filter_map(|w| match w {
                WriteOp::Delete { table: t, rid, .. } if t == table => Some(*rid),
                _ => None,
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    pub fn savepoint(&self) -> (usize, i64) {
        (self.writes.len(), self.next_local)
    }

    pub fn restore(&mut self, savepoint: (usize, i64)) {
        self.writes.truncate(savepoint.0);
        self.next_local = savepoint.1;
    }
}
