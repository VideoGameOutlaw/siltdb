use crate::error::{DbError, DbResult};
use crate::storage::heap::Heap;
use crate::storage::page::PageId;
use crate::storage::store::{RootKind, Storage};
use crate::storage::vfs::Vfs;
use crate::types::{DataType, Value};

use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct ColumnSchema {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub default_sql: Option<String>,
}

#[derive(Clone, Debug)]
pub struct IndexSchema {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    pub meta_page: PageId,
}

#[derive(Clone, Debug)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct TableSchema {
    pub name: String,
    pub heap_meta: PageId,
    pub columns: Vec<ColumnSchema>,
    pub indexes: Vec<IndexSchema>,
    pub checks: Vec<String>,
    pub foreign_keys: Vec<ForeignKey>,
}

impl TableSchema {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn heap(&self) -> Heap {
        Heap::from_meta(self.heap_meta)
    }
}

#[derive(Clone, Debug)]
pub struct ColumnStats {
    pub min: Value,
    pub max: Value,
    pub nulls: u64,
    pub rows: u64,
    pub ndv: u64,
    pub buckets: Vec<(Value, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, TableSchema>,
    pub stats: BTreeMap<(String, String), ColumnStats>,
}

impl Catalog {
    pub fn new() -> Self {
        Catalog::default()
    }

    pub fn table(&self, name: &str) -> Option<&TableSchema> {
        self.tables.get(&name.to_ascii_lowercase())
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut TableSchema> {
        self.tables.get_mut(&name.to_ascii_lowercase())
    }

    pub fn index(&self, name: &str) -> Option<&IndexSchema> {
        let lower = name.to_ascii_lowercase();
        self.tables
            .values()
            .flat_map(|t| t.indexes.iter())
            .find(|i| i.name == lower)
    }

    pub fn index_and_table(&self, name: &str) -> Option<(&IndexSchema, &TableSchema)> {
        self.tables.values().find_map(|t| {
            t.indexes
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(name))
                .map(|i| (i, t))
        })
    }

    pub fn remove_index(&mut self, name: &str) -> Option<IndexSchema> {
        let lower = name.to_ascii_lowercase();
        for table in self.tables.values_mut() {
            if let Some(pos) = table.indexes.iter().position(|i| i.name == lower) {
                return Some(table.indexes.remove(pos));
            }
        }
        None
    }

    pub fn load<V: Vfs>(storage: &Storage<V>) -> DbResult<Catalog> {
        let roots = [
            storage.root(RootKind::Tables),
            storage.root(RootKind::Columns),
            storage.root(RootKind::Indexes),
            storage.root(RootKind::Constraints),
            storage.root(RootKind::Stats),
        ];
        if roots.contains(&0) {
            return Ok(Catalog::new());
        }
        let mut cat = Catalog::new();
        let table_rows = Heap::from_meta(PageId(roots[0])).scan(storage)?;
        let mut heap_meta: BTreeMap<String, u32> = BTreeMap::new();
        for row in table_rows {
            let vals = crate::types::decode_row(&row.data)?;
            let name = text(&vals, 0)?.to_ascii_lowercase();
            let meta = integer(&vals, 1)? as u32;
            if meta == 0 {
                return Err(DbError::Corrupted("catalog table has no heap".into()));
            }
            heap_meta.insert(name.clone(), meta);
            cat.tables.insert(
                name.clone(),
                TableSchema {
                    name,
                    heap_meta: PageId(meta),
                    columns: Vec::new(),
                    indexes: Vec::new(),
                    checks: Vec::new(),
                    foreign_keys: Vec::new(),
                },
            );
        }
        for row in Heap::from_meta(PageId(roots[1])).scan(storage)? {
            let vals = crate::types::decode_row(&row.data)?;
            let table = text(&vals, 0)?;
            let t = cat
                .tables
                .get_mut(table)
                .ok_or_else(|| DbError::Corrupted("column without table".into()))?;
            let ty = DataType::from_sql(text(&vals, 3)?)
                .ok_or_else(|| DbError::Corrupted("unknown column type".into()))?;
            t.columns.push(ColumnSchema {
                name: text(&vals, 2)?.to_string(),
                ty,
                not_null: boolean(&vals, 4)?,
                default_sql: match field(&vals, 5)? {
                    Value::Null => None,
                    Value::Text(s) => Some(s.clone()),
                    _ => return Err(DbError::Corrupted("bad default".into())),
                },
            });
        }
        let mut index_parts: BTreeMap<String, (IndexSchema, Vec<(usize, String)>)> =
            BTreeMap::new();
        for row in Heap::from_meta(PageId(roots[2])).scan(storage)? {
            let vals = crate::types::decode_row(&row.data)?;
            let name = text(&vals, 0)?.to_string();
            let table = text(&vals, 1)?.to_string();
            let pos = integer(&vals, 2)? as usize;
            let column = text(&vals, 3)?.to_string();
            let unique = boolean(&vals, 4)?;
            let primary = boolean(&vals, 5)?;
            let meta = integer(&vals, 6)? as u32;
            let entry = index_parts.entry(name.clone()).or_insert_with(|| {
                (
                    IndexSchema {
                        name,
                        table,
                        columns: Vec::new(),
                        unique,
                        primary,
                        meta_page: PageId(meta),
                    },
                    Vec::new(),
                )
            });
            entry.1.push((pos, column));
        }
        for (_, (mut idx, mut parts)) in index_parts {
            parts.sort_by_key(|(p, _)| *p);
            idx.columns = parts.into_iter().map(|(_, c)| c).collect();
            let t = cat
                .tables
                .get_mut(&idx.table)
                .ok_or_else(|| DbError::Corrupted("index without table".into()))?;
            t.indexes.push(idx);
        }
        for row in Heap::from_meta(PageId(roots[3])).scan(storage)? {
            let vals = crate::types::decode_row(&row.data)?;
            let table = text(&vals, 0)?;
            let kind = text(&vals, 1)?;
            let t = cat
                .tables
                .get_mut(table)
                .ok_or_else(|| DbError::Corrupted("constraint without table".into()))?;
            match kind {
                "check" => t.checks.push(text(&vals, 2)?.to_string()),
                "fk" => t.foreign_keys.push(ForeignKey {
                    columns: split_list(text(&vals, 2)?),
                    ref_table: text(&vals, 3)?.to_string(),
                    ref_columns: split_list(text(&vals, 4)?),
                }),
                other => return Err(DbError::Corrupted(format!("unknown constraint {other}"))),
            }
        }
        for row in Heap::from_meta(PageId(roots[4])).scan(storage)? {
            let vals = crate::types::decode_row(&row.data)?;
            let table = text(&vals, 0)?.to_string();
            let column = text(&vals, 1)?.to_string();
            let blob = match field(&vals, 2)? {
                Value::Blob(b) => b.clone(),
                _ => return Err(DbError::Corrupted("bad stats blob".into())),
            };
            cat.stats.insert((table, column), decode_stats(&blob)?);
        }
        for t in cat.tables.values() {
            if t.columns.is_empty() {
                return Err(DbError::Corrupted(format!(
                    "table {} has no columns",
                    t.name
                )));
            }
        }
        Ok(cat)
    }

    pub fn persist<V: Vfs>(&self, storage: &Storage<V>, cts: u64) -> DbResult<()> {
        let tables = Heap::create(storage)?;
        let columns = Heap::create(storage)?;
        let indexes = Heap::create(storage)?;
        let constraints = Heap::create(storage)?;
        let stats = Heap::create(storage)?;
        for t in self.tables.values() {
            insert(
                storage,
                &tables,
                cts,
                &[
                    Value::Text(t.name.clone()),
                    Value::Integer(t.heap_meta.0 as i64),
                ],
            )?;
            for (i, c) in t.columns.iter().enumerate() {
                insert(
                    storage,
                    &columns,
                    cts,
                    &[
                        Value::Text(t.name.clone()),
                        Value::Integer(i as i64),
                        Value::Text(c.name.clone()),
                        Value::Text(c.ty.name().into()),
                        Value::Boolean(c.not_null),
                        c.default_sql
                            .as_ref()
                            .map(|s| Value::Text(s.clone()))
                            .unwrap_or(Value::Null),
                    ],
                )?;
            }
            for idx in &t.indexes {
                for (pos, col) in idx.columns.iter().enumerate() {
                    insert(
                        storage,
                        &indexes,
                        cts,
                        &[
                            Value::Text(idx.name.clone()),
                            Value::Text(t.name.clone()),
                            Value::Integer(pos as i64),
                            Value::Text(col.clone()),
                            Value::Boolean(idx.unique),
                            Value::Boolean(idx.primary),
                            Value::Integer(idx.meta_page.0 as i64),
                        ],
                    )?;
                }
            }
            for check in &t.checks {
                insert(
                    storage,
                    &constraints,
                    cts,
                    &[
                        Value::Text(t.name.clone()),
                        Value::Text("check".into()),
                        Value::Text(check.clone()),
                    ],
                )?;
            }
            for fk in &t.foreign_keys {
                insert(
                    storage,
                    &constraints,
                    cts,
                    &[
                        Value::Text(t.name.clone()),
                        Value::Text("fk".into()),
                        Value::Text(join_list(&fk.columns)),
                        Value::Text(fk.ref_table.clone()),
                        Value::Text(join_list(&fk.ref_columns)),
                    ],
                )?;
            }
        }
        for ((table, column), st) in &self.stats {
            insert(
                storage,
                &stats,
                cts,
                &[
                    Value::Text(table.clone()),
                    Value::Text(column.clone()),
                    Value::Blob(encode_stats(st)),
                ],
            )?;
        }
        storage.set_root(RootKind::Tables, tables.meta_page);
        storage.set_root(RootKind::Columns, columns.meta_page);
        storage.set_root(RootKind::Indexes, indexes.meta_page);
        storage.set_root(RootKind::Constraints, constraints.meta_page);
        storage.set_root(RootKind::Stats, stats.meta_page);
        Ok(())
    }
}

fn insert<V: Vfs>(storage: &Storage<V>, heap: &Heap, cts: u64, values: &[Value]) -> DbResult<()> {
    let data = crate::types::encode_row(values);
    heap.insert(storage, cts, 0, &data)?;
    Ok(())
}

fn field(vals: &[Value], i: usize) -> DbResult<&Value> {
    vals.get(i)
        .ok_or_else(|| DbError::Corrupted("catalog row is too short".into()))
}

fn text(vals: &[Value], i: usize) -> DbResult<&str> {
    match vals.get(i) {
        Some(Value::Text(s)) => Ok(s),
        _ => Err(DbError::Corrupted("catalog field is not text".into())),
    }
}

fn integer(vals: &[Value], i: usize) -> DbResult<i64> {
    match vals.get(i) {
        Some(Value::Integer(v)) => Ok(*v),
        _ => Err(DbError::Corrupted("catalog field is not an integer".into())),
    }
}

fn boolean(vals: &[Value], i: usize) -> DbResult<bool> {
    match vals.get(i) {
        Some(Value::Boolean(v)) => Ok(*v),
        _ => Err(DbError::Corrupted("catalog field is not a boolean".into())),
    }
}

fn join_list(items: &[String]) -> String {
    items.join("\u{1f}")
}

fn split_list(s: &str) -> Vec<String> {
    s.split('\u{1f}').map(|x| x.to_string()).collect()
}

pub fn encode_stats(st: &ColumnStats) -> Vec<u8> {
    let mut out = vec![1u8];
    st.min.encode_into(&mut out);
    st.max.encode_into(&mut out);
    out.extend_from_slice(&st.nulls.to_le_bytes());
    out.extend_from_slice(&st.rows.to_le_bytes());
    out.extend_from_slice(&st.ndv.to_le_bytes());
    out.extend_from_slice(&(st.buckets.len() as u32).to_le_bytes());
    for (v, count) in &st.buckets {
        v.encode_into(&mut out);
        out.extend_from_slice(&count.to_le_bytes());
    }
    out
}

pub fn decode_stats(bytes: &[u8]) -> DbResult<ColumnStats> {
    if bytes.first() != Some(&1) {
        return Err(DbError::Corrupted("unknown stats version".into()));
    }
    let mut pos = 1;
    let min = Value::decode(bytes, &mut pos)?;
    let max = Value::decode(bytes, &mut pos)?;
    let nulls = take_u64(bytes, &mut pos)?;
    let rows = take_u64(bytes, &mut pos)?;
    let ndv = take_u64(bytes, &mut pos)?;
    let count = take_u32(bytes, &mut pos)? as usize;
    if count > 1024 {
        return Err(DbError::Corrupted("too many histogram buckets".into()));
    }
    let mut buckets = Vec::with_capacity(count);
    for _ in 0..count {
        let v = Value::decode(bytes, &mut pos)?;
        let c = take_u64(bytes, &mut pos)?;
        buckets.push((v, c));
    }
    Ok(ColumnStats {
        min,
        max,
        nulls,
        rows,
        ndv,
        buckets,
    })
}

fn take_u64(bytes: &[u8], pos: &mut usize) -> DbResult<u64> {
    let b = bytes
        .get(*pos..*pos + 8)
        .ok_or_else(|| DbError::Corrupted("truncated stats".into()))?;
    *pos += 8;
    Ok(u64::from_le_bytes(b.try_into().unwrap()))
}

fn take_u32(bytes: &[u8], pos: &mut usize) -> DbResult<u32> {
    let b = bytes
        .get(*pos..*pos + 4)
        .ok_or_else(|| DbError::Corrupted("truncated stats".into()))?;
    *pos += 4;
    Ok(u32::from_le_bytes(b.try_into().unwrap()))
}
