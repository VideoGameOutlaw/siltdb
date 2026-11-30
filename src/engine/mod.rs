pub mod ddl;
pub mod dml;
pub mod prepared;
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
use crate::types::{hash_key, Truth, Value};
use txn::{RowRef, TableRow, TxnState};

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::time::Instant;

pub use prepared::PreparedStatement;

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
    subqueries: HashMap<usize, Rc<Subquery>>,
    /// Outermost enclosing-query level read since it was last reset; levels
    /// count from 0 at the top. Tells whether a subquery was correlated.
    pub(crate) outer_level: Cell<usize>,
}

/// A subquery planned once per statement. The plan is kept alive for the whole
/// statement, so the addresses used as cache keys stay unique.
pub(crate) struct Subquery {
    plan: Plan,
    /// Result, once an execution has been seen to read no enclosing row.
    constant: std::cell::OnceCell<Rc<SubqueryResult>>,
}

pub(crate) struct SubqueryResult {
    pub rows: Vec<Vec<Value>>,
    /// Encoded non-NULL first columns, and whether a NULL was among them.
    members: std::cell::OnceCell<(HashSet<Vec<u8>>, bool)>,
}

impl SubqueryResult {
    /// SQL `value IN (subquery)`.
    pub fn contains(&self, value: &Value) -> Truth {
        if self.rows.is_empty() {
            return Truth::False;
        }
        if value.is_null() {
            return Truth::Unknown;
        }
        let (members, has_null) = self.members.get_or_init(|| {
            let mut set = HashSet::with_capacity(self.rows.len());
            let mut null = false;
            for v in self.rows.iter().filter_map(|r| r.first()) {
                if v.is_null() {
                    null = true;
                } else {
                    set.insert(hash_key(v));
                }
            }
            (set, null)
        });
        if members.contains(&hash_key(value)) {
            Truth::True
        } else if *has_null {
            Truth::Unknown
        } else {
            Truth::False
        }
    }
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
        let mut db = Database {
            storage,
            catalog,
            txns: BTreeMap::new(),
            active_txn: None,
            next_txn_id: 1,
            subqueries: HashMap::new(),
            outer_level: Cell::new(usize::MAX),
        };
        if db.storage.version() < crate::storage::store::VERSION {
            ddl::upgrade(&mut db)?;
        }
        Ok(db)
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
        // The statement may have ended either transaction.
        self.active_txn = previous.filter(|p| self.txns.contains_key(p));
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
        self.subqueries.clear();
        let result = self.dispatch(stmt, params);
        self.subqueries.clear();
        result
    }

    fn dispatch(&mut self, stmt: &Statement, params: &[Value]) -> DbResult<QueryResult> {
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
                let plan = self.build_plan(select, params, &[])?;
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
        outer: &[Scope<'_>],
    ) -> DbResult<QueryResult> {
        let plan = self.build_plan(select, params, outer)?;
        let columns = plan.schema.column_names();
        let rows = execute_plan(self, &plan, params, outer, None)?;
        Ok(QueryResult {
            columns,
            rows,
            affected: 0,
            message: None,
        })
    }

    pub(crate) fn build_plan(
        &self,
        select: &Select,
        params: &[Value],
        outer: &[Scope<'_>],
    ) -> DbResult<Plan> {
        let schemas: Vec<&crate::plan::Schema> = outer.iter().map(|s| s.schema).collect();
        plan_select(&self.catalog, &self.storage, select, params, &schemas)
    }

    /// Run a nested SELECT for the current outer row. An execution that reads
    /// nothing from an enclosing query cannot depend on it, so its result is
    /// reused for the rest of the statement.
    pub(crate) fn subquery(
        &mut self,
        select: &Select,
        params: &[Value],
        outer: &[Scope<'_>],
    ) -> DbResult<Rc<SubqueryResult>> {
        let key = select as *const Select as usize;
        let sub = match self.subqueries.get(&key) {
            Some(s) => s.clone(),
            None => {
                let plan = self.build_plan(select, params, outer)?;
                let sub = Rc::new(Subquery {
                    plan,
                    constant: std::cell::OnceCell::new(),
                });
                self.subqueries.insert(key, sub.clone());
                sub
            }
        };
        if let Some(rows) = sub.constant.get() {
            return Ok(rows.clone());
        }
        let before = self.outer_level.replace(usize::MAX);
        let rows = execute_plan(self, &sub.plan, params, outer, None);
        let read = self.outer_level.get();
        self.outer_level.set(before.min(read));
        let result = Rc::new(SubqueryResult {
            rows: rows?,
            members: std::cell::OnceCell::new(),
        });
        if read >= outer.len() {
            let _ = sub.constant.set(result.clone());
        }
        Ok(result)
    }

    /// Number of columns a planned subquery returns.
    pub(crate) fn subquery_width(&self, select: &Select) -> Option<usize> {
        let key = select as *const Select as usize;
        self.subqueries.get(&key).map(|s| s.plan.schema.cols.len())
    }

    pub(crate) fn snapshot(&self) -> u64 {
        self.current_txn()
            .map(|t| t.snapshot)
            .unwrap_or_else(|| self.storage.durable_cts())
    }

    fn decode(&self, table: &crate::catalog::TableSchema, data: &[u8]) -> DbResult<Vec<Value>> {
        let values = crate::types::decode_row(data)?;
        if values.len() != table.columns.len() {
            return Err(DbError::Corrupted(format!(
                "row in {} has {} values, expected {}",
                table.name,
                values.len(),
                table.columns.len()
            )));
        }
        Ok(values)
    }

    /// Rows visible to the current transaction, its own changes included.
    pub(crate) fn scan_table(&self, name: &str) -> DbResult<Vec<TableRow>> {
        self.scan_table_at(name, self.snapshot())
    }

    /// Latest committed rows with the current transaction's changes on top:
    /// what the table would hold if it committed now.
    pub(crate) fn scan_table_latest(&self, name: &str) -> DbResult<Vec<TableRow>> {
        self.scan_table_at(name, self.storage.durable_cts())
    }

    fn scan_table_at(&self, name: &str, snapshot: u64) -> DbResult<Vec<TableRow>> {
        let table = self
            .catalog
            .table(name)
            .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))?;
        let writes = self.current_txn().and_then(|t| t.writes(&table.name));
        let mut out = Vec::new();
        Heap::from_meta(table.heap_meta).for_each(&self.storage, |rid, version, data| {
            if !visible(version.0, version.1, snapshot) {
                return Ok(());
            }
            let values = match writes.and_then(|w| w.stored.get(&rid)) {
                Some(w) => match &w.values {
                    Some(v) => v.clone(),
                    None => return Ok(()),
                },
                None => self.decode(table, data)?,
            };
            out.push(TableRow {
                reference: RowRef::Stored(rid),
                version,
                values,
            });
            Ok(())
        })?;
        if let Some(w) = writes {
            out.extend(w.inserts.iter().map(|(id, values)| TableRow {
                reference: RowRef::Local(*id),
                version: (0, 0),
                values: values.clone(),
            }));
        }
        Ok(out)
    }

    /// Rows whose leading index columns equal `prefix`, or whose first column
    /// lies between the inclusive bounds when `prefix` is empty.
    pub(crate) fn scan_index(
        &self,
        index: &str,
        prefix: &[Value],
        lower: Option<&Value>,
        upper: Option<&Value>,
    ) -> DbResult<Vec<TableRow>> {
        self.scan_index_at(index, prefix, lower, upper, self.snapshot())
    }

    pub(crate) fn scan_index_at(
        &self,
        index: &str,
        prefix: &[Value],
        lower: Option<&Value>,
        upper: Option<&Value>,
        snapshot: u64,
    ) -> DbResult<Vec<TableRow>> {
        if prefix.iter().any(Value::is_null) {
            return Ok(Vec::new());
        }
        let (idx, table) = self
            .catalog
            .index_and_table(index)
            .ok_or_else(|| DbError::Runtime(format!("no such index: {index}")))?;
        let writes = self.current_txn().and_then(|t| t.writes(&table.name));
        let heap = Heap::from_meta(table.heap_meta);
        let mut rids = Vec::new();
        BTree::from_meta(idx.meta_page).scan_from(
            &self.storage,
            prefix,
            lower,
            upper,
            |payload| {
                let raw: [u8; 8] = payload
                    .try_into()
                    .map_err(|_| DbError::Corrupted("index payload is not a RID".into()))?;
                let rid = Rid::from_i64(i64::from_le_bytes(raw))
                    .ok_or_else(|| DbError::Corrupted("bad RID in index".into()))?;
                rids.push(rid);
                Ok(())
            },
        )?;
        let mut out = Vec::with_capacity(rids.len());
        for rid in rids {
            // A row changed by this transaction is added from the write set.
            if writes.is_some_and(|w| w.stored.contains_key(&rid)) {
                continue;
            }
            let rec = heap.read(&self.storage, rid)?;
            if !visible(rec.xmin, rec.xmax, snapshot) {
                continue;
            }
            out.push(TableRow {
                reference: RowRef::Stored(rid),
                version: (rec.xmin, rec.xmax),
                values: self.decode(table, &rec.data)?,
            });
        }
        let Some(w) = writes else { return Ok(out) };
        let cols: Vec<usize> = idx
            .columns
            .iter()
            .filter_map(|c| table.column_index(c))
            .collect();
        let matches = |values: &[Value]| {
            if prefix.is_empty() {
                let v = &values[cols[0]];
                lower.is_none_or(|l| v >= l) && upper.is_none_or(|u| v <= u)
            } else {
                prefix.iter().zip(&cols).all(|(p, c)| values[*c] == *p)
            }
        };
        for (rid, write) in &w.stored {
            if let Some(values) = write.values.as_ref().filter(|v| matches(v)) {
                out.push(TableRow {
                    reference: RowRef::Stored(*rid),
                    version: write.expect,
                    values: values.clone(),
                });
            }
        }
        for (id, values) in w.inserts.iter().filter(|(_, v)| matches(v)) {
            out.push(TableRow {
                reference: RowRef::Local(*id),
                version: (0, 0),
                values: values.clone(),
            });
        }
        Ok(out)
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
        self.storage.checkpoint_if_needed();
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

    /// Roll back open transactions and checkpoint. Work that was never
    /// committed is not committed here.
    pub fn close(&mut self) -> DbResult<()> {
        let ids: Vec<u64> = self.txns.keys().copied().collect();
        for id in ids {
            self.rollback_transaction(id)?;
        }
        self.storage.checkpoint()
    }
}

pub fn visible(xmin: u64, xmax: u64, snapshot: u64) -> bool {
    (xmin == 0 || xmin <= snapshot) && (xmax == 0 || xmax > snapshot)
}

pub fn format_value(v: &Value) -> String {
    v.to_string()
}
