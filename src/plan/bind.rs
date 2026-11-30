//! Column binding. Names are resolved to row positions once, when a plan is
//! built, so that the executor never compares strings per row and a misspelled
//! column is an error even when the table is empty.

use crate::error::{DbError, DbResult};
use crate::plan::{JoinMethod, OrderKey, Plan, PlanNode, Schema};
use crate::sql::ast::Expr;

/// Rebuild `expr` with `f` applied to each direct child. The bodies of nested
/// SELECTs are left alone; they are planned separately.
pub fn map_children(expr: &Expr, f: &mut impl FnMut(&Expr) -> DbResult<Expr>) -> DbResult<Expr> {
    fn boxed(e: &Expr, f: &mut impl FnMut(&Expr) -> DbResult<Expr>) -> DbResult<Box<Expr>> {
        Ok(Box::new(f(e)?))
    }
    Ok(match expr {
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: boxed(expr, f)?,
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: boxed(left, f)?,
            right: boxed(right, f)?,
        },
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(&mut *f).collect::<DbResult<_>>()?,
            distinct: *distinct,
            star: *star,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: boxed(expr, f)?,
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: boxed(expr, f)?,
            low: boxed(low, f)?,
            high: boxed(high, f)?,
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: boxed(expr, f)?,
            list: list.iter().map(&mut *f).collect::<DbResult<_>>()?,
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => Expr::InSubquery {
            expr: boxed(expr, f)?,
            query: query.clone(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: boxed(expr, f)?,
            pattern: boxed(pattern, f)?,
            negated: *negated,
        },
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => Expr::Case {
            operand: match operand {
                Some(o) => Some(boxed(o, f)?),
                None => None,
            },
            whens: whens
                .iter()
                .map(|(w, t)| Ok((f(w)?, f(t)?)))
                .collect::<DbResult<_>>()?,
            otherwise: match otherwise {
                Some(o) => Some(boxed(o, f)?),
                None => None,
            },
        },
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: boxed(expr, f)?,
            ty: *ty,
        },
        Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::Slot { .. }
        | Expr::Parameter(_)
        | Expr::Exists { .. }
        | Expr::ScalarSubquery(_) => expr.clone(),
    })
}

/// Position of a column in a schema. `Ok(None)` if it is not there at all.
pub fn lookup(schema: &Schema, table: Option<&str>, name: &str) -> DbResult<Option<usize>> {
    let mut found = None;
    for (i, c) in schema.cols.iter().enumerate() {
        let same_table = match (table, c.table.as_deref()) {
            (None, _) => true,
            (Some(t), Some(ct)) => t.eq_ignore_ascii_case(ct),
            (Some(_), None) => false,
        };
        if same_table && c.name.eq_ignore_ascii_case(name) {
            if found.is_some() {
                return Err(DbError::Runtime(format!("ambiguous column {name}")));
            }
            found = Some(i);
        }
    }
    Ok(found)
}

/// Replace local columns with slots. Columns that only exist in an enclosing
/// query stay named and are looked up in its current row at run time.
pub fn bind(expr: &Expr, schema: &Schema, outer: &[&Schema]) -> DbResult<Expr> {
    if let Expr::Column { table, name } = expr {
        if let Some(index) = lookup(schema, table.as_deref(), name)? {
            return Ok(Expr::Slot {
                index,
                label: expr.to_string(),
            });
        }
        for s in outer {
            if lookup(s, table.as_deref(), name)?.is_some() {
                return Ok(expr.clone());
            }
        }
        return Err(DbError::Runtime(format!("no such column: {expr}")));
    }
    map_children(expr, &mut |e| bind(e, schema, outer))
}

fn bind_in_place(expr: &mut Expr, schema: &Schema, outer: &[&Schema]) -> DbResult<()> {
    *expr = bind(expr, schema, outer)?;
    Ok(())
}

pub fn bind_plan(plan: &mut Plan, outer: &[&Schema]) -> DbResult<()> {
    let empty = Schema::new();
    match &mut plan.node {
        PlanNode::OneRow | PlanNode::Values { .. } => {}
        PlanNode::Scan { filter, index, .. } => {
            if let Some(f) = filter {
                bind_in_place(f, &plan.schema, outer)?;
            }
            if let Some(i) = index {
                for e in i.prefix.iter_mut() {
                    bind_in_place(e, &empty, outer)?;
                }
            }
        }
        PlanNode::Filter { input, predicate } => {
            bind_plan(input, outer)?;
            bind_in_place(predicate, &input.schema, outer)?;
        }
        PlanNode::Project { input, items } => {
            bind_plan(input, outer)?;
            for item in items {
                bind_in_place(&mut item.expr, &input.schema, outer)?;
            }
        }
        PlanNode::Rename { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::Truncate { input, .. } => bind_plan(input, outer)?,
        PlanNode::Join {
            left,
            right,
            condition,
            method,
            ..
        } => {
            bind_plan(left, outer)?;
            bind_plan(right, outer)?;
            if let Some(c) = condition {
                bind_in_place(c, &left.schema.concat(&right.schema), outer)?;
            }
            match method {
                JoinMethod::NestedLoop => {}
                JoinMethod::Hash {
                    left_key,
                    right_key,
                }
                | JoinMethod::Merge {
                    left_key,
                    right_key,
                } => {
                    bind_in_place(left_key, &left.schema, outer)?;
                    bind_in_place(right_key, &right.schema, outer)?;
                }
                JoinMethod::IndexNestedLoop { outer_key, .. } => {
                    bind_in_place(outer_key, &left.schema, outer)?;
                }
            }
        }
        PlanNode::Aggregate {
            input,
            group_by,
            calls,
            ..
        } => {
            bind_plan(input, outer)?;
            for g in group_by {
                bind_in_place(g, &input.schema, outer)?;
            }
            for c in calls {
                if let Some(arg) = &mut c.arg {
                    bind_in_place(arg, &input.schema, outer)?;
                }
            }
        }
        PlanNode::Sort { input, keys } => {
            bind_plan(input, outer)?;
            for k in keys {
                match &mut k.key {
                    OrderKey::Expr(e) => bind_in_place(e, &input.schema, outer)?,
                    OrderKey::Ordinal(n) => {
                        if *n > input.schema.cols.len() {
                            return Err(DbError::Runtime("ORDER BY ordinal out of range".into()));
                        }
                    }
                }
            }
        }
        PlanNode::Limit {
            input,
            limit,
            offset,
        } => {
            bind_plan(input, outer)?;
            for e in [limit, offset].into_iter().flatten() {
                bind_in_place(e, &empty, outer)?;
            }
        }
        PlanNode::Union { left, right, .. } => {
            bind_plan(left, outer)?;
            bind_plan(right, outer)?;
        }
    }
    Ok(())
}
