use crate::catalog::{Catalog, ColumnSchema, ColumnStats, ForeignKey, IndexSchema, TableSchema};
use crate::engine::dml::{column_values, index_entry};
use crate::engine::txn::{RowRef, TableRow};
use crate::engine::{Database, QueryResult};
use crate::error::{DbError, DbResult};
use crate::plan::bind::bind;
use crate::plan::planner::contains_subquery;
use crate::plan::{ColMeta, Schema};
use crate::sql::ast::{ColumnConstraint, CreateIndex, CreateTable, RefSpec, TableConstraint};
use crate::sql::parser::{count_parameters, parse_expression};
use crate::storage::btree::BTree;
use crate::storage::heap::Heap;
use crate::storage::page::PageId;
use crate::storage::store::{Storage, VERSION};
use crate::storage::vfs::Vfs;
use crate::types::{hash_row, Value};

use std::collections::HashSet;

pub fn create_table<V: Vfs>(db: &mut Database<V>, create: &CreateTable) -> DbResult<QueryResult> {
    ensure_not_in_txn(db)?;
    let name = create.name.to_ascii_lowercase();
    if db.catalog.table(&name).is_some() {
        if create.if_not_exists {
            return Ok(QueryResult::ok(format!("table {name} already exists")));
        }
        return Err(DbError::Runtime(format!("table {name} already exists")));
    }
    if create.columns.is_empty() {
        return Err(DbError::Runtime(
            "CREATE TABLE needs at least one column".into(),
        ));
    }
    let mut columns = Vec::new();
    let mut seen = HashSet::new();
    for c in &create.columns {
        if !seen.insert(c.name.to_ascii_lowercase()) {
            return Err(DbError::Runtime(format!("duplicate column {}", c.name)));
        }
        columns.push(ColumnSchema {
            name: c.name.clone(),
            ty: c.ty,
            not_null: false,
            default_sql: None,
        });
    }
    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    let mut primary: Option<Vec<String>> = None;
    let mut uniques: Vec<Vec<String>> = Vec::new();

    for (i, c) in create.columns.iter().enumerate() {
        for con in &c.constraints {
            match con {
                ColumnConstraint::NotNull => columns[i].not_null = true,
                ColumnConstraint::Null => {}
                ColumnConstraint::PrimaryKey => {
                    if primary.is_some() {
                        return Err(DbError::Runtime(
                            "table has more than one PRIMARY KEY".into(),
                        ));
                    }
                    primary = Some(vec![c.name.clone()]);
                    columns[i].not_null = true;
                }
                ColumnConstraint::Unique => uniques.push(vec![c.name.clone()]),
                ColumnConstraint::Default(e) => {
                    columns[i].default_sql = Some(e.to_string());
                }
                ColumnConstraint::Check(e) => checks.push(e.to_string()),
                ColumnConstraint::References(r) => foreign_keys.push(ForeignKey {
                    columns: vec![c.name.clone()],
                    ref_table: r.table.to_ascii_lowercase(),
                    ref_columns: r.columns.clone(),
                }),
            }
        }
    }
    for con in &create.constraints {
        match con {
            TableConstraint::PrimaryKey(cols) => {
                if primary.is_some() {
                    return Err(DbError::Runtime(
                        "table has more than one PRIMARY KEY".into(),
                    ));
                }
                if cols.is_empty() {
                    return Err(DbError::Runtime("PRIMARY KEY needs columns".into()));
                }
                primary = Some(cols.clone());
            }
            TableConstraint::Unique(cols) => {
                if cols.is_empty() {
                    return Err(DbError::Runtime("UNIQUE needs columns".into()));
                }
                uniques.push(cols.clone());
            }
            TableConstraint::Check(e) => checks.push(e.to_string()),
            TableConstraint::ForeignKey { columns, reference } => foreign_keys.push(ForeignKey {
                columns: columns.clone(),
                ref_table: reference.table.to_ascii_lowercase(),
                ref_columns: reference.columns.clone(),
            }),
        }
    }

    reject_unsupported(&checks, &columns, &name)?;
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    if let Some(pk) = &primary {
        for c in pk {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(c)) {
                return Err(DbError::Runtime(format!(
                    "PRIMARY KEY column {c} does not exist"
                )));
            }
            if let Some(i) = columns.iter().position(|x| x.name.eq_ignore_ascii_case(c)) {
                columns[i].not_null = true;
            }
        }
    }
    for u in &uniques {
        for c in u {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(c)) {
                return Err(DbError::Runtime(format!(
                    "UNIQUE column {c} does not exist"
                )));
            }
        }
    }
    for fk in &mut foreign_keys {
        for c in &fk.columns {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(c)) {
                return Err(DbError::Runtime(format!(
                    "FOREIGN KEY column {c} does not exist"
                )));
            }
        }
        let (ref_names, ref_pk) = if fk.ref_table == name {
            (names.clone(), primary.clone().unwrap_or_default())
        } else {
            let parent = db
                .catalog
                .table(&fk.ref_table)
                .ok_or_else(|| DbError::Runtime(format!("no such table: {}", fk.ref_table)))?;
            let pk = parent
                .indexes
                .iter()
                .find(|i| i.primary)
                .map(|i| i.columns.clone())
                .unwrap_or_default();
            (parent.columns.iter().map(|c| c.name.clone()).collect(), pk)
        };
        if fk.ref_columns.is_empty() {
            fk.ref_columns = ref_pk;
        }
        if fk.ref_columns.is_empty() {
            return Err(DbError::Runtime(
                "REFERENCES needs a column list or a primary key on the target".into(),
            ));
        }
        if fk.columns.len() != fk.ref_columns.len() {
            return Err(DbError::Runtime(
                "FOREIGN KEY column counts do not match".into(),
            ));
        }
        for c in &fk.ref_columns {
            if !ref_names.iter().any(|n| n.eq_ignore_ascii_case(c)) {
                return Err(DbError::Runtime(format!(
                    "referenced column {c} does not exist"
                )));
            }
        }
    }

    let mut indexes = Vec::new();
    let mut used_names = HashSet::new();
    if let Some(pk) = primary {
        let idx_name = unique_name(&db.catalog, &used_names, &format!("{name}_pkey"));
        used_names.insert(idx_name.clone());
        indexes.push(IndexSchema {
            name: idx_name,
            table: name.clone(),
            columns: pk,
            unique: true,
            primary: true,
            meta_page: PageId(0),
        });
    }
    for u in uniques {
        let idx_name = unique_name(
            &db.catalog,
            &used_names,
            &format!("{name}_key_{}", indexes.len()),
        );
        used_names.insert(idx_name.clone());
        indexes.push(IndexSchema {
            name: idx_name,
            table: name.clone(),
            columns: u,
            unique: true,
            primary: false,
            meta_page: PageId(0),
        });
    }

    let mut table = TableSchema {
        name: name.clone(),
        heap_meta: PageId(0),
        columns,
        indexes,
        checks,
        foreign_keys,
    };
    let mut new_catalog = db.catalog.clone();
    new_catalog.tables.insert(name.clone(), table.clone());
    let cts = db.storage.take_cts();
    db.storage.commit_apply(cts, |storage| {
        let heap = Heap::create(storage)?;
        table.heap_meta = heap.meta_page;
        for idx in &mut table.indexes {
            let bt = BTree::create(storage)?;
            idx.meta_page = bt.meta_page;
        }
        new_catalog.tables.insert(name.clone(), table.clone());
        new_catalog.persist(storage, cts)
    })?;
    db.catalog = new_catalog;
    db.storage.checkpoint_if_needed();
    Ok(QueryResult::ok(format!("CREATE TABLE {name}")))
}

/// CHECK and DEFAULT are evaluated a row at a time with no query around them.
fn reject_unsupported(checks: &[String], columns: &[ColumnSchema], table: &str) -> DbResult<()> {
    let schema = Schema {
        cols: columns
            .iter()
            .map(|c| ColMeta {
                table: Some(table.to_string()),
                name: c.name.clone(),
                ty: Some(c.ty),
            })
            .collect(),
    };
    for (sql, what) in checks.iter().map(|c| (c, "CHECK")).chain(
        columns
            .iter()
            .filter_map(|c| c.default_sql.as_ref())
            .map(|d| (d, "DEFAULT")),
    ) {
        let expr = parse_expression(sql)?;
        if contains_subquery(&expr) || count_parameters(sql)? > 0 {
            return Err(DbError::Runtime(format!(
                "{what} may not contain a subquery or a parameter"
            )));
        }
        let scope = if what == "CHECK" {
            schema.clone()
        } else {
            Schema::new()
        };
        bind(&expr, &scope, &[])?;
    }
    Ok(())
}

fn unique_name(catalog: &Catalog, used: &HashSet<String>, base: &str) -> String {
    if catalog.index(base).is_none() && !used.contains(base) {
        return base.to_string();
    }
    for i in 2..10000 {
        let candidate = format!("{base}_{i}");
        if catalog.index(&candidate).is_none() && !used.contains(&candidate) {
            return candidate;
        }
    }
    base.to_string()
}

pub fn create_index<V: Vfs>(db: &mut Database<V>, create: &CreateIndex) -> DbResult<QueryResult> {
    ensure_not_in_txn(db)?;
    let name = create.name.to_ascii_lowercase();
    if db.catalog.index(&name).is_some() {
        if create.if_not_exists {
            return Ok(QueryResult::ok(format!("index {name} already exists")));
        }
        return Err(DbError::Runtime(format!("index {name} already exists")));
    }
    let mut table = db.table_schema(&create.table)?;
    if create.columns.is_empty() {
        return Err(DbError::Runtime("CREATE INDEX needs columns".into()));
    }
    let mut seen = HashSet::new();
    for c in &create.columns {
        if table.column_index(c).is_none() {
            return Err(DbError::Runtime(format!("no such column: {c}")));
        }
        if !seen.insert(c.to_ascii_lowercase()) {
            return Err(DbError::Runtime(format!("duplicate index column: {c}")));
        }
    }
    let rows = db.scan_table(&table.name)?;
    if create.unique {
        let mut keys = HashSet::new();
        for row in &rows {
            let key = column_values(&table, &create.columns, &row.values)?;
            if !key.iter().any(Value::is_null) && !keys.insert(hash_row(&key)) {
                return Err(DbError::DuplicateKey(format!(
                    "existing rows violate unique index {name}"
                )));
            }
        }
    }
    let idx = IndexSchema {
        name: name.clone(),
        table: table.name.clone(),
        columns: create.columns.clone(),
        unique: create.unique,
        primary: false,
        meta_page: PageId(0),
    };
    table.indexes.push(idx.clone());
    let mut new_catalog = db.catalog.clone();
    new_catalog.tables.insert(table.name.clone(), table.clone());
    let cts = db.storage.take_cts();
    db.storage.commit_apply(cts, |storage| {
        let meta = build_index(storage, &table, &create.columns, &rows)?;
        if let Some(t) = new_catalog.tables.get_mut(&table.name) {
            for i in &mut t.indexes {
                if i.name == name {
                    i.meta_page = meta;
                }
            }
        }
        new_catalog.persist(storage, cts)
    })?;
    db.catalog = new_catalog;
    db.storage.checkpoint_if_needed();
    Ok(QueryResult::ok(format!("CREATE INDEX {name}")))
}

fn build_index<V: Vfs>(
    storage: &Storage<V>,
    table: &TableSchema,
    columns: &[String],
    rows: &[TableRow],
) -> DbResult<PageId> {
    let tree = BTree::create(storage)?;
    for row in rows {
        if let RowRef::Stored(rid) = row.reference {
            let key = index_entry(table, columns, &row.values, rid)?;
            tree.insert(storage, key, &rid.to_i64().to_le_bytes())?;
        }
    }
    Ok(tree.meta_page)
}

/// Bring a version 1 file up to date. Those files have no index entries for
/// rows with a NULL key column, so every index is rebuilt.
pub fn upgrade<V: Vfs>(db: &mut Database<V>) -> DbResult<()> {
    // Version 1 kept the commit timestamp only in the log, which may be gone.
    let mut newest = 0;
    for table in db.catalog.tables.values() {
        Heap::from_meta(table.heap_meta).for_each(&db.storage, |_, (xmin, xmax), _| {
            newest = newest.max(xmin).max(xmax);
            Ok(())
        })?;
    }
    db.storage.raise_cts(newest);
    let mut new_catalog = db.catalog.clone();
    let mut rows = Vec::new();
    for name in db.catalog.tables.keys() {
        rows.push((name.clone(), db.scan_table(name)?));
    }
    let cts = db.storage.take_cts();
    db.storage.commit_apply(cts, |storage| {
        for (name, rows) in &rows {
            let Some(table) = new_catalog.tables.get_mut(name) else {
                continue;
            };
            let snapshot = table.clone();
            for idx in &mut table.indexes {
                idx.meta_page = build_index(storage, &snapshot, &idx.columns, rows)?;
            }
        }
        new_catalog.persist(storage, cts)?;
        storage.set_version(VERSION);
        Ok(())
    })?;
    db.catalog = new_catalog;
    Ok(())
}

pub fn drop_table<V: Vfs>(
    db: &mut Database<V>,
    name: &str,
    if_exists: bool,
) -> DbResult<QueryResult> {
    ensure_not_in_txn(db)?;
    let key = name.to_ascii_lowercase();
    if db.catalog.table(&key).is_none() {
        if if_exists {
            return Ok(QueryResult::ok(format!("table {name} does not exist")));
        }
        return Err(DbError::Runtime(format!("no such table: {name}")));
    }
    for t in db.catalog.tables.values() {
        if t.name == key {
            continue;
        }
        for fk in &t.foreign_keys {
            if fk.ref_table == key {
                return Err(DbError::ConstraintViolation(format!(
                    "table {} references {key}",
                    t.name
                )));
            }
        }
    }
    let mut new_catalog = db.catalog.clone();
    new_catalog.tables.remove(&key);
    new_catalog.stats.retain(|(t, _), _| t != &key);
    let cts = db.storage.take_cts();
    db.storage
        .commit_apply(cts, |storage| new_catalog.persist(storage, cts))?;
    db.catalog = new_catalog;
    db.storage.checkpoint_if_needed();
    Ok(QueryResult::ok(format!("DROP TABLE {name}")))
}

pub fn drop_index<V: Vfs>(
    db: &mut Database<V>,
    name: &str,
    if_exists: bool,
) -> DbResult<QueryResult> {
    ensure_not_in_txn(db)?;
    let key = name.to_ascii_lowercase();
    let Some(idx) = db.catalog.index(&key).cloned() else {
        if if_exists {
            return Ok(QueryResult::ok(format!("index {name} does not exist")));
        }
        return Err(DbError::Runtime(format!("no such index: {name}")));
    };
    if idx.primary {
        return Err(DbError::Runtime(
            "cannot drop the index backing a PRIMARY KEY".into(),
        ));
    }
    let mut new_catalog = db.catalog.clone();
    new_catalog.remove_index(&key);
    let cts = db.storage.take_cts();
    db.storage
        .commit_apply(cts, |storage| new_catalog.persist(storage, cts))?;
    db.catalog = new_catalog;
    db.storage.checkpoint_if_needed();
    Ok(QueryResult::ok(format!("DROP INDEX {name}")))
}

pub fn analyze<V: Vfs>(db: &mut Database<V>, table: Option<&str>) -> DbResult<QueryResult> {
    ensure_not_in_txn(db)?;
    let tables: Vec<String> = match table {
        Some(t) => vec![db.table_schema(t)?.name],
        None => db.catalog.tables.keys().cloned().collect(),
    };
    let mut new_catalog = db.catalog.clone();
    for tname in &tables {
        let table = db.table_schema(tname)?;
        new_catalog.stats.retain(|(t, _), _| t != tname);
        let rows = db.scan_table(tname)?;
        for (i, col) in table.columns.iter().enumerate() {
            let mut vals = Vec::new();
            let mut nulls = 0u64;
            let mut distinct = HashSet::new();
            for row in &rows {
                let v = &row.values[i];
                if v.is_null() {
                    nulls += 1;
                    continue;
                }
                let mut enc = Vec::new();
                v.encode_into(&mut enc);
                distinct.insert(enc);
                vals.push(v.clone());
            }
            vals.sort();
            let mut buckets = Vec::new();
            if !vals.is_empty() {
                let bucket = (vals.len() / 16).max(1);
                for (j, v) in vals.iter().enumerate() {
                    if (j + 1) % bucket == 0 || j + 1 == vals.len() {
                        buckets.push((v.clone(), (j + 1) as u64));
                    }
                }
            }
            let stats = ColumnStats {
                min: vals.first().cloned().unwrap_or(Value::Null),
                max: vals.last().cloned().unwrap_or(Value::Null),
                nulls,
                rows: vals.len() as u64,
                ndv: distinct.len() as u64,
                buckets,
            };
            new_catalog
                .stats
                .insert((tname.clone(), col.name.clone()), stats);
        }
    }
    let cts = db.storage.take_cts();
    db.storage
        .commit_apply(cts, |storage| new_catalog.persist(storage, cts))?;
    db.catalog = new_catalog;
    db.storage.checkpoint_if_needed();
    Ok(QueryResult::ok(if tables.len() == 1 {
        format!("ANALYZE {}", tables[0])
    } else {
        format!("ANALYZE {} tables", tables.len())
    }))
}

fn ensure_not_in_txn<V: Vfs>(db: &Database<V>) -> DbResult<()> {
    if !db.txns.is_empty() {
        return Err(DbError::Runtime(
            "DDL is not supported while a transaction is open".into(),
        ));
    }
    Ok(())
}

pub fn ref_spec_columns(r: &RefSpec) -> Vec<String> {
    r.columns.clone()
}
