mod access;
mod from;
mod join_choice;
use join_choice::{choose_method, distinct_keys, equi_pair, join_cost};
mod helpers;
use crate::catalog::{Catalog, TableSchema};
use crate::error::{DbError, DbResult};
use crate::plan::bind::{bind_plan, lookup};
use crate::plan::cte::with_ctes_in_subqueries;
use crate::plan::stats::{estimate_eq, estimate_range, join_rows, table_rows};
use crate::plan::*;
use crate::sql::ast::*;
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::Value;
pub(crate) use helpers::contains_subquery;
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

pub fn plan_select<V: Vfs>(
    catalog: &Catalog,
    storage: &Storage<V>,
    select: &Select,
    params: &[Value],
    outer: &[&Schema],
) -> DbResult<Plan> {
    let mut p = Planner {
        catalog,
        storage,
        params,
        outer,
        next_id: 1,
        ctes: HashMap::new(),
        planning_cte: Vec::new(),
    };
    let mut plan = p.select(select)?;
    bind_plan(&mut plan, outer)?;
    Ok(plan)
}

/// Index choice for the target rows of an UPDATE or DELETE.
pub fn plan_target<V: Vfs>(
    catalog: &Catalog,
    storage: &Storage<V>,
    table: &TableSchema,
    filter: Option<&Expr>,
    params: &[Value],
) -> DbResult<Option<IndexScan>> {
    let mut p = Planner {
        catalog,
        storage,
        params,
        outer: &[],
        next_id: 1,
        ctes: HashMap::new(),
        planning_cte: Vec::new(),
    };
    let preds = filter.map(conjuncts).unwrap_or_default();
    let scan = p.scan(table, &table.name, &preds, &[])?;
    match scan.node {
        PlanNode::Scan { index, .. } => Ok(index),
        _ => Ok(None),
    }
}

struct Planner<'a, V: Vfs> {
    catalog: &'a Catalog,
    storage: &'a Storage<V>,
    params: &'a [Value],
    outer: &'a [&'a Schema],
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
        let injected;
        let select = if select.with.is_empty() {
            select
        } else {
            injected = with_ctes_in_subqueries(select);
            &injected
        };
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
                            if core2.distinct && matches!(item.expr, Expr::Column { .. }) {
                                // Must be an output column; binding checks.
                                keys.push(SortKey {
                                    key: OrderKey::Expr(match &item.expr {
                                        Expr::Column { name, .. } => Expr::Column {
                                            table: None,
                                            name: name.clone(),
                                        },
                                        other => other.clone(),
                                    }),
                                    asc: item.asc,
                                });
                                continue;
                            }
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
        let visible = plan.schema.cols.len() - hidden;
        if keys
            .iter()
            .any(|k| matches!(k.key, OrderKey::Ordinal(n) if n > visible))
        {
            return Err(DbError::Runtime("ORDER BY ordinal out of range".into()));
        }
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
            let schema = agg_schema(&group_by, &calls, &pre_schema);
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
            let items = self.expand_projection(&core.projection, &pre_schema, true)?;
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
            let items = self.expand_projection(&core.projection, &input.schema, false)?;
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

    fn expand_projection(
        &self,
        items: &[SelectItem],
        input: &Schema,
        by_name: bool,
    ) -> DbResult<Vec<Projection>> {
        let mut out = Vec::new();
        for item in items {
            match item {
                SelectItem::Wildcard => {
                    if input.cols.is_empty() {
                        return Err(DbError::Runtime("SELECT * has no input columns".into()));
                    }
                    out.extend((0..input.cols.len()).map(|i| whole_column(input, i, by_name)));
                }
                SelectItem::QualifiedWildcard(table) => {
                    let before = out.len();
                    for (i, c) in input.cols.iter().enumerate() {
                        if c.table
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case(table))
                        {
                            out.push(whole_column(input, i, by_name));
                        }
                    }
                    if out.len() == before {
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
}

/// One column of a wildcard. Positional, so that two inputs with the same
/// column name do not clash; by name under GROUP BY, where it has to match a
/// grouping expression.
fn whole_column(input: &Schema, index: usize, by_name: bool) -> Projection {
    let c = &input.cols[index];
    let column = Expr::Column {
        table: c.table.clone(),
        name: c.name.clone(),
    };
    Projection {
        expr: if by_name {
            column
        } else {
            Expr::Slot {
                index,
                label: column.to_string(),
            }
        },
        name: c.name.clone(),
    }
}
