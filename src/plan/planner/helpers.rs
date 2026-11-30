use super::*;

pub(super) fn resolve_projection_name(expr: &Expr, projection: &[SelectItem]) -> Option<String> {
    if projection
        .iter()
        .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        return None;
    }
    let output_names: Vec<String> = projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, alias } => {
                Some(alias.clone().unwrap_or_else(|| output_name(expr)))
            }
            _ => None,
        })
        .collect();
    let unique = |name: &str| {
        output_names
            .iter()
            .filter(|n| n.eq_ignore_ascii_case(name))
            .count()
            == 1
    };
    match expr {
        Expr::Column {
            table: Some(table),
            name,
        } => {
            let matches: Vec<&SelectItem> = projection
                .iter()
                .filter(|item| match item {
                    SelectItem::Expr {
                        expr:
                            Expr::Column {
                                table: Some(t),
                                name: n,
                            },
                        ..
                    } => t.eq_ignore_ascii_case(table) && n.eq_ignore_ascii_case(name),
                    _ => false,
                })
                .collect();
            if matches.len() == 1 {
                if let SelectItem::Expr { expr, alias } = matches[0] {
                    let name = alias.clone().unwrap_or_else(|| output_name(expr));
                    if unique(&name) {
                        return Some(name);
                    }
                }
            }
            None
        }
        Expr::Column { table: None, name } => {
            let mut found = None;
            let mut count = 0;
            for item in projection {
                if let SelectItem::Expr { expr, alias } = item {
                    let output = alias.clone().unwrap_or_else(|| output_name(expr));
                    if output.eq_ignore_ascii_case(name)
                        || alias
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(name))
                    {
                        count += 1;
                        found = Some(output);
                    }
                }
            }
            if count == 1 {
                found.filter(|n| unique(n))
            } else {
                None
            }
        }
        other => {
            let matches: Vec<&SelectItem> = projection
                .iter()
                .filter(|item| match item {
                    SelectItem::Expr { expr, .. } => same_expr(expr, other),
                    _ => false,
                })
                .collect();
            if matches.len() == 1 {
                if let SelectItem::Expr { expr, alias } = matches[0] {
                    let name = alias.clone().unwrap_or_else(|| output_name(expr));
                    if unique(&name) {
                        return Some(name);
                    }
                }
            }
            None
        }
    }
}

pub(super) fn contains_left_join(item: &FromItem) -> bool {
    match item {
        FromItem::Join {
            left, right, kind, ..
        } => *kind == JoinKind::Left || contains_left_join(left) || contains_left_join(right),
        _ => false,
    }
}

pub(super) fn renamed_schema(inner: &Schema, table: &str, columns: Option<&[String]>) -> Schema {
    Schema {
        cols: inner
            .cols
            .iter()
            .enumerate()
            .map(|(i, c)| ColMeta {
                table: Some(table.to_string()),
                name: columns
                    .and_then(|cols| cols.get(i).cloned())
                    .unwrap_or_else(|| c.name.clone()),
                ty: c.ty,
            })
            .collect(),
    }
}

pub(super) fn agg_schema(group_by: &[Expr], calls: &[AggCall]) -> Schema {
    let mut cols = Vec::new();
    for i in 0..group_by.len() {
        cols.push(ColMeta {
            table: None,
            name: format!("__g{i}"),
            ty: None,
        });
    }
    for i in 0..calls.len() {
        cols.push(ColMeta {
            table: None,
            name: format!("__a{i}"),
            ty: None,
        });
    }
    Schema { cols }
}

pub(super) fn projection_schema(items: &[Projection]) -> Schema {
    Schema {
        cols: items
            .iter()
            .map(|p| ColMeta {
                table: None,
                name: p.name.clone(),
                ty: None,
            })
            .collect(),
    }
}

pub(super) fn output_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        other => other.to_string(),
    }
}

pub(super) fn conjuncts(expr: &Expr) -> Vec<Expr> {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        other => vec![other.clone()],
    }
}

pub(super) fn and_all(parts: Vec<Expr>) -> Option<Expr> {
    let mut iter = parts.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| Expr::Binary {
        op: BinaryOp::And,
        left: Box::new(acc),
        right: Box::new(e),
    }))
}

pub(super) fn has_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"
    )
}

pub(super) fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, args, .. } => {
            has_aggregate_name(name) || args.iter().any(contains_aggregate)
        }
        Expr::Unary { expr, .. } => contains_aggregate(expr),
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::IsNull { expr, .. } => contains_aggregate(expr),
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::InSubquery { expr, .. } => contains_aggregate(expr),
        Expr::Like { expr, pattern, .. } => contains_aggregate(expr) || contains_aggregate(pattern),
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || whens
                    .iter()
                    .any(|(a, b)| contains_aggregate(a) || contains_aggregate(b))
                || otherwise.as_deref().is_some_and(contains_aggregate)
        }
        Expr::Cast { expr, .. } => contains_aggregate(expr),
        _ => false,
    }
}

pub(super) fn collect_aggregates(expr: &Expr, calls: &mut Vec<AggCall>) -> DbResult<()> {
    match expr {
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } if has_aggregate_name(name) => {
            if args.iter().any(contains_aggregate) {
                return Err(DbError::Runtime(
                    "nested aggregate functions are not supported".into(),
                ));
            }
            let func = match name.to_ascii_uppercase().as_str() {
                "COUNT" => AggFunc::Count,
                "SUM" => AggFunc::Sum,
                "AVG" => AggFunc::Avg,
                "MIN" => AggFunc::Min,
                "MAX" => AggFunc::Max,
                _ => unreachable!(),
            };
            let call = AggCall {
                func,
                arg: if *star {
                    None
                } else {
                    Some(
                        args.first()
                            .cloned()
                            .ok_or_else(|| DbError::Runtime(format!("{name} needs an argument")))?,
                    )
                },
                distinct: *distinct,
            };
            if *star && !args.is_empty() {
                return Err(DbError::Runtime("COUNT(*) takes no argument".into()));
            }
            if !calls.contains(&call) {
                calls.push(call);
            }
            Ok(())
        }
        Expr::Function { args, .. } => {
            for a in args {
                collect_aggregates(a, calls)?;
            }
            Ok(())
        }
        Expr::Unary { expr, .. } => collect_aggregates(expr, calls),
        Expr::Binary { left, right, .. } => {
            collect_aggregates(left, calls)?;
            collect_aggregates(right, calls)
        }
        Expr::IsNull { expr, .. } => collect_aggregates(expr, calls),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_aggregates(expr, calls)?;
            collect_aggregates(low, calls)?;
            collect_aggregates(high, calls)
        }
        Expr::InList { expr, list, .. } => {
            collect_aggregates(expr, calls)?;
            for e in list {
                collect_aggregates(e, calls)?;
            }
            Ok(())
        }
        Expr::InSubquery { expr, .. } => collect_aggregates(expr, calls),
        Expr::Like { expr, pattern, .. } => {
            collect_aggregates(expr, calls)?;
            collect_aggregates(pattern, calls)
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            if let Some(o) = operand {
                collect_aggregates(o, calls)?;
            }
            for (a, b) in whens {
                collect_aggregates(a, calls)?;
                collect_aggregates(b, calls)?;
            }
            if let Some(o) = otherwise {
                collect_aggregates(o, calls)?;
            }
            Ok(())
        }
        Expr::Cast { expr, .. } => collect_aggregates(expr, calls),
        _ => Ok(()),
    }
}

pub(super) fn same_expr(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (
            Expr::Column {
                table: ta,
                name: na,
            },
            Expr::Column {
                table: tb,
                name: nb,
            },
        ) => na.eq_ignore_ascii_case(nb) && (ta == tb || ta.is_none() || tb.is_none()),
        _ => a == b,
    }
}

pub(super) fn rewrite_aggregates(expr: &Expr, group_by: &[Expr], calls: &[AggCall]) -> Expr {
    if let Some(i) = group_by.iter().position(|g| same_expr(g, expr)) {
        return Expr::Column {
            table: None,
            name: format!("__g{i}"),
        };
    }
    if let Expr::Function {
        name,
        args,
        distinct,
        star,
    } = expr
    {
        if has_aggregate_name(name) {
            let func = match name.to_ascii_uppercase().as_str() {
                "COUNT" => AggFunc::Count,
                "SUM" => AggFunc::Sum,
                "AVG" => AggFunc::Avg,
                "MIN" => AggFunc::Min,
                "MAX" => AggFunc::Max,
                _ => unreachable!(),
            };
            let call = AggCall {
                func,
                arg: if *star { None } else { args.first().cloned() },
                distinct: *distinct,
            };
            if let Some(i) = calls.iter().position(|c| *c == call) {
                return Expr::Column {
                    table: None,
                    name: format!("__a{i}"),
                };
            }
        }
    }
    match expr {
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(rewrite_aggregates(left, group_by, calls)),
            right: Box::new(rewrite_aggregates(right, group_by, calls)),
        },
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_aggregates(a, group_by, calls))
                .collect(),
            distinct: *distinct,
            star: *star,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
            low: Box::new(rewrite_aggregates(low, group_by, calls)),
            high: Box::new(rewrite_aggregates(high, group_by, calls)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
            list: list
                .iter()
                .map(|e| rewrite_aggregates(e, group_by, calls))
                .collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
            pattern: Box::new(rewrite_aggregates(pattern, group_by, calls)),
            negated: *negated,
        },
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(rewrite_aggregates(o, group_by, calls))),
            whens: whens
                .iter()
                .map(|(a, b)| {
                    (
                        rewrite_aggregates(a, group_by, calls),
                        rewrite_aggregates(b, group_by, calls),
                    )
                })
                .collect(),
            otherwise: otherwise
                .as_ref()
                .map(|o| Box::new(rewrite_aggregates(o, group_by, calls))),
        },
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(rewrite_aggregates(expr, group_by, calls)),
            ty: *ty,
        },
        other => other.clone(),
    }
}

pub(super) fn refs_of(expr: &Expr, schemas: &[Schema]) -> usize {
    if contains_subquery(expr) {
        return 0;
    }
    let mut mask = 0usize;
    let mut ok = true;
    walk_columns(expr, &mut |table, name| {
        let mut found = 0usize;
        for (i, s) in schemas.iter().enumerate() {
            let matches = s.cols.iter().any(|c| {
                c.name.eq_ignore_ascii_case(name)
                    && table.as_deref().is_none_or(|t| {
                        c.table
                            .as_deref()
                            .is_some_and(|ct| ct.eq_ignore_ascii_case(t))
                    })
            });
            if matches {
                found += 1;
                mask |= 1 << i;
            }
        }
        if found == 0 {
            ok = false;
        }
    });
    if ok {
        mask
    } else {
        0
    }
}

pub(super) fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(_) => true,
        Expr::Unary { expr, .. } => contains_subquery(expr),
        Expr::Binary { left, right, .. } => contains_subquery(left) || contains_subquery(right),
        Expr::Function { args, .. } => args.iter().any(contains_subquery),
        Expr::IsNull { expr, .. } => contains_subquery(expr),
        Expr::Between {
            expr, low, high, ..
        } => contains_subquery(expr) || contains_subquery(low) || contains_subquery(high),
        Expr::InList { expr, list, .. } => {
            contains_subquery(expr) || list.iter().any(contains_subquery)
        }
        Expr::Like { expr, pattern, .. } => contains_subquery(expr) || contains_subquery(pattern),
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            operand.as_deref().is_some_and(contains_subquery)
                || whens
                    .iter()
                    .any(|(a, b)| contains_subquery(a) || contains_subquery(b))
                || otherwise.as_deref().is_some_and(contains_subquery)
        }
        Expr::Cast { expr, .. } => contains_subquery(expr),
        _ => false,
    }
}

pub(super) fn walk_columns(expr: &Expr, f: &mut impl FnMut(&Option<String>, &str)) {
    match expr {
        Expr::Column { table, name } => f(table, name),
        Expr::Unary { expr, .. } => walk_columns(expr, f),
        Expr::Binary { left, right, .. } => {
            walk_columns(left, f);
            walk_columns(right, f);
        }
        Expr::Function { args, .. } => {
            for a in args {
                walk_columns(a, f);
            }
        }
        Expr::IsNull { expr, .. } => walk_columns(expr, f),
        Expr::Between {
            expr, low, high, ..
        } => {
            walk_columns(expr, f);
            walk_columns(low, f);
            walk_columns(high, f);
        }
        Expr::InList { expr, list, .. } => {
            walk_columns(expr, f);
            for e in list {
                walk_columns(e, f);
            }
        }
        Expr::InSubquery { expr, .. } => walk_columns(expr, f),
        Expr::Like { expr, pattern, .. } => {
            walk_columns(expr, f);
            walk_columns(pattern, f);
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            if let Some(o) = operand {
                walk_columns(o, f);
            }
            for (a, b) in whens {
                walk_columns(a, f);
                walk_columns(b, f);
            }
            if let Some(o) = otherwise {
                walk_columns(o, f);
            }
        }
        Expr::Cast { expr, .. } => walk_columns(expr, f),
        _ => {}
    }
}

pub(super) fn predicate_selectivity(
    catalog: &Catalog,
    table: &TableSchema,
    expr: &Expr,
    params: &[Value],
) -> f64 {
    match expr {
        Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } => {
            if let Some((col, val)) = column_literal(left, right, table, params) {
                let st = catalog.stats.get(&(table.name.clone(), col));
                estimate_eq(st, &val)
            } else {
                0.1
            }
        }
        Expr::Binary {
            op: BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
            left,
            right,
        } => {
            if let Some((col, val)) = column_literal(left, right, table, params) {
                let st = catalog.stats.get(&(table.name.clone(), col));
                match expr {
                    Expr::Binary {
                        op: BinaryOp::Lt, ..
                    } => estimate_range(st, None, Some(&val)) * 0.9,
                    Expr::Binary {
                        op: BinaryOp::Le, ..
                    } => estimate_range(st, None, Some(&val)),
                    Expr::Binary {
                        op: BinaryOp::Gt, ..
                    } => 1.0 - estimate_range(st, None, Some(&val)),
                    _ => 1.0 - estimate_range(st, None, Some(&val)),
                }
            } else {
                0.333
            }
        }
        Expr::IsNull { expr, negated } => {
            if let Expr::Column { name, .. } = &**expr {
                if table.column_index(name).is_some() {
                    if let Some(st) = catalog.stats.get(&(table.name.clone(), name.clone())) {
                        let total = st.rows.saturating_add(st.nulls);
                        if total > 0 {
                            let null_fraction = st.nulls as f64 / total as f64;
                            return if *negated {
                                1.0 - null_fraction
                            } else {
                                null_fraction
                            };
                        }
                    }
                }
            }
            if *negated {
                0.9
            } else {
                0.1
            }
        }
        Expr::Between { negated: false, .. } => 0.25,
        Expr::InList {
            list,
            negated: false,
            ..
        } => (list.len() as f64 * 0.1).min(0.9),
        _ => 0.5,
    }
}

pub(super) fn column_literal(
    left: &Expr,
    right: &Expr,
    table: &TableSchema,
    params: &[Value],
) -> Option<(String, Value)> {
    if let (Expr::Column { name, .. }, Some(v)) = (left, literal_value(right, params)) {
        if table.column_index(name).is_some() {
            return Some((name.clone(), v));
        }
    }
    if let (Some(v), Expr::Column { name, .. }) = (literal_value(left, params), right) {
        if table.column_index(name).is_some() {
            return Some((name.clone(), v));
        }
    }
    None
}

pub(super) fn find_eq(
    preds: &[Expr],
    alias: &str,
    table: &TableSchema,
    col: &str,
    params: &[Value],
) -> Option<Value> {
    for p in preds {
        if let Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = p
        {
            if let Some((c, v)) = column_literal(left, right, table, params) {
                if c.eq_ignore_ascii_case(col) && matches_column(left, right, alias, col) {
                    return Some(v);
                }
            }
        }
    }
    None
}

pub(super) fn matches_column(a: &Expr, b: &Expr, alias: &str, col: &str) -> bool {
    for e in [a, b] {
        if let Expr::Column { table, name } = e {
            if name.eq_ignore_ascii_case(col)
                && table
                    .as_deref()
                    .is_none_or(|t| t.eq_ignore_ascii_case(alias))
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn find_range(
    preds: &[Expr],
    alias: &str,
    table: &TableSchema,
    col: &str,
    params: &[Value],
) -> Option<(Value, f64)> {
    for p in preds {
        if let Expr::Binary {
            op: op @ (BinaryOp::Gt | BinaryOp::Ge),
            left,
            right,
        } = p
        {
            if let Some((c, v)) = column_literal(left, right, table, params) {
                if c.eq_ignore_ascii_case(col) && matches_column(left, right, alias, col) {
                    let _ = op;
                    return Some((v, 0.333));
                }
            }
        }
    }
    None
}

pub(super) fn condition_for(
    preds: &[(Expr, usize)],
    prev_mask: usize,
    bit: usize,
    mask: usize,
) -> (Option<Expr>, Vec<usize>) {
    let mut conds = Vec::new();
    let mut used = Vec::new();
    for (i, (p, r)) in preds.iter().enumerate() {
        if *r != 0 && *r & !mask == 0 && *r & bit != 0 && *r & prev_mask != 0 {
            conds.push(p.clone());
            used.push(i);
        }
    }
    (and_all(conds), used)
}

pub(super) fn literal_value(expr: &Expr, params: &[Value]) -> Option<Value> {
    match expr {
        Expr::Literal(v) => Some(v.clone()),
        Expr::Parameter(i) => params.get(*i).cloned(),
        Expr::Cast { expr, ty } => literal_value(expr, params).and_then(|v| ty.cast(&v).ok()),
        _ => None,
    }
}
