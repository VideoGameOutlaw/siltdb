mod join_choice;
use join_choice::{choose_method, join_cost};
mod helpers;
use crate::catalog::{Catalog, IndexSchema, TableSchema};
use crate::error::{DbError, DbResult};
use crate::plan::stats::{estimate_eq, estimate_range, join_rows, table_rows};
use crate::plan::*;
use crate::sql::ast::*;
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::Value;
use helpers::*;

use std::collections::HashMap;

#[derive(Clone)]
struct CteDef {
    select: Select,
    columns: Option<Vec<String>>,
}

struct LeafSpec {
    plan: Plan,
    schema: Schema,
    table: Option<TableSchema>,
    alias: String,
}

type IndexChoice = (IndexSchema, f64, Option<Vec<Value>>, Option<Vec<Value>>);
type IndexPlan = (IndexSchema, Option<Vec<Value>>, Option<Vec<Value>>, f64);

pub fn plan_select<V: Vfs>(
    catalog: &Catalog,
    storage: &Storage<V>,
    allow_index: bool,
    select: &Select,
    params: &[Value],
) -> DbResult<Plan> {
    let mut p = Planner {
        catalog,
        storage,
        allow_index,
        params,
        next_id: 1,
        ctes: HashMap::new(),
        planning_cte: Vec::new(),
    };
    p.select(select)
}

struct Planner<'a, V: Vfs> {
    catalog: &'a Catalog,
    storage: &'a Storage<V>,
    allow_index: bool,
    params: &'a [Value],
    next_id: usize,
    ctes: HashMap<String, CteDef>,
    planning_cte: Vec<String>,
}

impl<V: Vfs> Planner<'_, V> {
    fn id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn plan(&mut self, node: PlanNode, schema: Schema, est_rows: f64) -> Plan {
        Plan {
            id: self.id(),
            schema,
            node,
            est_rows: est_rows.max(0.0),
        }
    }

    fn select(&mut self, select: &Select) -> DbResult<Plan> {
        let saved: Vec<(String, Option<CteDef>)> = select
            .with
            .iter()
            .map(|c| (c.name.clone(), self.ctes.get(&c.name).cloned()))
            .collect();
        for cte in &select.with {
            self.ctes.insert(
                cte.name.clone(),
                CteDef {
                    select: (*cte.query).clone(),
                    columns: cte.columns.clone(),
                },
            );
        }
        let mut modified: Option<SetExpr> = None;
        let mut keys: Vec<SortKey> = Vec::new();
        let mut hidden = 0usize;
        if !select.order_by.is_empty() {
            match &*select.body {
                SetExpr::Select(core) => {
                    let mut core2 = (**core).clone();
                    for (i, item) in select.order_by.iter().enumerate() {
                        if let Expr::Literal(Value::Integer(n)) = item.expr {
                            if n < 1 {
                                return Err(DbError::Runtime(
                                    "ORDER BY ordinal must be at least 1".into(),
                                ));
                            }
                            keys.push(SortKey {
                                key: OrderKey::Ordinal(n as usize),
                                asc: item.asc,
                            });
                            continue;
                        }
                        if let Some(name) = resolve_projection_name(&item.expr, &core2.projection) {
                            keys.push(SortKey {
                                key: OrderKey::Expr(Expr::Column { table: None, name }),
                                asc: item.asc,
                            });
                        } else {
                            if core2.distinct {
                                return Err(DbError::Runtime(
                                    "with SELECT DISTINCT, ORDER BY expressions must appear in the select list"
                                        .into(),
                                ));
                            }
                            let hname = format!("__silt_order_{i}");
                            core2.projection.push(SelectItem::Expr {
                                expr: item.expr.clone(),
                                alias: Some(hname.clone()),
                            });
                            hidden += 1;
                            keys.push(SortKey {
                                key: OrderKey::Expr(Expr::Column {
                                    table: None,
                                    name: hname,
                                }),
                                asc: item.asc,
                            });
                        }
                    }
                    modified = Some(SetExpr::Select(Box::new(core2)));
                }
                _ => {
                    for item in &select.order_by {
                        let key = if let Expr::Literal(Value::Integer(n)) = &item.expr {
                            if *n < 1 {
                                return Err(DbError::Runtime(
                                    "ORDER BY ordinal must be at least 1".into(),
                                ));
                            }
                            OrderKey::Ordinal(*n as usize)
                        } else {
                            OrderKey::Expr(item.expr.clone())
                        };
                        keys.push(SortKey { key, asc: item.asc });
                    }
                }
            }
        }
        let body = modified.as_ref().unwrap_or(&select.body);
        let mut plan = self.set_expr(body)?;
        if !keys.is_empty() {
            let est = plan.est_rows;
            let schema = plan.schema.clone();
            plan = self.plan(
                PlanNode::Sort {
                    input: Box::new(plan),
                    keys,
                },
                schema,
                est,
            );
        }
        if select.limit.is_some() || select.offset.is_some() {
            let est = match &select.limit {
                Some(Expr::Literal(Value::Integer(n))) => (*n).max(0) as f64,
                _ => plan.est_rows.min(50.0),
            };
            let schema = plan.schema.clone();
            plan = self.plan(
                PlanNode::Limit {
                    input: Box::new(plan),
                    limit: select.limit.clone(),
                    offset: select.offset.clone(),
                },
                schema,
                est,
            );
        }
        if hidden > 0 {
            let keep = plan.schema.cols.len().saturating_sub(hidden);
            let schema = Schema {
                cols: plan.schema.cols[..keep].to_vec(),
            };
            let est = plan.est_rows;
            plan = self.plan(
                PlanNode::Truncate {
                    input: Box::new(plan),
                    keep,
                },
                schema,
                est,
            );
        }
        for (name, old) in saved {
            match old {
                Some(d) => {
                    self.ctes.insert(name, d);
                }
                None => {
                    self.ctes.remove(&name);
                }
            }
        }
        Ok(plan)
    }

    fn set_expr(&mut self, expr: &SetExpr) -> DbResult<Plan> {
        match expr {
            SetExpr::Select(core) => self.core(core),
            SetExpr::Union { all, left, right } => {
                let l = self.set_expr(left)?;
                let r = self.set_expr(right)?;
                if l.schema.cols.len() != r.schema.cols.len() {
                    return Err(DbError::Runtime(
                        "UNION sides have different column counts".into(),
                    ));
                }
                let schema = l.schema.clone();
                let est = if *all {
                    l.est_rows + r.est_rows
                } else {
                    (l.est_rows + r.est_rows) * 0.7
                };
                let union = self.plan(
                    PlanNode::Union {
                        all: *all,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    schema.clone(),
                    est,
                );
                if *all {
                    Ok(union)
                } else {
                    Ok(self.plan(
                        PlanNode::Distinct {
                            input: Box::new(union),
                        },
                        schema,
                        est * 0.7,
                    ))
                }
            }
        }
    }

    fn core(&mut self, core: &SelectCore) -> DbResult<Plan> {
        let where_conjuncts: Vec<Expr> = core.filter.as_ref().map(conjuncts).unwrap_or_default();
        for c in &where_conjuncts {
            if contains_aggregate(c) {
                return Err(DbError::Runtime(
                    "aggregate functions are not allowed in WHERE".into(),
                ));
            }
        }
        let (source, leftover) = self.plan_from(&core.from, &where_conjuncts)?;
        let mut input = source;
        if let Some(f) = and_all(leftover) {
            let est = input.est_rows * 0.5;
            let schema = input.schema.clone();
            input = self.plan(
                PlanNode::Filter {
                    input: Box::new(input),
                    predicate: f,
                },
                schema,
                est,
            );
        }

        let group_by = self.resolve_group_by(&core.group_by, &core.projection)?;
        let mut calls = Vec::new();
        for item in &core.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_aggregates(expr, &mut calls)?;
            }
        }
        if let Some(h) = &core.having {
            collect_aggregates(h, &mut calls)?;
        }
        let aggregate = !group_by.is_empty() || !calls.is_empty() || core.having.is_some();

        if aggregate {
            let pre_schema = input.schema.clone();
            let schema = agg_schema(&group_by, &calls);
            let est = if group_by.is_empty() {
                1.0
            } else {
                (input.est_rows * 0.3).max(1.0)
            };
            let mut agg = self.plan(
                PlanNode::Aggregate {
                    input: Box::new(input),
                    group_by: group_by.clone(),
                    calls: calls.clone(),
                    having: None,
                },
                schema.clone(),
                est,
            );
            if let Some(h) = &core.having {
                let rewritten = rewrite_aggregates(h, &group_by, &calls);
                agg = self.plan(
                    PlanNode::Filter {
                        input: Box::new(agg),
                        predicate: rewritten,
                    },
                    schema.clone(),
                    est * 0.5,
                );
            }
            let items = self.expand_projection(&core.projection, &pre_schema)?;
            let items: Vec<Projection> = items
                .into_iter()
                .map(|p| Projection {
                    expr: rewrite_aggregates(&p.expr, &group_by, &calls),
                    name: p.name,
                })
                .collect();
            let out_schema = projection_schema(&items);
            let est = agg.est_rows;
            input = self.plan(
                PlanNode::Project {
                    input: Box::new(agg),
                    items,
                },
                out_schema,
                est,
            );
        } else {
            let items = self.expand_projection(&core.projection, &input.schema)?;
            let out_schema = projection_schema(&items);
            let est = input.est_rows;
            input = self.plan(
                PlanNode::Project {
                    input: Box::new(input),
                    items,
                },
                out_schema,
                est,
            );
        }
        if core.distinct {
            let schema = input.schema.clone();
            let est = input.est_rows * 0.6;
            input = self.plan(
                PlanNode::Distinct {
                    input: Box::new(input),
                },
                schema,
                est,
            );
        }
        Ok(input)
    }

    fn resolve_group_by(
        &self,
        group_by: &[Expr],
        projection: &[SelectItem],
    ) -> DbResult<Vec<Expr>> {
        let mut out = Vec::new();
        for g in group_by {
            if let Expr::Literal(Value::Integer(n)) = g {
                let idx = *n;
                if idx >= 1 && (idx as usize) <= projection.len() {
                    if let SelectItem::Expr { expr, .. } = &projection[idx as usize - 1] {
                        out.push(expr.clone());
                        continue;
                    }
                }
                return Err(DbError::Runtime(format!(
                    "GROUP BY ordinal {idx} is out of range"
                )));
            }
            if contains_aggregate(g) {
                return Err(DbError::Runtime(
                    "aggregate functions are not allowed in GROUP BY".into(),
                ));
            }
            out.push(g.clone());
        }
        Ok(out)
    }

    fn expand_projection(&self, items: &[SelectItem], input: &Schema) -> DbResult<Vec<Projection>> {
        let mut out = Vec::new();
        for item in items {
            match item {
                SelectItem::Wildcard => {
                    if input.cols.is_empty() {
                        return Err(DbError::Runtime("SELECT * has no input columns".into()));
                    }
                    for c in &input.cols {
                        out.push(Projection {
                            expr: Expr::Column {
                                table: c.table.clone(),
                                name: c.name.clone(),
                            },
                            name: c.name.clone(),
                        });
                    }
                }
                SelectItem::QualifiedWildcard(table) => {
                    let mut any = false;
                    for c in &input.cols {
                        if c.table.as_deref() == Some(table.as_str()) {
                            any = true;
                            out.push(Projection {
                                expr: Expr::Column {
                                    table: c.table.clone(),
                                    name: c.name.clone(),
                                },
                                name: c.name.clone(),
                            });
                        }
                    }
                    if !any {
                        return Err(DbError::Runtime(format!(
                            "unknown table {table} in wildcard"
                        )));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let name = alias.clone().unwrap_or_else(|| output_name(expr));
                    out.push(Projection {
                        expr: expr.clone(),
                        name,
                    });
                }
            }
        }
        Ok(out)
    }

    fn plan_from(
        &mut self,
        items: &[FromItem],
        where_conjuncts: &[Expr],
    ) -> DbResult<(Plan, Vec<Expr>)> {
        if items.is_empty() {
            let plan = self.plan(PlanNode::OneRow, Schema::new(), 1.0);
            return Ok((plan, where_conjuncts.to_vec()));
        }
        let any_left = items.iter().any(contains_left_join);
        if any_left {
            let mut plan = self.plan_from_item(&items[0])?;
            for item in &items[1..] {
                let right = self.plan_from_item(item)?;
                plan = self.join(plan, right, JoinKind::Cross, None)?;
            }
            return Ok((plan, where_conjuncts.to_vec()));
        }
        let mut specs: Vec<LeafSpec> = Vec::new();
        let mut predicates: Vec<Expr> = Vec::new();
        for item in items {
            self.flatten_inner(item, &mut specs, &mut predicates)?;
        }
        predicates.extend(where_conjuncts.iter().cloned());
        let schemas: Vec<Schema> = specs.iter().map(|s| s.schema.clone()).collect();
        let refs: Vec<usize> = predicates.iter().map(|p| refs_of(p, &schemas)).collect();

        let mut single: Vec<Vec<Expr>> = vec![Vec::new(); specs.len()];
        let mut leftover = Vec::new();
        let mut preds: Vec<(Expr, usize)> = Vec::new();
        for (p, r) in predicates.into_iter().zip(refs) {
            if r.count_ones() == 1 {
                single[r.trailing_zeros() as usize].push(p);
            } else if r == 0 {
                leftover.push(p);
            } else {
                preds.push((p, r));
            }
        }
        let mut leaves = Vec::new();
        for (i, spec) in specs.into_iter().enumerate() {
            leaves.push(self.materialize_leaf(spec, &single[i])?);
        }

        if leaves.len() > 8 {
            let mut plan = leaves.remove(0).plan;
            for leaf in leaves {
                plan = self.join(plan, leaf.plan, JoinKind::Cross, None)?;
            }
            leftover.extend(preds.into_iter().map(|(p, _)| p));
            return Ok((plan, leftover));
        }

        let n = leaves.len();
        let full = (1usize << n) - 1;
        let mut best: HashMap<usize, (Plan, Vec<usize>)> = HashMap::new();
        for (i, leaf) in leaves.iter().enumerate() {
            best.insert(1 << i, (leaf.plan.clone(), Vec::new()));
        }
        for mask in 1usize..=full {
            if mask.count_ones() < 2 {
                continue;
            }
            let mut choice: Option<(Plan, Vec<usize>, f64)> = None;
            for (i, leaf) in leaves.iter().enumerate() {
                let bit = 1usize << i;
                if mask & bit == 0 {
                    continue;
                }
                let prev_mask = mask ^ bit;
                let Some((prev, prev_used)) = best.get(&prev_mask).cloned() else {
                    continue;
                };
                let (cond, used_now) = condition_for(&preds, prev_mask, bit, mask);
                let mut used = prev_used;
                used.extend(used_now);
                let kind = if cond.is_some() {
                    JoinKind::Inner
                } else {
                    JoinKind::Cross
                };
                let joined = self.join(prev.clone(), leaf.plan.clone(), kind, cond)?;
                let cost = join_cost(&joined, &prev, &leaf.plan);
                if choice.as_ref().is_none_or(|(_, _, c)| cost < *c) {
                    choice = Some((joined, used, cost));
                }
            }
            if let Some((plan, used, _)) = choice {
                best.insert(mask, (plan, used));
            }
        }
        let (plan, used) = best
            .remove(&full)
            .ok_or_else(|| DbError::Internal("join enumeration produced no plan".into()))?;
        for (i, (p, _)) in preds.iter().enumerate() {
            if !used.contains(&i) {
                leftover.push(p.clone());
            }
        }
        Ok((plan, leftover))
    }

    fn flatten_inner(
        &mut self,
        item: &FromItem,
        specs: &mut Vec<LeafSpec>,
        preds: &mut Vec<Expr>,
    ) -> DbResult<()> {
        match item {
            FromItem::Join {
                left,
                right,
                kind,
                on,
            } if *kind != JoinKind::Left => {
                self.flatten_inner(left, specs, preds)?;
                self.flatten_inner(right, specs, preds)?;
                if let Some(on) = on {
                    preds.extend(conjuncts(on));
                }
                Ok(())
            }
            _ => {
                let plan = self.plan_from_item(item)?;
                let table = match item {
                    FromItem::Table { name, .. } => self.catalog.table(name).cloned(),
                    _ => None,
                };
                let (alias, schema) = match item {
                    FromItem::Table { name, alias } => (
                        alias.clone().unwrap_or_else(|| name.clone()),
                        plan.schema.clone(),
                    ),
                    FromItem::Subquery { alias, .. } => (alias.clone(), plan.schema.clone()),
                    _ => (String::new(), plan.schema.clone()),
                };
                specs.push(LeafSpec {
                    plan,
                    schema,
                    table,
                    alias,
                });
                Ok(())
            }
        }
    }

    fn materialize_leaf(&mut self, spec: LeafSpec, preds: &[Expr]) -> DbResult<LeafSpec> {
        if let Some(table) = &spec.table {
            let alias = spec.alias.clone();
            let scan = self.scan(table, &alias, preds)?;
            return Ok(LeafSpec {
                plan: scan,
                schema: spec.schema,
                table: spec.table,
                alias,
            });
        }
        let mut plan = spec.plan;
        if let Some(f) = and_all(preds.to_vec()) {
            let est = plan.est_rows * 0.5;
            let schema = plan.schema.clone();
            plan = self.plan(
                PlanNode::Filter {
                    input: Box::new(plan),
                    predicate: f,
                },
                schema,
                est,
            );
        }
        Ok(LeafSpec {
            plan,
            schema: spec.schema,
            table: None,
            alias: spec.alias,
        })
    }

    fn plan_from_item(&mut self, item: &FromItem) -> DbResult<Plan> {
        match item {
            FromItem::Table { name, alias } => {
                if let Some(def) = self.ctes.get(name).cloned() {
                    if self.planning_cte.iter().any(|c| c == name) {
                        return Err(DbError::Runtime(format!(
                            "recursive CTE {name} is not supported"
                        )));
                    }
                    self.planning_cte.push(name.clone());
                    let inner = self.select(&def.select)?;
                    self.planning_cte.pop();
                    let table = alias.clone().unwrap_or_else(|| name.clone());
                    let schema = renamed_schema(&inner.schema, &table, def.columns.as_deref());
                    let est = inner.est_rows;
                    return Ok(self.plan(
                        PlanNode::Rename {
                            input: Box::new(inner),
                            table,
                            columns: def.columns,
                        },
                        schema,
                        est,
                    ));
                }
                let table = self
                    .catalog
                    .table(name)
                    .cloned()
                    .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))?;
                let alias = alias.clone().unwrap_or_else(|| name.clone());
                self.scan(&table, &alias, &[])
            }
            FromItem::Subquery { query, alias } => {
                let inner = self.select(query)?;
                let schema = renamed_schema(&inner.schema, alias, None);
                let est = inner.est_rows;
                Ok(self.plan(
                    PlanNode::Rename {
                        input: Box::new(inner),
                        table: alias.clone(),
                        columns: None,
                    },
                    schema,
                    est,
                ))
            }
            FromItem::Join {
                left,
                right,
                kind,
                on,
            } => {
                let l = self.plan_from_item(left)?;
                let r = self.plan_from_item(right)?;
                self.join(l, r, *kind, on.clone())
            }
        }
    }

    fn join(
        &mut self,
        left: Plan,
        right: Plan,
        kind: JoinKind,
        condition: Option<Expr>,
    ) -> DbResult<Plan> {
        let schema = left.schema.concat(&right.schema);
        let method = choose_method(&left, &right, condition.as_ref(), kind, self.catalog);
        let sel = match kind {
            JoinKind::Cross => 1.0,
            JoinKind::Inner => 0.15,
            JoinKind::Left => 0.35,
        };
        let est = join_rows(left.est_rows, right.est_rows, sel);
        Ok(self.plan(
            PlanNode::Join {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                condition,
                method,
            },
            schema,
            est,
        ))
    }

    fn scan(&mut self, table: &TableSchema, alias: &str, preds: &[Expr]) -> DbResult<Plan> {
        let schema = Schema {
            cols: table
                .columns
                .iter()
                .map(|c| ColMeta {
                    table: Some(alias.to_string()),
                    name: c.name.clone(),
                    ty: Some(c.ty),
                })
                .collect(),
        };
        let rows = table_rows(self.storage, table);
        let sel = self.selectivity(table, preds);
        let mut est = (rows * sel).max(0.0);
        let mut index = None;
        if self.allow_index {
            if let Some((idx, lower, prefix, isel)) = self.pick_index(table, alias, preds) {
                let equality = prefix.is_some();
                if equality || isel < sel * 0.9 || preds.is_empty() {
                    est = (rows * isel).max(0.0);
                    index = Some(IndexScan {
                        index: idx.name.clone(),
                        lower,
                        prefix,
                    });
                }
            }
        }
        let filter = and_all(preds.to_vec());
        Ok(self.plan(
            PlanNode::Scan {
                table: table.name.clone(),
                alias: alias.to_string(),
                filter,
                index,
            },
            schema,
            est.max(1.0),
        ))
    }

    fn selectivity(&self, table: &TableSchema, preds: &[Expr]) -> f64 {
        let mut sel = 1.0;
        for p in preds {
            sel *= predicate_selectivity(self.catalog, table, p, self.params);
        }
        sel.clamp(0.00001, 1.0)
    }

    fn pick_index(&self, table: &TableSchema, alias: &str, preds: &[Expr]) -> Option<IndexPlan> {
        let rows = table_rows(self.storage, table);
        let mut best: Option<IndexChoice> = None;
        for idx in &table.indexes {
            let mut prefix = Vec::new();
            for col in &idx.columns {
                match find_eq(preds, alias, table, col, self.params) {
                    Some(v) => prefix.push(v),
                    None => break,
                }
            }
            if !prefix.is_empty() {
                let mut sel = 1.0;
                for (i, col) in idx.columns.iter().enumerate().take(prefix.len()) {
                    let st = self.catalog.stats.get(&(table.name.clone(), col.clone()));
                    sel *= estimate_eq(st, &prefix[i]);
                }
                let est = (rows * sel).max(1.0);
                if best.as_ref().is_none_or(|(_, e, _, _)| est < *e) {
                    best = Some((idx.clone(), est, Some(prefix.clone()), Some(prefix)));
                }
                continue;
            }
            let first = &idx.columns[0];
            if let Some((low, sel)) = find_range(preds, alias, table, first, self.params) {
                let est = (rows * sel).max(1.0);
                if best.as_ref().is_none_or(|(_, e, _, _)| est < *e) {
                    best = Some((idx.clone(), est, Some(vec![low]), None));
                }
            }
        }
        best.map(|(i, est, lower, prefix)| (i, lower, prefix, est / rows.max(1.0)))
    }
}
