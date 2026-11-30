use super::*;

/// Above this many rows on both sides, sort-merge replaces the hash join.
const MERGE_ROWS: f64 = 400.0;

pub(super) fn choose_method(
    left: &Plan,
    right: &Plan,
    cond: Option<&Expr>,
    kind: JoinKind,
    catalog: &Catalog,
) -> JoinMethod {
    let Some(cond) = cond else {
        return JoinMethod::NestedLoop;
    };
    if let Some((lk, rk)) = equi_pair(cond, &left.schema, &right.schema) {
        if let PlanNode::Scan { table, alias, .. } = &right.node {
            if let Some(col) = column_of(&rk, Some(alias)) {
                if let Some(t) = catalog.table(table) {
                    if let Some(idx) = t
                        .indexes
                        .iter()
                        .find(|i| {
                            i.columns
                                .first()
                                .map(|c| c.eq_ignore_ascii_case(&col))
                                .unwrap_or(false)
                        })
                        .filter(|_| {
                            // An index probe costs about as much as hashing a
                            // few rows, so probing has to skip most of the table.
                            left.est_rows <= 64.0 || left.est_rows * 4.0 <= right.est_rows
                        })
                    {
                        return JoinMethod::IndexNestedLoop {
                            index: idx.name.clone(),
                            outer_key: lk,
                            inner_column: col,
                        };
                    }
                }
            }
        }
        if kind == JoinKind::Inner && left.est_rows > MERGE_ROWS && right.est_rows > MERGE_ROWS {
            return JoinMethod::Merge {
                left_key: lk,
                right_key: rk,
            };
        }
        return JoinMethod::Hash {
            left_key: lk,
            right_key: rk,
        };
    }
    JoinMethod::NestedLoop
}

pub(super) fn equi_pair(cond: &Expr, left: &Schema, right: &Schema) -> Option<(Expr, Expr)> {
    for c in conjuncts(cond) {
        if let Expr::Binary {
            op: BinaryOp::Eq,
            left: l,
            right: r,
        } = &c
        {
            let lrefs = refs_of(l, std::slice::from_ref(left));
            let rrefs = refs_of(r, std::slice::from_ref(right));
            if lrefs != 0 && rrefs != 0 {
                return Some(((**l).clone(), (**r).clone()));
            }
            let lrefs = refs_of(l, std::slice::from_ref(right));
            let rrefs = refs_of(r, std::slice::from_ref(left));
            if lrefs != 0 && rrefs != 0 {
                return Some(((**r).clone(), (**l).clone()));
            }
        }
    }
    None
}

/// Estimated number of distinct values of a join key: from statistics, from a
/// unique index, or a tenth of the rows.
pub(super) fn distinct_keys<V: Vfs>(
    plan: &Plan,
    key: &Expr,
    catalog: &Catalog,
    storage: &Storage<V>,
) -> f64 {
    let guess = (plan.est_rows / 10.0).max(1.0);
    let PlanNode::Scan { table, alias, .. } = &plan.node else {
        return guess;
    };
    let (Some(col), Some(t)) = (column_of(key, Some(alias)), catalog.table(table)) else {
        return guess;
    };
    if let Some(st) = catalog.stats.get(&(t.name.clone(), col.clone())) {
        return (st.ndv as f64).max(1.0);
    }
    let unique = t
        .indexes
        .iter()
        .any(|i| i.unique && i.columns.len() == 1 && i.columns[0].eq_ignore_ascii_case(&col));
    if unique {
        table_rows(storage, t).max(1.0)
    } else {
        guess
    }
}

pub(super) fn column_of(expr: &Expr, table: Option<&str>) -> Option<String> {
    if let Expr::Column { table: t, name } = expr {
        if table.is_none()
            || t.as_deref()
                .is_none_or(|x| table.is_some_and(|y| x.eq_ignore_ascii_case(y)))
        {
            return Some(name.clone());
        }
    }
    None
}

pub(super) fn join_cost(joined: &Plan, prev: &Plan, leaf: &Plan) -> f64 {
    match &joined.node {
        PlanNode::Join {
            method: JoinMethod::IndexNestedLoop { .. },
            ..
        } => prev.est_rows * 2.0 + joined.est_rows,
        _ => joined.est_rows + prev.est_rows + leaf.est_rows,
    }
}
