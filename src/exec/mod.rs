pub mod eval;
pub mod sort;

use crate::engine::txn::TableRow;
use crate::engine::Database;
use crate::error::{DbError, DbResult};
use crate::exec::eval::{eval, Scope};
use crate::exec::sort::{sort_rows, SortEntry};
use crate::plan::*;
use crate::sql::ast::Expr;
use crate::storage::vfs::Vfs;
use crate::types::{hash_key, hash_row, truth_of, Value};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

type Row = Vec<Value>;

pub fn execute_plan<V: Vfs>(
    db: &mut Database<V>,
    plan: &Plan,
    params: &[Value],
    outer: &[Scope],
    stats: Option<&mut Vec<RunStat>>,
) -> DbResult<Vec<Row>> {
    let mut stats = stats;
    run(db, plan, params, outer, &mut stats)
}

fn run<V: Vfs>(
    db: &mut Database<V>,
    plan: &Plan,
    params: &[Value],
    outer: &[Scope],
    stats: &mut Option<&mut Vec<RunStat>>,
) -> DbResult<Vec<Row>> {
    let start = Instant::now();
    let out = match &plan.node {
        PlanNode::OneRow => vec![Vec::new()],
        PlanNode::Values { rows } => rows.clone(),
        PlanNode::Scan {
            table,
            index,
            filter,
            ..
        } => {
            let rows = match index {
                Some(i) => db.scan_index(&i.index, i.lower.as_deref(), i.prefix.as_deref())?,
                None => db.scan_table(table)?,
            };
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                if let Some(f) = filter {
                    if truth_of(&eval(db, f, &plan.schema, &row.values, outer, params)?) {
                        out.push(row.values);
                    }
                } else {
                    out.push(row.values);
                }
            }
            out
        }
        PlanNode::Filter { input, predicate } => {
            let rows = run(db, input, params, outer, stats)?;
            let mut out = Vec::new();
            for row in rows {
                if truth_of(&eval(db, predicate, &input.schema, &row, outer, params)?) {
                    out.push(row);
                }
            }
            out
        }
        PlanNode::Project { input, items } => {
            let rows = run(db, input, params, outer, stats)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut projected = Vec::with_capacity(items.len());
                for item in items {
                    projected.push(eval(db, &item.expr, &input.schema, &row, outer, params)?);
                }
                out.push(projected);
            }
            out
        }
        PlanNode::Rename { input, .. } => run(db, input, params, outer, stats)?,
        PlanNode::Join {
            left,
            right,
            kind,
            condition,
            method,
        } => join(
            db,
            left,
            right,
            *kind,
            condition.as_ref(),
            method,
            params,
            outer,
            stats,
        )?,
        PlanNode::Aggregate {
            input,
            group_by,
            calls,
            ..
        } => aggregate(db, input, group_by, calls, params, outer, stats)?,
        PlanNode::Sort { input, keys } => {
            let rows = run(db, input, params, outer, stats)?;
            let mut entries = Vec::with_capacity(rows.len());
            let asc: Vec<bool> = keys.iter().map(|k| k.asc).collect();
            for row in rows {
                let mut key_values = Vec::with_capacity(keys.len());
                for k in keys {
                    let v = match &k.key {
                        OrderKey::Ordinal(n) => row.get(n - 1).cloned().ok_or_else(|| {
                            DbError::Runtime("ORDER BY ordinal out of range".into())
                        })?,
                        OrderKey::Expr(e) => eval(db, e, &input.schema, &row, outer, params)?,
                    };
                    key_values.push(v);
                }
                entries.push(SortEntry {
                    keys: key_values,
                    row,
                });
            }
            let sorted = sort_rows(db.storage.vfs(), db.storage.path(), entries, &asc)?;
            sorted.into_iter().map(|e| e.row).collect()
        }
        PlanNode::Limit {
            input,
            limit,
            offset,
        } => {
            let rows = run(db, input, params, outer, stats)?;
            let off = match offset {
                Some(e) => {
                    let v = eval(db, e, &Schema::new(), &[], outer, params)?;
                    v.as_i64().unwrap_or(0).max(0) as usize
                }
                None => 0,
            };
            let lim = match limit {
                Some(e) => {
                    let v = eval(db, e, &Schema::new(), &[], outer, params)?;
                    if v.is_null() {
                        None
                    } else {
                        Some(v.as_i64().unwrap_or(0).max(0) as usize)
                    }
                }
                None => None,
            };
            rows.into_iter()
                .skip(off)
                .take(lim.unwrap_or(usize::MAX))
                .collect()
        }
        PlanNode::Distinct { input } => {
            let rows = run(db, input, params, outer, stats)?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for row in rows {
                if seen.insert(hash_row(&row)) {
                    out.push(row);
                }
            }
            out
        }
        PlanNode::Truncate { input, keep } => {
            let rows = run(db, input, params, outer, stats)?;
            rows.into_iter()
                .map(|mut r| {
                    r.truncate(*keep);
                    r
                })
                .collect()
        }
        PlanNode::Union { left, right, .. } => {
            let mut l = run(db, left, params, outer, stats)?;
            let r = run(db, right, params, outer, stats)?;
            l.extend(r);
            l
        }
    };
    if let Some(v) = stats.as_deref_mut() {
        v.push(RunStat {
            id: plan.id,
            rows: out.len(),
            micros: start.elapsed().as_micros(),
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn join<V: Vfs>(
    db: &mut Database<V>,
    left: &Plan,
    right: &Plan,
    kind: JoinKind,
    condition: Option<&Expr>,
    method: &JoinMethod,
    params: &[Value],
    outer: &[Scope],
    stats: &mut Option<&mut Vec<RunStat>>,
) -> DbResult<Vec<Row>> {
    let combined = left.schema.concat(&right.schema);
    match method {
        JoinMethod::IndexNestedLoop {
            index, outer_key, ..
        } => {
            let lrows = run(db, left, params, outer, stats)?;
            let right_filter = match &right.node {
                PlanNode::Scan { filter, .. } => filter.as_ref(),
                _ => None,
            };
            let mut out = Vec::new();
            for l in lrows {
                let key = eval(db, outer_key, &left.schema, &l, outer, params)?;
                let mut matched = false;
                if !key.is_null() {
                    for r in db.index_lookup(index, &[key])? {
                        if let Some(f) = right_filter {
                            if !truth_of(&eval(db, f, &right.schema, &r.values, outer, params)?) {
                                continue;
                            }
                        }
                        let mut row = l.clone();
                        row.extend(r.values.iter().cloned());
                        if condition_ok(db, condition, &combined, &row, outer, params)? {
                            matched = true;
                            out.push(row);
                        }
                    }
                }
                if kind == JoinKind::Left && !matched {
                    let mut row = l;
                    row.resize(row.len() + right.schema.cols.len(), Value::Null);
                    out.push(row);
                }
            }
            Ok(out)
        }
        JoinMethod::Hash {
            left_key,
            right_key,
        } => {
            let lrows = run(db, left, params, outer, stats)?;
            let rrows = run(db, right, params, outer, stats)?;
            let mut map: HashMap<Vec<u8>, Vec<Row>> = HashMap::new();
            for r in rrows {
                let key = eval(db, right_key, &right.schema, &r, outer, params)?;
                if !key.is_null() {
                    let enc = hash_key(&key);
                    map.entry(enc).or_default().push(r);
                }
            }
            let mut out = Vec::new();
            for l in lrows {
                let key = eval(db, left_key, &left.schema, &l, outer, params)?;
                let mut matched = false;
                if !key.is_null() {
                    let enc = hash_key(&key);
                    if let Some(cands) = map.get(&enc) {
                        for r in cands {
                            let mut row = l.clone();
                            row.extend(r.iter().cloned());
                            if condition_ok(db, condition, &combined, &row, outer, params)? {
                                matched = true;
                                out.push(row);
                            }
                        }
                    }
                }
                if kind == JoinKind::Left && !matched {
                    let mut row = l;
                    row.resize(row.len() + right.schema.cols.len(), Value::Null);
                    out.push(row);
                }
            }
            Ok(out)
        }
        JoinMethod::Merge {
            left_key,
            right_key,
        } => {
            let lrows = run(db, left, params, outer, stats)?;
            let rrows = run(db, right, params, outer, stats)?;
            let mut lentries = Vec::new();
            for r in lrows {
                let k = eval(db, left_key, &left.schema, &r, outer, params)?;
                lentries.push(SortEntry {
                    keys: vec![k],
                    row: r,
                });
            }
            let mut rentries = Vec::new();
            for r in rrows {
                let k = eval(db, right_key, &right.schema, &r, outer, params)?;
                rentries.push(SortEntry {
                    keys: vec![k],
                    row: r,
                });
            }
            let ls = sort_rows(db.storage.vfs(), db.storage.path(), lentries, &[true])?;
            let rs = sort_rows(db.storage.vfs(), db.storage.path(), rentries, &[true])?;
            let mut out = Vec::new();
            let mut i = 0usize;
            let mut j = 0usize;
            while i < ls.len() {
                let lk = &ls[i].keys[0];
                if lk.is_null() {
                    if kind == JoinKind::Left {
                        let mut row = ls[i].row.clone();
                        row.resize(row.len() + right.schema.cols.len(), Value::Null);
                        out.push(row);
                    }
                    i += 1;
                    continue;
                }
                let mut jend = j;
                while jend < rs.len() && rs[jend].keys[0] == *lk {
                    jend += 1;
                }
                let mut iend = i;
                while iend < ls.len() && ls[iend].keys[0] == *lk {
                    iend += 1;
                }
                if jend > j {
                    for l in &ls[i..iend] {
                        for r in &rs[j..jend] {
                            let mut row = l.row.clone();
                            row.extend(r.row.iter().cloned());
                            if condition_ok(db, condition, &combined, &row, outer, params)? {
                                out.push(row);
                            }
                        }
                    }
                } else if kind == JoinKind::Left {
                    for l in &ls[i..iend] {
                        let mut row = l.row.clone();
                        row.resize(row.len() + right.schema.cols.len(), Value::Null);
                        out.push(row);
                    }
                }
                i = iend;
                while j < rs.len() && rs[j].keys[0] < *lk {
                    j += 1;
                }
            }
            Ok(out)
        }
        JoinMethod::NestedLoop => {
            let lrows = run(db, left, params, outer, stats)?;
            let rrows = run(db, right, params, outer, stats)?;
            let mut out = Vec::new();
            for l in lrows {
                let mut matched = false;
                for r in &rrows {
                    let mut row = l.clone();
                    row.extend(r.iter().cloned());
                    if condition_ok(db, condition, &combined, &row, outer, params)? {
                        matched = true;
                        out.push(row);
                    }
                }
                if kind == JoinKind::Left && !matched {
                    let mut row = l;
                    row.resize(row.len() + right.schema.cols.len(), Value::Null);
                    out.push(row);
                }
            }
            Ok(out)
        }
    }
}

fn condition_ok<V: Vfs>(
    db: &mut Database<V>,
    condition: Option<&Expr>,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
    params: &[Value],
) -> DbResult<bool> {
    match condition {
        None => Ok(true),
        Some(c) => Ok(truth_of(&eval(db, c, schema, row, outer, params)?)),
    }
}

#[derive(Default)]
struct AggState {
    count: u64,
    sum_i: i128,
    sum_f: f64,
    real: bool,
    min: Option<Value>,
    max: Option<Value>,
    distinct: HashSet<Vec<u8>>,
}

fn aggregate<V: Vfs>(
    db: &mut Database<V>,
    input: &Plan,
    group_by: &[Expr],
    calls: &[AggCall],
    params: &[Value],
    outer: &[Scope],
    stats: &mut Option<&mut Vec<RunStat>>,
) -> DbResult<Vec<Row>> {
    let rows = run(db, input, params, outer, stats)?;
    let mut groups: BTreeMap<Vec<Value>, Vec<AggState>> = BTreeMap::new();
    if group_by.is_empty() {
        groups.insert(
            Vec::new(),
            (0..calls.len()).map(|_| AggState::default()).collect(),
        );
    }
    for row in &rows {
        let mut key = Vec::with_capacity(group_by.len());
        for g in group_by {
            key.push(eval(db, g, &input.schema, row, outer, params)?);
        }
        let entry = groups
            .entry(key)
            .or_insert_with(|| (0..calls.len()).map(|_| AggState::default()).collect());
        for (i, call) in calls.iter().enumerate() {
            update_agg(db, &mut entry[i], call, &input.schema, row, outer, params)?;
        }
    }
    let mut out = Vec::with_capacity(groups.len());
    for (key, states) in groups {
        let mut row = key;
        for (i, call) in calls.iter().enumerate() {
            row.push(finish_agg(call, &states[i]));
        }
        out.push(row);
    }
    Ok(out)
}

fn update_agg<V: Vfs>(
    db: &mut Database<V>,
    state: &mut AggState,
    call: &AggCall,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
    params: &[Value],
) -> DbResult<()> {
    let value = match &call.arg {
        Some(e) => eval(db, e, schema, row, outer, params)?,
        None => Value::Boolean(true),
    };
    if !value.is_null() && call.distinct && !state.distinct.insert(hash_key(&value)) {
        return Ok(());
    }
    match call.func {
        AggFunc::Count => {
            if call.arg.is_none() || !value.is_null() {
                state.count += 1;
            }
        }
        AggFunc::Sum | AggFunc::Avg => {
            if value.is_null() {
                return Ok(());
            }
            match value {
                Value::Integer(i) => {
                    state.sum_i += i as i128;
                    state.count += 1;
                }
                Value::Real(f) => {
                    state.real = true;
                    state.sum_f += f;
                    state.count += 1;
                }
                Value::Boolean(b) => {
                    state.sum_i += b as i128;
                    state.count += 1;
                }
                other => {
                    return Err(DbError::Runtime(format!(
                        "{} cannot aggregate {}",
                        call.label(),
                        other.type_name()
                    )))
                }
            }
        }
        AggFunc::Min => {
            if !value.is_null()
                && state
                    .min
                    .as_ref()
                    .is_none_or(|m| value.cmp(m) == std::cmp::Ordering::Less)
            {
                state.min = Some(value);
            }
        }
        AggFunc::Max => {
            if !value.is_null()
                && state
                    .max
                    .as_ref()
                    .is_none_or(|m| value.cmp(m) == std::cmp::Ordering::Greater)
            {
                state.max = Some(value);
            }
        }
    }
    Ok(())
}

fn finish_agg(call: &AggCall, state: &AggState) -> Value {
    match call.func {
        AggFunc::Count => Value::Integer(state.count as i64),
        AggFunc::Sum => {
            if state.count == 0 {
                Value::Null
            } else if state.real {
                Value::Real(state.sum_f + state.sum_i as f64)
            } else if state.sum_i >= i64::MIN as i128 && state.sum_i <= i64::MAX as i128 {
                Value::Integer(state.sum_i as i64)
            } else {
                Value::Real(state.sum_i as f64)
            }
        }
        AggFunc::Avg => {
            if state.count == 0 {
                Value::Null
            } else {
                Value::Real((state.sum_i as f64 + state.sum_f) / state.count as f64)
            }
        }
        AggFunc::Min => state.min.clone().unwrap_or(Value::Null),
        AggFunc::Max => state.max.clone().unwrap_or(Value::Null),
    }
}

pub fn apply_filter<V: Vfs>(
    db: &mut Database<V>,
    rows: Vec<TableRow>,
    filter: &Option<Expr>,
    schema: &Schema,
    outer: &[Scope],
    params: &[Value],
) -> DbResult<Vec<TableRow>> {
    let Some(f) = filter else { return Ok(rows) };
    let mut out = Vec::new();
    for row in rows {
        if truth_of(&eval(db, f, schema, &row.values, outer, params)?) {
            out.push(row);
        }
    }
    Ok(out)
}
