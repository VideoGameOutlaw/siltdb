//! Makes common table expressions visible inside expression subqueries.
//! Those are planned on their own, while the statement runs, so the
//! definitions they may refer to are copied into them up front.

use crate::sql::ast::{Cte, Expr, FromItem, Select, SelectItem, SetExpr};

/// Copy `select` so that each subquery in its expressions also carries the
/// WITH list of `select`, after which that list is in scope everywhere.
pub fn with_ctes_in_subqueries(select: &Select) -> Select {
    let mut out = select.clone();
    let all = out.with.clone();
    for (i, cte) in out.with.iter_mut().enumerate() {
        // A definition sees only the ones before it.
        visit_select(&mut cte.query, &all[..i]);
    }
    let with = std::mem::take(&mut out.with);
    visit_select(&mut out, &all);
    out.with = with;
    out
}

fn visit_select(select: &mut Select, ctes: &[Cte]) {
    for cte in &mut select.with {
        visit_select(&mut cte.query, ctes);
    }
    visit_set(&mut select.body, ctes);
    for item in &mut select.order_by {
        visit_expr(&mut item.expr, ctes);
    }
    for e in select.limit.iter_mut().chain(&mut select.offset) {
        visit_expr(e, ctes);
    }
}

fn visit_set(set: &mut SetExpr, ctes: &[Cte]) {
    match set {
        SetExpr::Union { left, right, .. } => {
            visit_set(left, ctes);
            visit_set(right, ctes);
        }
        SetExpr::Select(core) => {
            for item in &mut core.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    visit_expr(expr, ctes);
                }
            }
            for item in &mut core.from {
                visit_from(item, ctes);
            }
            for e in core
                .filter
                .iter_mut()
                .chain(&mut core.group_by)
                .chain(&mut core.having)
            {
                visit_expr(e, ctes);
            }
        }
    }
}

fn visit_from(item: &mut FromItem, ctes: &[Cte]) {
    match item {
        FromItem::Table { .. } => {}
        FromItem::Subquery { query, .. } => visit_select(query, ctes),
        FromItem::Join {
            left, right, on, ..
        } => {
            visit_from(left, ctes);
            visit_from(right, ctes);
            if let Some(on) = on {
                visit_expr(on, ctes);
            }
        }
    }
}

fn visit_expr(expr: &mut Expr, ctes: &[Cte]) {
    let inject = |q: &mut Select| {
        // The subquery's own definitions come later and win.
        q.with.splice(0..0, ctes.iter().cloned());
    };
    match expr {
        Expr::Literal(_) | Expr::Column { .. } | Expr::Slot { .. } | Expr::Parameter(_) => {}
        Expr::ScalarSubquery(q) | Expr::Exists { query: q, .. } => inject(q),
        Expr::InSubquery { expr, query, .. } => {
            inject(query);
            visit_expr(expr, ctes);
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            visit_expr(expr, ctes)
        }
        Expr::Binary { left, right, .. } => {
            visit_expr(left, ctes);
            visit_expr(right, ctes);
        }
        Expr::Function { args, .. } => args.iter_mut().for_each(|a| visit_expr(a, ctes)),
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_expr(expr, ctes);
            visit_expr(low, ctes);
            visit_expr(high, ctes);
        }
        Expr::InList { expr, list, .. } => {
            visit_expr(expr, ctes);
            list.iter_mut().for_each(|a| visit_expr(a, ctes));
        }
        Expr::Like { expr, pattern, .. } => {
            visit_expr(expr, ctes);
            visit_expr(pattern, ctes);
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            for e in operand.iter_mut().chain(otherwise) {
                visit_expr(e, ctes);
            }
            for (w, t) in whens {
                visit_expr(w, ctes);
                visit_expr(t, ctes);
            }
        }
    }
}
