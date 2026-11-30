use crate::catalog::{IndexSchema, TableSchema};
use crate::engine::txn::{TableRow, TableWrites};
use crate::engine::{Database, QueryResult};
use crate::error::{DbError, DbResult};
use crate::exec::eval::eval;
use crate::plan::bind::bind;
use crate::plan::planner::plan_target;
use crate::plan::Schema;
use crate::sql::ast::{Delete, Expr, Insert, InsertSource, Update};
use crate::sql::parser::parse_expression;
use crate::storage::btree::BTree;
use crate::storage::heap::{Heap, Rid};
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::{decode_row, encode_row, hash_row, truth_of, Truth, Value};

use std::collections::{BTreeMap, HashMap, HashSet};

pub fn insert<V: Vfs>(
    db: &mut Database<V>,
    insert: &Insert,
    params: &[Value],
) -> DbResult<QueryResult> {
    let implicit = begin_write(db);
    let result = insert_inner(db, insert, params);
    finish(db, implicit, result)
}

pub fn update<V: Vfs>(
    db: &mut Database<V>,
    update: &Update,
    params: &[Value],
) -> DbResult<QueryResult> {
    let implicit = begin_write(db);
    let result = update_inner(db, update, params);
    finish(db, implicit, result)
}

pub fn delete<V: Vfs>(
    db: &mut Database<V>,
    delete: &Delete,
    params: &[Value],
) -> DbResult<QueryResult> {
    let implicit = begin_write(db);
    let result = delete_inner(db, delete, params);
    finish(db, implicit, result)
}

/// Start a statement. Returns the id of the transaction opened for it, if it
/// is not already inside one.
fn begin_write<V: Vfs>(db: &mut Database<V>) -> Option<u64> {
    let implicit = if db.active_txn.is_some() {
        None
    } else {
        let id = db.new_txn(false);
        db.active_txn = Some(id);
        Some(id)
    };
    if let Some(txn) = db.current_txn_mut() {
        txn.begin_statement();
    }
    implicit
}

fn finish<V: Vfs>(
    db: &mut Database<V>,
    implicit: Option<u64>,
    result: DbResult<QueryResult>,
) -> DbResult<QueryResult> {
    let result = match (result, implicit) {
        (Ok(q), Some(id)) => db.commit_transaction(id).map(|()| q),
        (other, _) => other,
    };
    if result.is_err() {
        match implicit {
            Some(id) => {
                let _ = db.rollback_transaction(id);
            }
            // The transaction stays open, without this statement's effects.
            None => {
                if let Some(txn) = db.current_txn_mut() {
                    txn.rollback_statement();
                }
            }
        }
    }
    result
}

fn insert_inner<V: Vfs>(
    db: &mut Database<V>,
    insert: &Insert,
    params: &[Value],
) -> DbResult<QueryResult> {
    let table = db.table_schema(&insert.table)?;
    let targets = match &insert.columns {
        Some(cols) => {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for c in cols {
                let idx = table
                    .column_index(c)
                    .ok_or_else(|| DbError::Runtime(format!("no such column: {}", c)))?;
                if !seen.insert(idx) {
                    return Err(DbError::Runtime(format!("duplicate column: {}", c)));
                }
                out.push(idx);
            }
            out
        }
        None => (0..table.columns.len()).collect(),
    };

    let mut source_rows: Vec<Vec<Value>> = Vec::new();
    match &insert.source {
        InsertSource::Values(rows) => {
            for exprs in rows {
                if exprs.len() != targets.len() {
                    return Err(DbError::Runtime(format!(
                        "VALUES row has {} values, expected {}",
                        exprs.len(),
                        targets.len()
                    )));
                }
                let mut vals = Vec::with_capacity(exprs.len());
                for e in exprs {
                    vals.push(eval(db, e, &Schema::new(), &[], &[], params)?);
                }
                source_rows.push(vals);
            }
        }
        InsertSource::Select(select) => {
            let result = db.run_select(select, params, &[])?;
            if result.columns.len() != targets.len() {
                return Err(DbError::Runtime(format!(
                    "INSERT SELECT has {} columns, expected {}",
                    result.columns.len(),
                    targets.len()
                )));
            }
            source_rows = result.rows;
        }
    }

    let checker = RowChecker::new(&table)?;
    let mut provided = vec![false; table.columns.len()];
    for t in &targets {
        provided[*t] = true;
    }
    let mut defaults = Vec::new();
    for (i, col) in table.columns.iter().enumerate() {
        if let Some(sql) = col.default_sql.as_ref().filter(|_| !provided[i]) {
            defaults.push((i, parse_expression(sql)?));
        }
    }
    let mut rows = Vec::with_capacity(source_rows.len());
    for source in source_rows {
        let mut row = vec![Value::Null; table.columns.len()];
        for (slot, value) in targets.iter().zip(source) {
            row[*slot] = value;
        }
        for (i, expr) in &defaults {
            row[*i] = eval(db, expr, &Schema::new(), &[], &[], &[])?;
        }
        rows.push(checker.check(db, row)?);
    }
    let count = rows.len();
    let txn = write_txn(db)?;
    for row in rows {
        txn.insert(&table.name, row);
    }
    Ok(QueryResult {
        affected: count,
        ..Default::default()
    })
}

fn write_txn<V: Vfs>(db: &mut Database<V>) -> DbResult<&mut crate::engine::txn::TxnState> {
    db.current_txn_mut()
        .ok_or_else(|| DbError::Internal("write without transaction".into()))
}

/// Rows an UPDATE or DELETE applies to, found through an index when one fits.
fn target_rows<V: Vfs>(
    db: &mut Database<V>,
    table: &TableSchema,
    schema: &Schema,
    filter: Option<&Expr>,
    params: &[Value],
) -> DbResult<Vec<TableRow>> {
    let Some(filter) = filter else {
        return db.scan_table(&table.name);
    };
    let index = plan_target(&db.catalog, &db.storage, table, Some(filter), params)?;
    let rows = match index {
        Some(i) => {
            let mut prefix = Vec::with_capacity(i.prefix.len());
            for e in &i.prefix {
                prefix.push(eval(db, e, &Schema::new(), &[], &[], params)?);
            }
            db.scan_index(&i.index, &prefix, i.lower.as_ref(), i.upper.as_ref())?
        }
        None => db.scan_table(&table.name)?,
    };
    let filter = bind(filter, schema, &[])?;
    let mut out = Vec::new();
    for row in rows {
        if truth_of(&eval(db, &filter, schema, &row.values, &[], params)?) {
            out.push(row);
        }
    }
    Ok(out)
}

fn update_inner<V: Vfs>(
    db: &mut Database<V>,
    update: &Update,
    params: &[Value],
) -> DbResult<QueryResult> {
    let table = db.table_schema(&update.table)?;
    let schema = table_eval_schema(&table);
    let mut assignments: Vec<(usize, Expr)> = Vec::new();
    for (name, expr) in &update.assignments {
        let idx = table
            .column_index(name)
            .ok_or_else(|| DbError::Runtime(format!("no such column: {}", name)))?;
        if assignments.iter().any(|(i, _)| *i == idx) {
            return Err(DbError::Runtime(format!("column {name} is assigned twice")));
        }
        assignments.push((idx, bind(expr, &schema, &[])?));
    }
    let checker = RowChecker::new(&table)?;
    let rows = target_rows(db, &table, &schema, update.filter.as_ref(), params)?;
    // Compute every new row before buffering any of them: a subquery in the
    // statement must not see half of its own effects.
    let mut changes = Vec::with_capacity(rows.len());
    for row in rows {
        let mut values = row.values.clone();
        for (idx, expr) in &assignments {
            values[*idx] = eval(db, expr, &schema, &row.values, &[], params)?;
        }
        let values = checker.check(db, values)?;
        changes.push((row, values));
    }
    let count = changes.len();
    let txn = write_txn(db)?;
    for (row, values) in changes {
        txn.write(&table.name, &row, Some(values));
    }
    Ok(QueryResult {
        affected: count,
        ..Default::default()
    })
}

fn delete_inner<V: Vfs>(
    db: &mut Database<V>,
    delete: &Delete,
    params: &[Value],
) -> DbResult<QueryResult> {
    let table = db.table_schema(&delete.table)?;
    let schema = table_eval_schema(&table);
    let rows = target_rows(db, &table, &schema, delete.filter.as_ref(), params)?;
    let txn = write_txn(db)?;
    for row in &rows {
        txn.write(&table.name, row, None);
    }
    Ok(QueryResult {
        affected: rows.len(),
        ..Default::default()
    })
}

fn table_eval_schema(table: &TableSchema) -> Schema {
    Schema {
        cols: table
            .columns
            .iter()
            .map(|c| crate::plan::ColMeta {
                table: Some(table.name.clone()),
                name: c.name.clone(),
                ty: Some(c.ty),
            })
            .collect(),
    }
}

/// Column coercion, NOT NULL and CHECK, prepared once per statement.
struct RowChecker<'a> {
    table: &'a TableSchema,
    schema: Schema,
    checks: Vec<(Expr, &'a str)>,
}

impl<'a> RowChecker<'a> {
    fn new(table: &'a TableSchema) -> DbResult<Self> {
        let schema = table_eval_schema(table);
        let mut checks = Vec::new();
        for sql in &table.checks {
            let expr = bind(&parse_expression(sql)?, &schema, &[])?;
            checks.push((expr, sql.as_str()));
        }
        Ok(RowChecker {
            table,
            schema,
            checks,
        })
    }

    fn check<V: Vfs>(&self, db: &mut Database<V>, mut values: Vec<Value>) -> DbResult<Vec<Value>> {
        for (value, col) in values.iter_mut().zip(&self.table.columns) {
            if !value.is_null() {
                *value = col.ty.assign(std::mem::replace(value, Value::Null))?;
            } else if col.not_null {
                return Err(DbError::ConstraintViolation(format!(
                    "column {} may not be NULL",
                    col.name
                )));
            }
        }
        for (expr, sql) in &self.checks {
            let result = eval(db, expr, &self.schema, &values, &[], &[])?;
            if result.truth() == Truth::False {
                return Err(DbError::ConstraintViolation(format!(
                    "CHECK ({sql}) failed"
                )));
            }
        }
        Ok(values)
    }
}

pub(crate) fn commit_transaction<V: Vfs>(db: &mut Database<V>, id: u64) -> DbResult<()> {
    let Some(txn) = db.txns.get(&id) else {
        return Err(DbError::Runtime(format!("no transaction {id}")));
    };
    if txn.is_empty() {
        db.txns.remove(&id);
        return Ok(());
    }
    validate_transaction(db, id)?;
    let Some(txn) = db.txns.get_mut(&id) else {
        return Err(DbError::Internal("transaction disappeared".into()));
    };
    let writes = txn.take_writes();
    let cts = db.storage.take_cts();
    let catalog = &db.catalog;
    let applied = db.storage.commit_apply(cts, |storage| {
        for (name, tw) in &writes {
            let table = catalog
                .table(name)
                .ok_or_else(|| DbError::Corrupted("missing table".into()))?;
            apply_writes(storage, table, cts, tw)?;
        }
        Ok(())
    });
    if let Err(e) = applied {
        if let Some(txn) = db.txns.get_mut(&id) {
            txn.put_writes(writes);
        }
        return Err(e);
    }
    db.txns.remove(&id);
    db.storage.checkpoint_if_needed();
    Ok(())
}

/// Conflict, uniqueness and foreign-key checks for the rows this transaction
/// touched. Untouched rows satisfied their constraints when they were
/// committed, so they are only consulted through the index or a scan.
fn validate_transaction<V: Vfs>(db: &Database<V>, id: u64) -> DbResult<()> {
    let txn = db
        .txns
        .get(&id)
        .ok_or_else(|| DbError::Runtime(format!("no transaction {id}")))?;
    for (name, tw) in txn.all_writes() {
        let heap = Heap::from_meta(table_of(db, name)?.heap_meta);
        for (rid, w) in &tw.stored {
            let rec = heap.read(&db.storage, *rid)?;
            if (rec.xmin, rec.xmax) != w.expect || rec.xmax != 0 {
                return Err(DbError::SerializationFailure);
            }
        }
    }
    for (name, tw) in txn.all_writes() {
        let table = table_of(db, name)?;
        for idx in table.indexes.iter().filter(|i| i.unique) {
            check_unique(db, table, idx, tw)?;
        }
    }
    for (name, tw) in txn.all_writes() {
        check_references(db, table_of(db, name)?, tw)?;
    }
    check_referenced(db, txn.all_writes())
}

fn table_of<'a, V: Vfs>(db: &'a Database<V>, name: &str) -> DbResult<&'a TableSchema> {
    db.catalog
        .table(name)
        .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))
}

fn check_unique<V: Vfs>(
    db: &Database<V>,
    table: &TableSchema,
    idx: &IndexSchema,
    tw: &TableWrites,
) -> DbResult<()> {
    let duplicate = || {
        Err(DbError::DuplicateKey(format!(
            "unique index {} on {} has a duplicate",
            idx.name, table.name
        )))
    };
    let heap = Heap::from_meta(table.heap_meta);
    let tree = BTree::from_meta(idx.meta_page);
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for values in tw.new_rows() {
        let key = column_values(table, &idx.columns, values)?;
        if key.iter().any(Value::is_null) {
            continue;
        }
        if !seen.insert(hash_row(&key)) {
            return duplicate();
        }
        let mut rids = Vec::new();
        tree.scan_from(&db.storage, &key, None, None, |payload| {
            rids.extend(rid_of(payload));
            Ok(())
        })?;
        for rid in rids {
            if tw.stored.contains_key(&rid) {
                continue;
            }
            if heap.read(&db.storage, rid)?.xmax == 0 {
                return duplicate();
            }
        }
    }
    Ok(())
}

fn rid_of(payload: &[u8]) -> Option<Rid> {
    Rid::from_i64(i64::from_le_bytes(payload.try_into().ok()?))
}

/// Every foreign key in a new or changed child row must have a parent.
fn check_references<V: Vfs>(
    db: &Database<V>,
    table: &TableSchema,
    tw: &TableWrites,
) -> DbResult<()> {
    for fk in &table.foreign_keys {
        let mut wanted: HashMap<Vec<u8>, Vec<Value>> = HashMap::new();
        for values in tw.new_rows() {
            let key = column_values(table, &fk.columns, values)?;
            if !key.iter().any(Value::is_null) {
                wanted.insert(hash_row(&key), key);
            }
        }
        let parent = table_of(db, &fk.ref_table)?;
        let found = present_keys(db, parent, &fk.ref_columns, &wanted)?;
        if found.len() != wanted.len() {
            return Err(DbError::ConstraintViolation(format!(
                "foreign key on {} does not reference {}",
                table.name, fk.ref_table
            )));
        }
    }
    Ok(())
}

/// No child row may still refer to a key that a delete or update removed.
fn check_referenced<V: Vfs>(
    db: &Database<V>,
    writes: &BTreeMap<String, TableWrites>,
) -> DbResult<()> {
    for child in db.catalog.tables.values() {
        for fk in &child.foreign_keys {
            let Some(tw) = writes.get(&fk.ref_table).filter(|w| !w.stored.is_empty()) else {
                continue;
            };
            let parent = table_of(db, &fk.ref_table)?;
            let heap = Heap::from_meta(parent.heap_meta);
            let mut gone: HashMap<Vec<u8>, Vec<Value>> = HashMap::new();
            for rid in tw.stored.keys() {
                let old = decode_row(&heap.read(&db.storage, *rid)?.data)?;
                let key = column_values(parent, &fk.ref_columns, &old)?;
                if !key.iter().any(Value::is_null) {
                    gone.insert(hash_row(&key), key);
                }
            }
            for kept in present_keys(db, parent, &fk.ref_columns, &gone)? {
                gone.remove(&kept);
            }
            if !present_keys(db, child, &fk.columns, &gone)?.is_empty() {
                return Err(DbError::ConstraintViolation(format!(
                    "foreign key on {} does not reference {}",
                    child.name, fk.ref_table
                )));
            }
        }
    }
    Ok(())
}

/// Which of `wanted` occur in `columns` of the table as it would be after this
/// commit. Uses an index for a few keys and one scan for many.
fn present_keys<V: Vfs>(
    db: &Database<V>,
    table: &TableSchema,
    columns: &[String],
    wanted: &HashMap<Vec<u8>, Vec<Value>>,
) -> DbResult<HashSet<Vec<u8>>> {
    let mut found = HashSet::new();
    if wanted.is_empty() {
        return Ok(found);
    }
    let index = table.indexes.iter().find(|i| {
        i.columns.len() >= columns.len()
            && columns
                .iter()
                .zip(&i.columns)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    });
    let rows = Heap::from_meta(table.heap_meta).count(&db.storage)? as usize;
    let pending = db
        .current_txn()
        .and_then(|t| t.writes(&table.name))
        .map_or(0, |w| w.stored.len() + w.inserts.len());
    // An index probe also walks this transaction's own writes to the table.
    if let Some(idx) = index.filter(|_| wanted.len() * (4 + pending) < rows + pending + 64) {
        let latest = db.storage.durable_cts();
        for (hash, key) in wanted {
            if !db
                .scan_index_at(&idx.name, key, None, None, latest)?
                .is_empty()
            {
                found.insert(hash.clone());
            }
        }
        return Ok(found);
    }
    for row in db.scan_table_latest(&table.name)? {
        let key = column_values(table, columns, &row.values)?;
        if key.iter().any(Value::is_null) {
            continue;
        }
        let hash = hash_row(&key);
        if wanted.contains_key(&hash) {
            found.insert(hash);
        }
    }
    Ok(found)
}

fn apply_writes<V: Vfs>(
    storage: &Storage<V>,
    table: &TableSchema,
    cts: u64,
    tw: &TableWrites,
) -> DbResult<()> {
    let heap = Heap::from_meta(table.heap_meta);
    for (rid, w) in &tw.stored {
        heap.set_xmax(storage, *rid, cts)?;
        if let Some(values) = &w.values {
            physical_insert(storage, table, cts, values)?;
        }
    }
    for values in tw.inserts.values() {
        physical_insert(storage, table, cts, values)?;
    }
    Ok(())
}

fn physical_insert<V: Vfs>(
    storage: &Storage<V>,
    table: &TableSchema,
    cts: u64,
    values: &[Value],
) -> DbResult<Rid> {
    let heap = Heap::from_meta(table.heap_meta);
    let rid = heap.insert(storage, cts, 0, &encode_row(values))?;
    for idx in &table.indexes {
        let key = index_entry(table, &idx.columns, values, rid)?;
        BTree::from_meta(idx.meta_page).insert(storage, key, &rid.to_i64().to_le_bytes())?;
    }
    Ok(rid)
}

pub(crate) fn column_values(
    table: &TableSchema,
    columns: &[String],
    values: &[Value],
) -> DbResult<Vec<Value>> {
    columns
        .iter()
        .map(|c| {
            table
                .column_index(c)
                .and_then(|i| values.get(i).cloned())
                .ok_or_else(|| DbError::Corrupted(format!("no column {c} in {}", table.name)))
        })
        .collect()
}

/// Index key of a row version: the column values, NULLs included, then the
/// row id, which keeps versions of one logical row apart.
pub(crate) fn index_entry(
    table: &TableSchema,
    columns: &[String],
    values: &[Value],
    rid: Rid,
) -> DbResult<Vec<Value>> {
    let mut key = column_values(table, columns, values)?;
    key.push(Value::Integer(rid.to_i64()));
    Ok(key)
}

pub fn vacuum<V: Vfs>(db: &mut Database<V>) -> DbResult<usize> {
    let oldest = db
        .txns
        .values()
        .map(|t| t.snapshot)
        .min()
        .unwrap_or_else(|| db.storage.durable_cts());
    let mut dead = Vec::new();
    for table in db.catalog.tables.values() {
        let heap = Heap::from_meta(table.heap_meta);
        heap.for_each(&db.storage, |rid, (_, xmax), data| {
            if xmax != 0 && xmax <= oldest {
                dead.push((table, rid, decode_row(data)?));
            }
            Ok(())
        })?;
    }
    if dead.is_empty() {
        return Ok(0);
    }
    let cts = db.storage.take_cts();
    db.storage.commit_apply(cts, |storage| {
        for (table, rid, values) in &dead {
            for idx in &table.indexes {
                let key = index_entry(table, &idx.columns, values, *rid)?;
                BTree::from_meta(idx.meta_page).delete(storage, &key)?;
            }
            Heap::from_meta(table.heap_meta).vacuum_row(storage, *rid)?;
        }
        Ok(())
    })?;
    Ok(dead.len())
}
