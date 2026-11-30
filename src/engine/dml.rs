use crate::catalog::{Catalog, IndexSchema, TableSchema};
use crate::engine::txn::{RowRef, WriteOp};
use crate::engine::{Database, QueryResult};
use crate::error::{DbError, DbResult};
use crate::exec::eval::eval;
use crate::plan::Schema;
use crate::sql::ast::{Delete, Insert, InsertSource, Update};
use crate::sql::parser::parse_expression;
use crate::storage::btree::BTree;
use crate::storage::heap::{Heap, Rid};
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::{decode_row, encode_row, hash_row, truth_of, Value};

use std::collections::HashSet;

pub fn insert<V: Vfs>(
    db: &mut Database<V>,
    insert: &Insert,
    params: &[Value],
) -> DbResult<QueryResult> {
    let (implicit, savepoint) = begin_write(db);
    let result = insert_inner(db, insert, params);
    finish(db, implicit, savepoint, result)
}

pub fn update<V: Vfs>(
    db: &mut Database<V>,
    update: &Update,
    params: &[Value],
) -> DbResult<QueryResult> {
    let (implicit, savepoint) = begin_write(db);
    let result = update_inner(db, update, params);
    finish(db, implicit, savepoint, result)
}

pub fn delete<V: Vfs>(
    db: &mut Database<V>,
    delete: &Delete,
    params: &[Value],
) -> DbResult<QueryResult> {
    let (implicit, savepoint) = begin_write(db);
    let result = delete_inner(db, delete, params);
    finish(db, implicit, savepoint, result)
}

fn begin_write<V: Vfs>(db: &mut Database<V>) -> (Option<u64>, Option<(usize, i64)>) {
    if let Some(id) = db.active_txn {
        let sp = db.txns.get(&id).map(|t| t.savepoint());
        (None, sp)
    } else {
        let id = db.new_txn(false);
        db.active_txn = Some(id);
        (Some(id), None)
    }
}

fn finish<V: Vfs>(
    db: &mut Database<V>,
    implicit: Option<u64>,
    savepoint: Option<(usize, i64)>,
    result: DbResult<QueryResult>,
) -> DbResult<QueryResult> {
    match result {
        Ok(q) => {
            if let Some(id) = implicit {
                if let Err(e) = db.commit_transaction(id) {
                    let _ = db.rollback_transaction(id);
                    return Err(e);
                }
            }
            Ok(q)
        }
        Err(e) => {
            if let Some(id) = implicit {
                let _ = db.rollback_transaction(id);
            } else if let Some(sp) = savepoint {
                if let Some(txn) = db.current_txn_mut() {
                    txn.restore(sp);
                }
            }
            Err(e)
        }
    }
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

    let schema = table_eval_schema(&table);
    let mut provided = vec![false; table.columns.len()];
    for t in &targets {
        provided[*t] = true;
    }
    let mut count = 0;
    for source in source_rows {
        let mut row = vec![Value::Null; table.columns.len()];
        for (slot, value) in targets.iter().zip(source.into_iter()) {
            row[*slot] = value;
        }
        for (i, col) in table.columns.iter().enumerate() {
            if !provided[i] {
                if let Some(default) = &col.default_sql {
                    let expr = parse_expression(default)?;
                    row[i] = eval(db, &expr, &Schema::new(), &[], &[], params)?;
                }
            }
        }
        let row = validate_row(db, &table, row, &schema)?;
        let txn = db
            .current_txn_mut()
            .ok_or_else(|| DbError::Internal("write without transaction".into()))?;
        txn.insert(&table.name, row);
        count += 1;
    }
    Ok(QueryResult {
        affected: count,
        ..Default::default()
    })
}

fn update_inner<V: Vfs>(
    db: &mut Database<V>,
    update: &Update,
    params: &[Value],
) -> DbResult<QueryResult> {
    let table = db.table_schema(&update.table)?;
    let schema = table_eval_schema(&table);
    let mut assignments = Vec::new();
    for (name, expr) in &update.assignments {
        let idx = table
            .column_index(name)
            .ok_or_else(|| DbError::Runtime(format!("no such column: {}", name)))?;
        assignments.push((idx, expr.clone()));
    }
    let rows = db.scan_table(&table.name)?;
    let mut count = 0;
    for row in rows {
        if let Some(filter) = &update.filter {
            if !truth_of(&eval(db, filter, &schema, &row.values, &[], params)?) {
                continue;
            }
        }
        let mut values = row.values.clone();
        for (idx, expr) in &assignments {
            let v = eval(db, expr, &schema, &row.values, &[], params)?;
            values[*idx] = v;
        }
        let values = validate_row(db, &table, values, &schema)?;
        match row.reference {
            RowRef::Stored(rid) => {
                let rec = db.heap_of(&table.name)?.read(&db.storage, rid)?;
                let txn = db
                    .current_txn_mut()
                    .ok_or_else(|| DbError::Internal("write without transaction".into()))?;
                txn.update_stored(&table.name, rid, rec.xmin, rec.xmax, values)?;
            }
            RowRef::Local(id) => {
                let txn = db
                    .current_txn_mut()
                    .ok_or_else(|| DbError::Internal("write without transaction".into()))?;
                txn.update_local(id, values)?;
            }
        }
        count += 1;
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
    let rows = db.scan_table(&table.name)?;
    let mut count = 0;
    for row in rows {
        if let Some(filter) = &delete.filter {
            if !truth_of(&eval(db, filter, &schema, &row.values, &[], params)?) {
                continue;
            }
        }
        match row.reference {
            RowRef::Stored(rid) => {
                let rec = db.heap_of(&table.name)?.read(&db.storage, rid)?;
                let txn = db
                    .current_txn_mut()
                    .ok_or_else(|| DbError::Internal("write without transaction".into()))?;
                txn.delete_stored(&table.name, rid, rec.xmin, rec.xmax);
            }
            RowRef::Local(id) => {
                let txn = db
                    .current_txn_mut()
                    .ok_or_else(|| DbError::Internal("write without transaction".into()))?;
                txn.delete_local(id);
            }
        }
        count += 1;
    }
    Ok(QueryResult {
        affected: count,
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

fn validate_row<V: Vfs>(
    db: &mut Database<V>,
    table: &TableSchema,
    mut values: Vec<Value>,
    schema: &Schema,
) -> DbResult<Vec<Value>> {
    if values.len() != table.columns.len() {
        return Err(DbError::Runtime(format!(
            "row has {} values, expected {}",
            values.len(),
            table.columns.len()
        )));
    }
    for (i, col) in table.columns.iter().enumerate() {
        if values[i].is_null() {
            if col.not_null {
                return Err(DbError::ConstraintViolation(format!(
                    "column {} may not be NULL",
                    col.name
                )));
            }
        } else {
            values[i] = crate::exec::eval::cast_to_column(values[i].clone(), col.ty)?;
        }
    }
    for idx in &table.indexes {
        if idx.primary {
            for c in &idx.columns {
                let i = table.column_index(c).unwrap_or(0);
                if values[i].is_null() {
                    return Err(DbError::ConstraintViolation(format!(
                        "primary key column {c} may not be NULL"
                    )));
                }
            }
        }
    }
    for check in &table.checks {
        let expr = parse_expression(check)?;
        let result = eval(db, &expr, schema, &values, &[], &[])?;
        if result.truth() == crate::types::Truth::False {
            return Err(DbError::ConstraintViolation(format!(
                "CHECK ({check}) failed"
            )));
        }
    }
    Ok(values)
}

pub(crate) fn commit_transaction<V: Vfs>(db: &mut Database<V>, id: u64) -> DbResult<()> {
    let Some(txn) = db.txns.get(&id) else {
        return Err(DbError::Runtime(format!("no transaction {id}")));
    };
    if txn.writes.is_empty() {
        db.txns.remove(&id);
        return Ok(());
    }
    validate_transaction(db, id)?;
    let writes = db
        .txns
        .get(&id)
        .map(|t| t.writes.clone())
        .unwrap_or_default();
    let catalog = db.catalog.clone();
    let cts = db.storage.take_cts();
    db.storage
        .commit_apply(cts, |storage| apply_writes(storage, &catalog, cts, &writes))?;
    db.txns.remove(&id);
    db.storage.maybe_checkpoint()?;
    Ok(())
}

fn validate_transaction<V: Vfs>(db: &Database<V>, id: u64) -> DbResult<()> {
    let txn = db
        .txns
        .get(&id)
        .ok_or_else(|| DbError::Runtime(format!("no transaction {id}")))?;
    for op in &txn.writes {
        if let WriteOp::Update {
            table,
            rid,
            expect_xmin,
            expect_xmax,
            ..
        }
        | WriteOp::Delete {
            table,
            rid,
            expect_xmin,
            expect_xmax,
            ..
        } = op
        {
            let heap = db.heap_of(table)?;
            let rec = heap.read(&db.storage, *rid)?;
            if rec.xmin != *expect_xmin || rec.xmax != *expect_xmax || rec.xmax != 0 {
                return Err(DbError::SerializationFailure);
            }
        }
    }

    for table in db.catalog.tables.values() {
        let rows = db.scan_table_latest(&table.name)?;
        for idx in &table.indexes {
            if !idx.unique {
                continue;
            }
            let mut seen: HashSet<Vec<u8>> = HashSet::new();
            for row in &rows {
                let Some(key) = index_key(table, idx, &row.values) else {
                    continue;
                };
                if !seen.insert(hash_row(&key)) {
                    return Err(DbError::DuplicateKey(format!(
                        "unique index {} on {} has a duplicate",
                        idx.name, table.name
                    )));
                }
            }
        }
    }

    for table in db.catalog.tables.values() {
        if table.foreign_keys.is_empty() {
            continue;
        }
        let children = db.scan_table_latest(&table.name)?;
        for fk in &table.foreign_keys {
            let parent = db
                .catalog
                .table(&fk.ref_table)
                .ok_or_else(|| DbError::Corrupted("missing referenced table".into()))?;
            let parents = db.scan_table_latest(&parent.name)?;
            let mut parent_keys = HashSet::new();
            for p in &parents {
                let mut key = Vec::new();
                let mut ok = true;
                for c in &fk.ref_columns {
                    let i = parent
                        .column_index(c)
                        .ok_or_else(|| DbError::Corrupted("missing referenced column".into()))?;
                    if p.values[i].is_null() {
                        ok = false;
                        break;
                    }
                    key.push(p.values[i].clone());
                }
                if ok {
                    parent_keys.insert(hash_row(&key));
                }
            }
            for c in &children {
                let mut key = Vec::new();
                let mut ok = true;
                for col in &fk.columns {
                    let i = table
                        .column_index(col)
                        .ok_or_else(|| DbError::Runtime("missing FK column".into()))?;
                    if c.values[i].is_null() {
                        ok = false;
                        break;
                    }
                    key.push(c.values[i].clone());
                }
                if ok && !parent_keys.contains(&hash_row(&key)) {
                    return Err(DbError::ConstraintViolation(format!(
                        "foreign key on {} does not reference {}",
                        table.name, fk.ref_table
                    )));
                }
            }
        }
    }
    Ok(())
}

fn apply_writes<V: Vfs>(
    storage: &Storage<V>,
    catalog: &Catalog,
    cts: u64,
    writes: &[WriteOp],
) -> DbResult<()> {
    for op in writes {
        match op {
            WriteOp::Insert { table, values, .. } => {
                let schema = catalog
                    .table(table)
                    .ok_or_else(|| DbError::Corrupted("missing table".into()))?;
                physical_insert(storage, schema, cts, values)?;
            }
            WriteOp::Update {
                table,
                rid,
                expect_xmin,
                expect_xmax,
                values,
            } => {
                let schema = catalog
                    .table(table)
                    .ok_or_else(|| DbError::Corrupted("missing table".into()))?;
                let heap = Heap::from_meta(schema.heap_meta);
                let rec = heap.read(storage, *rid)?;
                if rec.xmin != *expect_xmin || rec.xmax != *expect_xmax || rec.xmax != 0 {
                    return Err(DbError::SerializationFailure);
                }
                heap.set_xmax(storage, *rid, cts)?;
                physical_insert(storage, schema, cts, values)?;
            }
            WriteOp::Delete {
                table,
                rid,
                expect_xmin,
                expect_xmax,
            } => {
                let schema = catalog
                    .table(table)
                    .ok_or_else(|| DbError::Corrupted("missing table".into()))?;
                let heap = Heap::from_meta(schema.heap_meta);
                let rec = heap.read(storage, *rid)?;
                if rec.xmin != *expect_xmin || rec.xmax != *expect_xmax || rec.xmax != 0 {
                    return Err(DbError::SerializationFailure);
                }
                heap.set_xmax(storage, *rid, cts)?;
            }
        }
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
    let data = encode_row(values);
    let rid = heap.insert(storage, cts, 0, &data)?;
    for idx in &table.indexes {
        if let Some(mut key) = index_key(table, idx, values) {
            key.push(Value::Integer(rid.to_i64()));
            let payload = rid.to_i64().to_le_bytes().to_vec();
            BTree::from_meta(idx.meta_page).insert(storage, key, &payload)?;
        }
    }
    Ok(rid)
}

fn index_key(table: &TableSchema, idx: &IndexSchema, values: &[Value]) -> Option<Vec<Value>> {
    let mut key = Vec::with_capacity(idx.columns.len() + 1);
    for c in &idx.columns {
        let i = table.column_index(c)?;
        if values[i].is_null() {
            return None;
        }
        key.push(values[i].clone());
    }
    Some(key)
}

pub fn vacuum<V: Vfs>(db: &mut Database<V>) -> DbResult<usize> {
    let oldest = db
        .txns
        .values()
        .map(|t| t.snapshot)
        .min()
        .unwrap_or_else(|| db.storage.durable_cts());
    let cts = db.storage.take_cts();
    let catalog = db.catalog.clone();
    let mut removed = 0usize;
    db.storage.commit_apply(cts, |storage| {
        for table in catalog.tables.values() {
            let heap = Heap::from_meta(table.heap_meta);
            let records = heap.scan(storage)?;
            for rec in records {
                if rec.xmax == 0 || rec.xmax > oldest {
                    continue;
                }
                let values = decode_row(&rec.data)?;
                for idx in &table.indexes {
                    if let Some(mut key) = index_key(table, idx, &values) {
                        key.push(Value::Integer(rec.rid.to_i64()));
                        BTree::from_meta(idx.meta_page).delete(storage, &key)?;
                    }
                }
                heap.vacuum_row(storage, rec.rid)?;
                removed += 1;
            }
        }
        Ok(())
    })?;
    Ok(removed)
}
