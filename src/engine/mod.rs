pub mod ddl;
pub mod dml;
pub mod txn;

use crate::catalog::Catalog;
use crate::error::{DbError, DbResult};
use crate::exec::eval::Scope;
use crate::exec::execute_plan;
use crate::plan::planner::plan_select;
use crate::plan::{Plan, RunStat};
use crate::sql::ast::{Select, Statement};
use crate::sql::parser::{count_parameters, parse_statement};
use crate::storage::btree::BTree;
use crate::storage::heap::{Heap, Rid};

use crate::storage::store::{RootKind, Storage};
use crate::storage::vfs::{OsVfs, Vfs};
use crate::types::Value;
use txn::{RowRef, TableRow, TxnState, WriteOp};

use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub affected: usize,
    pub message: Option<String>,
}

impl QueryResult {
    pub fn ok(message: impl Into<String>) -> Self {
        QueryResult {
            message: Some(message.into()),
            ..Default::default()
        }
    }
}

pub struct Database<V: Vfs = OsVfs> {
    pub(crate) storage: Storage<V>,
    pub(crate) catalog: Catalog,
    pub(crate) txns: BTreeMap<u64, TxnState>,
    pub(crate) active_txn: Option<u64>,
    pub(crate) next_txn_id: u64,
}

impl Database<OsVfs> {
    pub fn open(path: &str) -> DbResult<Self> {
        Database::with_vfs(OsVfs, path, None)
    }
}

impl<V: Vfs> Database<V> {
    pub fn with_vfs(vfs: V, path: &str, pool_size: Option<usize>) -> DbResult<Self> {
        let storage = Storage::open(vfs, path, pool_size)?;
        let fresh = storage.root(RootKind::Tables) == 0
            || storage.root(RootKind::Columns) == 0
            || storage.root(RootKind::Indexes) == 0
            || storage.root(RootKind::Constraints) == 0
            || storage.root(RootKind::Stats) == 0;
        let catalog = if fresh {
            let cat = Catalog::new();
            let cts = storage.take_cts();
            storage.commit_apply(cts, |s| cat.persist(s, cts))?;
            cat
        } else {
            Catalog::load(&storage)?
        };
        Ok(Database {
            storage,
            catalog,
            txns: BTreeMap::new(),
            active_txn: None,
            next_txn_id: 1,
        })
    }

    pub fn execute(&mut self, sql: &str) -> DbResult<QueryResult> {
        self.execute_params(sql, &[])
    }

    pub fn execute_params(&mut self, sql: &str, params: &[Value]) -> DbResult<QueryResult> {
        let expected = count_parameters(sql)?;
        if params.len() != expected {
            return Err(DbError::Runtime(format!(
                "statement needs {expected} parameter(s), got {}",
                params.len()
            )));
        }
        let stmt = parse_statement(sql)?;
        self.execute_statement(&stmt, params)
    }

    pub fn prepare(&mut self, sql: &str) -> DbResult<PreparedStatement> {
        let stmt = parse_statement(sql)?;
        let params = count_parameters(sql)?;
        Ok(PreparedStatement {
            statement: stmt,
            params,
            bound: Vec::new(),
        })
    }

    /// Start an explicit transaction and make it the active one. Several
    /// transactions may be open at once; snapshot isolation keeps their reads
    /// independent until commit.
    pub fn begin_transaction(&mut self) -> DbResult<u64> {
        let id = self.new_txn(true);
        self.active_txn = Some(id);
        Ok(id)
    }

    pub fn commit_transaction(&mut self, id: u64) -> DbResult<()> {
        if !self.txns.contains_key(&id) {
            return Err(DbError::Runtime(format!("no transaction {id}")));
        }
        let previous = self.active_txn;
        self.active_txn = Some(id);
        let result = dml::commit_transaction(self, id);
        if result.is_ok() || !self.txns.contains_key(&id) {
            self.active_txn = if previous == Some(id) { None } else { previous };
        } else {
            self.active_txn = previous;
        }
        result
    }

    pub fn rollback_transaction(&mut self, id: u64) -> DbResult<()> {
        if self.txns.remove(&id).is_none() {
            return Err(DbError::Runtime(format!("no transaction {id}")));
        }
        if self.active_txn == Some(id) {
            self.active_txn = None;
        }
        Ok(())
    }

    pub fn execute_in(&mut self, id: u64, sql: &str) -> DbResult<QueryResult> {
        self.execute_in_params(id, sql, &[])
    }

    pub fn execute_in_params(
        &mut self,
        id: u64,
        sql: &str,
        params: &[Value],
    ) -> DbResult<QueryResult> {
        if !self.txns.contains_key(&id) {
            return Err(DbError::Runtime(format!("no transaction {id}")));
        }
        let previous = self.active_txn;
        self.active_txn = Some(id);
        let result = self.execute_params(sql, params);
        self.active_txn = previous;
        result
    }

    pub fn active_transaction(&self) -> Option<u64> {
        self.active_txn
    }

    pub fn open_transactions(&self) -> Vec<u64> {
        self.txns.keys().copied().collect()
    }

    pub(crate) fn new_txn(&mut self, explicit: bool) -> u64 {
        let id = self.next_txn_id;
        self.next_txn_id += 1;
        self.txns
            .insert(id, TxnState::new(self.storage.durable_cts(), explicit));
        id
    }

    pub(crate) fn current_txn(&self) -> Option<&TxnState> {
        self.active_txn.and_then(|id| self.txns.get(&id))
    }

    pub(crate) fn current_txn_mut(&mut self) -> Option<&mut TxnState> {
        self.active_txn.and_then(|id| self.txns.get_mut(&id))
    }

    pub fn execute_statement(
        &mut self,
        stmt: &Statement,
        params: &[Value],
    ) -> DbResult<QueryResult> {
        match stmt {
            Statement::Select(select) => self.run_select(select, params, &[]),
            Statement::Insert(insert) => dml::insert(self, insert, params),
            Statement::Update(update) => dml::update(self, update, params),
            Statement::Delete(delete) => dml::delete(self, delete, params),
            Statement::CreateTable(c) => ddl::create_table(self, c),
            Statement::CreateIndex(c) => ddl::create_index(self, c),
            Statement::DropTable { name, if_exists } => ddl::drop_table(self, name, *if_exists),
            Statement::DropIndex { name, if_exists } => ddl::drop_index(self, name, *if_exists),
            Statement::Analyze { table } => ddl::analyze(self, table.as_deref()),
            Statement::Begin => {
                if self.active_txn.is_some() {
                    return Err(DbError::Runtime("a transaction is already open".into()));
                }
                self.begin_transaction()?;
                Ok(QueryResult::ok("BEGIN"))
            }
            Statement::Commit => {
                let Some(id) = self.active_txn else {
                    return Err(DbError::Runtime("no transaction is open".into()));
                };
                self.commit_transaction(id)?;
                Ok(QueryResult::ok("COMMIT"))
            }
            Statement::Rollback => {
                let Some(id) = self.active_txn else {
                    return Err(DbError::Runtime("no transaction is open".into()));
                };
                self.rollback_transaction(id)?;
                Ok(QueryResult::ok("ROLLBACK"))
            }
            Statement::Explain { analyze, statement } => self.explain(statement, *analyze, params),
        }
    }

    fn explain(
        &mut self,
        stmt: &Statement,
        analyze: bool,
        params: &[Value],
    ) -> DbResult<QueryResult> {
        match stmt {
            Statement::Select(select) => {
                let plan = self.build_plan(select, params)?;
                if analyze {
                    let mut stats = Vec::new();
                    let start = Instant::now();
                    let rows = execute_plan(self, &plan, params, &[], Some(&mut stats))?;
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    let mut lines = self.format_plan(&plan, 0, Some(&stats));
                    lines.push(format!(
                        "actual rows: {}  total time: {:.3} ms",
                        rows.len(),
                        elapsed
                    ));
                    Ok(QueryResult {
                        columns: vec!["plan".into()],
                        rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
                        affected: 0,
                        message: None,
                    })
                } else {
                    let lines = self.format_plan(&plan, 0, None);
                    Ok(QueryResult {
                        columns: vec!["plan".into()],
                        rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
                        affected: 0,
                        message: None,
                    })
                }
            }
            _ => {
                if analyze {
                    let start = Instant::now();
                    let result = self.execute_statement(stmt, params)?;
                    Ok(QueryResult {
                        columns: vec!["plan".into()],
                        rows: vec![vec![Value::Text(format!(
                            "{}  affected: {}  time: {:.3} ms",
                            stmt,
                            result.affected,
                            start.elapsed().as_secs_f64() * 1000.0
                        ))]],
                        affected: 0,
                        message: None,
                    })
                } else {
                    Ok(QueryResult {
                        columns: vec!["plan".into()],
                        rows: vec![vec![Value::Text(format!("Modify: {stmt}"))]],
                        affected: 0,
                        message: None,
                    })
                }
            }
        }
    }

    fn format_plan(&self, plan: &Plan, depth: usize, stats: Option<&[RunStat]>) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = format!(
            "{}{}  (est rows {:.0})",
            "  ".repeat(depth),
            plan.label(),
            plan.est_rows
        );
        if let Some(stats) = stats {
            if let Some(s) = stats.iter().find(|s| s.id == plan.id) {
                line.push_str(&format!(
                    "  actual rows {}  {:.3} ms",
                    s.rows,
                    s.micros as f64 / 1000.0
                ));
            }
        }
        lines.push(line);
        for child in plan.children() {
            lines.extend(self.format_plan(child, depth + 1, stats));
        }
        lines
    }

    pub fn run_select(
        &mut self,
        select: &Select,
        params: &[Value],
        outer: &[Scope],
    ) -> DbResult<QueryResult> {
        let plan = self.build_plan(select, params)?;
        let columns = plan.schema.column_names();
        let rows = execute_plan(self, &plan, params, outer, None)?;
        Ok(QueryResult {
            columns,
            rows,
            affected: 0,
            message: None,
        })
    }

    pub(crate) fn build_plan(&self, select: &Select, params: &[Value]) -> DbResult<Plan> {
        plan_select(
            &self.catalog,
            &self.storage,
            self.allow_index(),
            select,
            params,
        )
    }

    pub(crate) fn subquery_rows(
        &mut self,
        select: &Select,
        params: &[Value],
        outer: &[Scope],
    ) -> DbResult<Vec<Vec<Value>>> {
        let plan = self.build_plan(select, params)?;
        execute_plan(self, &plan, params, outer, None)
    }

    pub(crate) fn snapshot(&self) -> u64 {
        self.current_txn()
            .map(|t| t.snapshot)
            .unwrap_or_else(|| self.storage.durable_cts())
    }

    pub(crate) fn allow_index(&self) -> bool {
        self.current_txn()
            .map(|t| t.writes.is_empty())
            .unwrap_or(true)
    }

    pub(crate) fn scan_table(&self, name: &str) -> DbResult<Vec<TableRow>> {
        self.scan_table_at(name, self.snapshot())
    }

    pub(crate) fn scan_table_latest(&self, name: &str) -> DbResult<Vec<TableRow>> {
        self.scan_table_at(name, self.storage.durable_cts())
    }

    fn scan_table_at(&self, name: &str, snapshot: u64) -> DbResult<Vec<TableRow>> {
        let table = self
            .catalog
            .table(name)
            .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))?;
        let heap = Heap::from_meta(table.heap_meta);
        let stored = heap.scan(&self.storage)?;
        let mut out = Vec::new();
        for rec in stored {
            if !visible(rec.xmin, rec.xmax, snapshot) {
                continue;
            }
            let values = crate::types::decode_row(&rec.data)?;
            if values.len() != table.columns.len() {
                return Err(DbError::Corrupted(format!(
                    "row in {} has {} values, expected {}",
                    table.name,
                    values.len(),
                    table.columns.len()
                )));
            }
            let mut include = true;
            let mut final_values = values;
            if let Some(txn) = self.current_txn() {
                if let Some(op) = txn.stored_op(&table.name, rec.rid) {
                    match op {
                        WriteOp::Update { values, .. } => final_values = values.clone(),
                        WriteOp::Delete { .. } => include = false,
                        WriteOp::Insert { .. } => {}
                    }
                }
            }
            if include {
                out.push(TableRow {
                    reference: RowRef::Stored(rec.rid),
                    values: final_values,
                });
            }
        }
        if let Some(txn) = self.current_txn() {
            for (id, values) in txn.inserts_for(&table.name) {
                out.push(TableRow {
                    reference: RowRef::Local(id),
                    values,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn scan_index(
        &self,
        index: &str,
        lower: Option<&[Value]>,
        prefix: Option<&[Value]>,
    ) -> DbResult<Vec<TableRow>> {
        if !self.allow_index() {
            return Err(DbError::Internal(
                "index scan inside a write transaction".into(),
            ));
        }
        let idx = self
            .catalog
            .index(index)
            .ok_or_else(|| DbError::Runtime(format!("no such index: {index}")))?;
        let table = self
            .catalog
            .table(&idx.table)
            .ok_or_else(|| DbError::Corrupted("index points at a missing table".into()))?;
        let bt = BTree::from_meta(idx.meta_page);
        let entries = match prefix {
            Some(p) => bt.range_prefix(&self.storage, p, None)?,
            None => {
                let lower_key = lower.map(|v| v.to_vec());
                bt.range(&self.storage, lower_key.as_ref(), None, None)?
            }
        };
        let heap = Heap::from_meta(table.heap_meta);
        let snapshot = self.snapshot();
        let mut out = Vec::new();
        for (_, payload) in entries {
            if payload.len() != 8 {
                return Err(DbError::Corrupted("index payload is not a RID".into()));
            }
            let raw = i64::from_le_bytes(payload.try_into().unwrap());
            let rid =
                Rid::from_i64(raw).ok_or_else(|| DbError::Corrupted("bad RID in index".into()))?;
            let rec = heap.read(&self.storage, rid)?;
            if !visible(rec.xmin, rec.xmax, snapshot) {
                continue;
            }
            let values = crate::types::decode_row(&rec.data)?;
            if values.len() != table.columns.len() {
                return Err(DbError::Corrupted("row column count mismatch".into()));
            }
            out.push(TableRow {
                reference: RowRef::Stored(rid),
                values,
            });
        }
        Ok(out)
    }

    pub(crate) fn index_lookup(&self, index: &str, key: &[Value]) -> DbResult<Vec<TableRow>> {
        self.scan_index(index, Some(key), Some(key))
    }

    pub(crate) fn table_schema(&self, name: &str) -> DbResult<crate::catalog::TableSchema> {
        self.catalog
            .table(name)
            .cloned()
            .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn vacuum(&mut self) -> DbResult<usize> {
        let removed = dml::vacuum(self)?;
        self.storage.maybe_checkpoint()?;
        Ok(removed)
    }

    pub fn checkpoint(&mut self) -> DbResult<()> {
        if self.active_txn.is_some() {
            return Err(DbError::Runtime(
                "cannot checkpoint inside a transaction".into(),
            ));
        }
        self.storage.checkpoint()
    }

    pub fn close(&mut self) -> DbResult<()> {
        let ids: Vec<u64> = self.txns.keys().copied().collect();
        for id in ids {
            self.commit_transaction(id)?;
        }
        self.storage.checkpoint()
    }

    pub(crate) fn heap_of(&self, table: &str) -> DbResult<Heap> {
        Ok(Heap::from_meta(self.table_schema(table)?.heap_meta))
    }
}

pub fn visible(xmin: u64, xmax: u64, snapshot: u64) -> bool {
    (xmin == 0 || xmin <= snapshot) && (xmax == 0 || xmax > snapshot)
}

pub struct PreparedStatement {
    pub statement: Statement,
    pub params: usize,
    pub bound: Vec<Option<Value>>,
}

impl PreparedStatement {
    pub fn parameter_count(&self) -> usize {
        self.params
    }

    pub fn bind(&mut self, index: usize, value: Value) -> DbResult<()> {
        if index >= self.params {
            return Err(DbError::Runtime(format!(
                "parameter index {} out of range",
                index + 1
            )));
        }
        if self.bound.len() < self.params {
            self.bound.resize(self.params, None);
        }
        self.bound[index] = Some(value);
        Ok(())
    }

    pub fn bind_all(&mut self, values: &[Value]) -> DbResult<()> {
        if values.len() != self.params {
            return Err(DbError::Runtime(format!(
                "statement needs {} parameter(s), got {}",
                self.params,
                values.len()
            )));
        }
        self.bound = values.iter().cloned().map(Some).collect();
        Ok(())
    }

    pub fn query<V: Vfs>(&self, db: &mut Database<V>) -> DbResult<QueryResult> {
        self.check()?;
        let values: Vec<Value> = self.bound.iter().cloned().map(Option::unwrap).collect();
        db.execute_statement(&self.statement, &values)
    }

    pub fn execute<V: Vfs>(&self, db: &mut Database<V>) -> DbResult<QueryResult> {
        self.query(db)
    }

    fn check(&self) -> DbResult<()> {
        if self.bound.len() != self.params {
            return Err(DbError::Runtime(format!(
                "{} parameter(s) were not bound",
                self.params.saturating_sub(self.bound.len())
            )));
        }
        if self.bound.iter().any(Option::is_none) {
            return Err(DbError::Runtime("not all parameters were bound".into()));
        }
        Ok(())
    }
}

pub fn format_value(v: &Value) -> String {
    v.to_string()
}
