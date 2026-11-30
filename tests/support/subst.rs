use super::*;
pub(super) fn substitute_outer(
    select: &Select,
    schema: &[(Option<String>, String)],
    row: &[Value],
) -> Select {
    Select {
        with: select
            .with
            .iter()
            .map(|c| Cte {
                name: c.name.clone(),
                columns: c.columns.clone(),
                query: Box::new(substitute_outer(&c.query, schema, row)),
            })
            .collect(),
        body: Box::new(subst_set(&select.body, schema, row)),
        order_by: select
            .order_by
            .iter()
            .map(|o| OrderItem {
                expr: subst_expr(&o.expr, schema, row),
                asc: o.asc,
            })
            .collect(),
        limit: select.limit.as_ref().map(|e| subst_expr(e, schema, row)),
        offset: select.offset.as_ref().map(|e| subst_expr(e, schema, row)),
    }
}

pub(super) fn subst_set(
    expr: &SetExpr,
    schema: &[(Option<String>, String)],
    row: &[Value],
) -> SetExpr {
    match expr {
        SetExpr::Select(core) => SetExpr::Select(Box::new(subst_core(core, schema, row))),
        SetExpr::Union { all, left, right } => SetExpr::Union {
            all: *all,
            left: Box::new(subst_set(left, schema, row)),
            right: Box::new(subst_set(right, schema, row)),
        },
    }
}

pub(super) fn subst_core(
    core: &SelectCore,
    schema: &[(Option<String>, String)],
    row: &[Value],
) -> SelectCore {
    SelectCore {
        distinct: core.distinct,
        projection: core
            .projection
            .iter()
            .map(|p| match p {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: subst_expr(expr, schema, row),
                    alias: alias.clone(),
                },
                SelectItem::Wildcard => SelectItem::Wildcard,
                SelectItem::QualifiedWildcard(t) => SelectItem::QualifiedWildcard(t.clone()),
            })
            .collect(),
        from: core
            .from
            .iter()
            .map(|f| subst_from(f, schema, row))
            .collect(),
        filter: core.filter.as_ref().map(|e| subst_expr(e, schema, row)),
        group_by: core
            .group_by
            .iter()
            .map(|e| subst_expr(e, schema, row))
            .collect(),
        having: core.having.as_ref().map(|e| subst_expr(e, schema, row)),
    }
}

pub(super) fn subst_from(
    item: &FromItem,
    schema: &[(Option<String>, String)],
    row: &[Value],
) -> FromItem {
    match item {
        FromItem::Table { name, alias } => FromItem::Table {
            name: name.clone(),
            alias: alias.clone(),
        },
        FromItem::Subquery { query, alias } => FromItem::Subquery {
            query: Box::new(substitute_outer(query, schema, row)),
            alias: alias.clone(),
        },
        FromItem::Join {
            left,
            right,
            kind,
            on,
        } => FromItem::Join {
            left: Box::new(subst_from(left, schema, row)),
            right: Box::new(subst_from(right, schema, row)),
            kind: *kind,
            on: on.as_ref().map(|e| subst_expr(e, schema, row)),
        },
    }
}

pub(super) fn subst_expr(expr: &Expr, schema: &[(Option<String>, String)], row: &[Value]) -> Expr {
    if let Expr::Column {
        table: Some(table),
        name,
    } = expr
    {
        let mut found = None;
        for (i, (t, n)) in schema.iter().enumerate() {
            if n.eq_ignore_ascii_case(name)
                && t.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(table))
            {
                if found.is_some() {
                    found = None;
                    break;
                }
                found = Some(i);
            }
        }
        if let Some(i) = found {
            if let Some(v) = row.get(i) {
                return Expr::Literal(v.clone());
            }
        }
    }
    match expr {
        Expr::Column { .. } | Expr::Slot { .. } | Expr::Literal(_) | Expr::Parameter(_) => {
            expr.clone()
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(subst_expr(expr, schema, row)),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(subst_expr(left, schema, row)),
            right: Box::new(subst_expr(right, schema, row)),
        },
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(|a| subst_expr(a, schema, row)).collect(),
            distinct: *distinct,
            star: *star,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(subst_expr(expr, schema, row)),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(subst_expr(expr, schema, row)),
            low: Box::new(subst_expr(low, schema, row)),
            high: Box::new(subst_expr(high, schema, row)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(subst_expr(expr, schema, row)),
            list: list.iter().map(|e| subst_expr(e, schema, row)).collect(),
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(subst_expr(expr, schema, row)),
            query: Box::new(substitute_outer(query, schema, row)),
            negated: *negated,
        },
        Expr::Exists { query, negated } => Expr::Exists {
            query: Box::new(substitute_outer(query, schema, row)),
            negated: *negated,
        },
        Expr::ScalarSubquery(query) => {
            Expr::ScalarSubquery(Box::new(substitute_outer(query, schema, row)))
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(subst_expr(expr, schema, row)),
            pattern: Box::new(subst_expr(pattern, schema, row)),
            negated: *negated,
        },
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|e| Box::new(subst_expr(e, schema, row))),
            whens: whens
                .iter()
                .map(|(a, b)| (subst_expr(a, schema, row), subst_expr(b, schema, row)))
                .collect(),
            otherwise: otherwise
                .as_ref()
                .map(|e| Box::new(subst_expr(e, schema, row))),
        },
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(subst_expr(expr, schema, row)),
            ty: *ty,
        },
    }
}

pub(super) fn cross(a: Src, b: Src) -> Src {
    let schema = cross_schema(&a.schema, &b.schema);
    let mut rows = Vec::new();
    for x in &a.rows {
        for y in &b.rows {
            let mut row = x.clone();
            row.extend(y.iter().cloned());
            rows.push(row);
        }
    }
    Src { schema, rows }
}

pub(super) fn cross_schema(
    a: &[(Option<String>, String)],
    b: &[(Option<String>, String)],
) -> Vec<(Option<String>, String)> {
    let mut s = a.to_vec();
    s.extend_from_slice(b);
    s
}

pub(super) fn collect_aggs(expr: &Expr, out: &mut Vec<AggCall>) -> Result<(), String> {
    match expr {
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } if matches!(
            name.to_ascii_uppercase().as_str(),
            "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"
        ) =>
        {
            let call = AggCall {
                func: name.to_ascii_lowercase(),
                arg: if *star {
                    None
                } else {
                    args.first().map(|a| a.to_string())
                },
                distinct: *distinct,
                star: *star,
            };
            if !out.contains(&call) {
                out.push(call);
            }
            Ok(())
        }
        Expr::Function { args, .. } => {
            for a in args {
                collect_aggs(a, out)?;
            }
            Ok(())
        }
        Expr::Unary { expr, .. } => collect_aggs(expr, out),
        Expr::Binary { left, right, .. } => {
            collect_aggs(left, out)?;
            collect_aggs(right, out)
        }
        Expr::IsNull { expr, .. } => collect_aggs(expr, out),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_aggs(expr, out)?;
            collect_aggs(low, out)?;
            collect_aggs(high, out)
        }
        Expr::InList { expr, list, .. } => {
            collect_aggs(expr, out)?;
            for e in list {
                collect_aggs(e, out)?;
            }
            Ok(())
        }
        Expr::Like { expr, pattern, .. } => {
            collect_aggs(expr, out)?;
            collect_aggs(pattern, out)
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            if let Some(o) = operand {
                collect_aggs(o, out)?;
            }
            for (a, b) in whens {
                collect_aggs(a, out)?;
                collect_aggs(b, out)?;
            }
            if let Some(o) = otherwise {
                collect_aggs(o, out)?;
            }
            Ok(())
        }
        Expr::Cast { expr, .. } => collect_aggs(expr, out),
        _ => Ok(()),
    }
}

pub(super) fn like(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 0..p.len() {
        if p[i] == '%' {
            dp[i + 1][0] = dp[i][0];
        }
        for j in 0..t.len() {
            dp[i + 1][j + 1] = match p[i] {
                '%' => dp[i][j + 1] || dp[i + 1][j],
                '_' => dp[i][j],
                c => dp[i][j] && c == t[j],
            };
        }
    }
    dp[p.len()][t.len()]
}
