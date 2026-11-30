mod subst;
use siltdb::sql::ast::*;
use siltdb::types::{encode_row, sql_cmp, truth_of, Value};
use subst::{collect_aggs, cross, cross_schema, like, substitute_outer};

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

pub struct RefTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

pub struct Reference {
    pub tables: HashMap<String, RefTable>,
}

#[derive(Clone)]
struct Src {
    schema: Vec<(Option<String>, String)>,
    rows: Vec<Vec<Value>>,
}

enum RefSortKey {
    Ordinal(usize),
    Hidden(usize),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AggCall {
    func: String,
    arg: Option<String>,
    distinct: bool,
    star: bool,
}

impl Reference {
    pub fn new() -> Self {
        Reference {
            tables: HashMap::new(),
        }
    }

    pub fn add_table(&mut self, name: &str, columns: &[&str], rows: Vec<Vec<Value>>) {
        self.tables.insert(
            name.to_ascii_lowercase(),
            RefTable {
                columns: columns.iter().map(|c| c.to_string()).collect(),
                rows,
            },
        );
    }

    pub fn run(&self, select: &Select) -> Result<Vec<Vec<Value>>, String> {
        if !select.with.is_empty() {
            return Err("reference evaluator does not implement CTEs".into());
        }
        let (mut rows, specs, hidden_count) = if select.order_by.is_empty() {
            (self.set_expr(&select.body)?, Vec::new(), 0usize)
        } else if let SetExpr::Select(core) = &*select.body {
            let mut core2 = (**core).clone();
            let mut specs = Vec::new();
            let mut hidden = 0usize;
            for (i, item) in select.order_by.iter().enumerate() {
                if let Expr::Literal(Value::Integer(n)) = &item.expr {
                    specs.push(RefSortKey::Ordinal(*n as usize));
                } else {
                    core2.projection.push(SelectItem::Expr {
                        expr: item.expr.clone(),
                        alias: Some(format!("\u{1}ref_order_{i}")),
                    });
                    specs.push(RefSortKey::Hidden(hidden));
                    hidden += 1;
                }
            }
            (self.core(&core2)?, specs, hidden)
        } else {
            let rows = self.set_expr(&select.body)?;
            let schema = self.unknown_schema(&rows);
            let mut specs = Vec::new();
            for item in &select.order_by {
                if let Expr::Literal(Value::Integer(n)) = &item.expr {
                    specs.push(RefSortKey::Ordinal(*n as usize));
                } else {
                    let _ = &schema;
                    specs.push(RefSortKey::Expr(item.expr.clone()));
                }
            }
            (rows, specs, 0)
        };
        if !specs.is_empty() {
            let output_len = rows.first().map(|r| r.len()).unwrap_or(0);
            let hidden_start = output_len.saturating_sub(hidden_count);
            let schema = self.unknown_schema(&rows);
            let mut keyed = Vec::new();
            for row in rows {
                let mut keys = Vec::new();
                for spec in &specs {
                    let v = match spec {
                        RefSortKey::Ordinal(n) => row
                            .get(n.saturating_sub(1))
                            .cloned()
                            .ok_or_else(|| "ordinal out of range".to_string())?,
                        RefSortKey::Hidden(i) => row
                            .get(hidden_start + *i)
                            .cloned()
                            .ok_or_else(|| "hidden order column missing".to_string())?,
                        RefSortKey::Expr(e) => self.eval(e, &schema, &row, &[])?,
                    };
                    keys.push(v);
                }
                keyed.push((keys, row));
            }
            keyed.sort_by(|a, b| {
                for (i, item) in select.order_by.iter().enumerate() {
                    let mut ord = a.0[i].cmp(&b.0[i]);
                    if !item.asc {
                        ord = ord.reverse();
                    }
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            rows = keyed.into_iter().map(|(_, r)| r).collect();
            if hidden_count > 0 {
                for row in &mut rows {
                    row.truncate(hidden_start);
                }
            }
        }
        let offset = match &select.offset {
            Some(Expr::Literal(Value::Integer(n))) => (*n).max(0) as usize,
            Some(_) => 0,
            None => 0,
        };
        let limit = match &select.limit {
            Some(Expr::Literal(Value::Integer(n))) => Some((*n).max(0) as usize),
            Some(_) => None,
            None => None,
        };
        Ok(rows
            .into_iter()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    fn set_expr(&self, expr: &SetExpr) -> Result<Vec<Vec<Value>>, String> {
        match expr {
            SetExpr::Select(core) => self.core(core),
            SetExpr::Union { all, left, right } => {
                let mut rows = self.set_expr(left)?;
                rows.extend(self.set_expr(right)?);
                if !*all {
                    let mut seen = HashSet::new();
                    rows.retain(|r| seen.insert(encode_row(r)));
                }
                Ok(rows)
            }
        }
    }

    fn core(&self, core: &SelectCore) -> Result<Vec<Vec<Value>>, String> {
        let mut src = self.from(&core.from)?;
        if let Some(filter) = &core.filter {
            let mut kept = Vec::new();
            for row in src.rows {
                if truth_of(&self.eval(filter, &src.schema, &row, &[])?) {
                    kept.push(row);
                }
            }
            src.rows = kept;
        }
        let mut calls = Vec::new();
        let items = self.projection(&core.projection, &src.schema)?;
        for (e, _) in &items {
            collect_aggs(e, &mut calls)?;
        }
        if let Some(h) = &core.having {
            collect_aggs(h, &mut calls)?;
        }
        let grouped = !core.group_by.is_empty() || !calls.is_empty();
        let rows = if grouped {
            let mut groups: BTreeMap<Vec<Value>, Vec<Vec<Value>>> = BTreeMap::new();
            if core.group_by.is_empty() {
                groups.insert(Vec::new(), src.rows.clone());
            } else {
                for row in &src.rows {
                    let mut key = Vec::new();
                    for g in &core.group_by {
                        key.push(self.eval(g, &src.schema, row, &[])?);
                    }
                    groups.entry(key).or_default().push(row.clone());
                }
            }
            let mut out = Vec::new();
            for group in groups.values() {
                let first = group
                    .first()
                    .cloned()
                    .unwrap_or_else(|| vec![Value::Null; src.schema.len()]);
                let mut env = Vec::new();
                for call in &calls {
                    let value = self.aggregate(call, group, &src.schema)?;
                    env.push((call.clone(), value));
                }
                if let Some(h) = &core.having {
                    if !truth_of(&self.eval(h, &src.schema, &first, &env)?) {
                        continue;
                    }
                }
                let mut row = Vec::new();
                for (e, _) in &items {
                    row.push(self.eval(e, &src.schema, &first, &env)?);
                }
                out.push(row);
            }
            out
        } else {
            let mut out = Vec::new();
            for row in &src.rows {
                let mut projected = Vec::new();
                for (e, _) in &items {
                    projected.push(self.eval(e, &src.schema, row, &[])?);
                }
                out.push(projected);
            }
            out
        };
        if core.distinct {
            let mut seen = HashSet::new();
            return Ok(rows
                .into_iter()
                .filter(|r| seen.insert(encode_row(r)))
                .collect());
        }
        Ok(rows)
    }

    fn from(&self, items: &[FromItem]) -> Result<Src, String> {
        if items.is_empty() {
            return Ok(Src {
                schema: Vec::new(),
                rows: vec![Vec::new()],
            });
        }
        let mut src = self.source_item(&items[0])?;
        for item in &items[1..] {
            let right = self.source_item(item)?;
            src = cross(src, right);
        }
        Ok(src)
    }

    fn source_item(&self, item: &FromItem) -> Result<Src, String> {
        match item {
            FromItem::Table { name, alias } => {
                let t = self
                    .tables
                    .get(&name.to_ascii_lowercase())
                    .ok_or_else(|| format!("no such table {name}"))?;
                let qual = alias.clone().unwrap_or_else(|| name.to_ascii_lowercase());
                Ok(Src {
                    schema: t
                        .columns
                        .iter()
                        .map(|c| (Some(qual.clone()), c.clone()))
                        .collect(),
                    rows: t.rows.clone(),
                })
            }
            FromItem::Subquery { query, alias } => {
                let rows = self.run(query)?;
                let n = rows.first().map(|r| r.len()).unwrap_or(0);
                Ok(Src {
                    schema: (0..n)
                        .map(|i| (Some(alias.clone()), format!("c{i}")))
                        .collect(),
                    rows,
                })
            }
            FromItem::Join {
                left,
                right,
                kind,
                on,
            } => {
                let l = self.source_item(left)?;
                let r = self.source_item(right)?;
                let combined = cross_schema(&l.schema, &r.schema);
                let mut rows = Vec::new();
                for lr in &l.rows {
                    let mut matched = false;
                    for rr in &r.rows {
                        let mut row = lr.clone();
                        row.extend(rr.iter().cloned());
                        let ok = match on {
                            Some(cond) => truth_of(&self.eval(cond, &combined, &row, &[])?),
                            None => true,
                        };
                        if ok {
                            matched = true;
                            rows.push(row);
                        }
                    }
                    if !matched && *kind == JoinKind::Left {
                        let mut row = lr.clone();
                        row.resize(row.len() + r.schema.len(), Value::Null);
                        rows.push(row);
                    }
                }
                Ok(Src {
                    schema: combined,
                    rows,
                })
            }
        }
    }

    fn projection(
        &self,
        items: &[SelectItem],
        schema: &[(Option<String>, String)],
    ) -> Result<Vec<(Expr, String)>, String> {
        let mut out = Vec::new();
        for item in items {
            match item {
                SelectItem::Wildcard => {
                    for (t, n) in schema {
                        out.push((
                            Expr::Column {
                                table: t.clone(),
                                name: n.clone(),
                            },
                            n.clone(),
                        ));
                    }
                }
                SelectItem::QualifiedWildcard(t) => {
                    for (qt, n) in schema {
                        if qt.as_deref() == Some(t.as_str()) {
                            out.push((
                                Expr::Column {
                                    table: qt.clone(),
                                    name: n.clone(),
                                },
                                n.clone(),
                            ));
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let name = alias.clone().unwrap_or_else(|| match expr {
                        Expr::Column { name, .. } => name.clone(),
                        other => other.to_string(),
                    });
                    out.push((expr.clone(), name));
                }
            }
        }
        Ok(out)
    }

    fn aggregate(
        &self,
        call: &AggCall,
        rows: &[Vec<Value>],
        schema: &[(Option<String>, String)],
    ) -> Result<Value, String> {
        let mut seen = HashSet::new();
        let mut values = Vec::new();
        for row in rows {
            let v = match &call.arg {
                Some(text) => {
                    let expr = siltdb::sql::parse_expression(text).map_err(|e| e.to_string())?;
                    self.eval(&expr, schema, row, &[])?
                }
                None => Value::Boolean(true),
            };
            if v.is_null() {
                continue;
            }
            if call.distinct {
                let mut enc = Vec::new();
                v.encode_into(&mut enc);
                if !seen.insert(enc) {
                    continue;
                }
            }
            values.push(v);
        }
        match call.func.as_str() {
            "count" => Ok(Value::Integer(values.len() as i64)),
            "sum" => {
                if values.is_empty() {
                    return Ok(Value::Null);
                }
                let mut int_sum = 0i128;
                let mut real_sum = 0.0f64;
                let mut real = false;
                for v in &values {
                    match v {
                        Value::Integer(i) => int_sum += *i as i128,
                        Value::Real(f) => {
                            real = true;
                            real_sum += f;
                        }
                        Value::Boolean(b) => int_sum += *b as i128,
                        _ => return Err("sum of non-number".into()),
                    }
                }
                if real {
                    Ok(Value::Real(real_sum + int_sum as f64))
                } else if int_sum >= i64::MIN as i128 && int_sum <= i64::MAX as i128 {
                    Ok(Value::Integer(int_sum as i64))
                } else {
                    Ok(Value::Real(int_sum as f64))
                }
            }
            "avg" => {
                if values.is_empty() {
                    return Ok(Value::Null);
                }
                let mut sum = 0.0;
                for v in &values {
                    sum += v.as_f64().ok_or("avg of non-number")?;
                }
                Ok(Value::Real(sum / values.len() as f64))
            }
            "min" => Ok(values.into_iter().min().unwrap_or(Value::Null)),
            "max" => Ok(values.into_iter().max().unwrap_or(Value::Null)),
            other => Err(format!("unknown aggregate {other}")),
        }
    }

    fn unknown_schema(&self, rows: &[Vec<Value>]) -> Vec<(Option<String>, String)> {
        let n = rows.first().map(|r| r.len()).unwrap_or(0);
        (0..n).map(|i| (None, format!("c{i}"))).collect()
    }

    fn eval(
        &self,
        expr: &Expr,
        schema: &[(Option<String>, String)],
        row: &[Value],
        agg: &[(AggCall, Value)],
    ) -> Result<Value, String> {
        match expr {
            Expr::Slot { .. } => unreachable!("the parser never produces slots"),
            Expr::Literal(v) => Ok(v.clone()),
            Expr::Parameter(_) => Err("parameters not supported in reference".into()),
            Expr::Column { table, name } => {
                let mut found = None;
                for (i, (t, n)) in schema.iter().enumerate() {
                    if n.eq_ignore_ascii_case(name)
                        && table.as_deref().is_none_or(|q| t.as_deref() == Some(q))
                    {
                        if found.is_some() {
                            return Err(format!("ambiguous column {name}"));
                        }
                        found = Some(i);
                    }
                }
                found
                    .and_then(|i| row.get(i).cloned())
                    .ok_or_else(|| format!("no such column {name}"))
            }
            Expr::Unary { op, expr } => {
                let v = self.eval(expr, schema, row, agg)?;
                match op {
                    UnaryOp::Not => Ok(v.truth().not().to_value()),
                    UnaryOp::Neg => match v {
                        Value::Null => Ok(Value::Null),
                        Value::Integer(i) => Ok(Value::Integer(-i)),
                        Value::Real(f) => Ok(Value::Real(-f)),
                        _ => Err("bad negation".into()),
                    },
                    UnaryOp::Plus => Ok(v),
                }
            }
            Expr::Binary { op, left, right } => {
                if *op == BinaryOp::And || *op == BinaryOp::Or {
                    let l = self.eval(left, schema, row, agg)?.truth();
                    let r = self.eval(right, schema, row, agg)?.truth();
                    return Ok(if *op == BinaryOp::And {
                        l.and(r)
                    } else {
                        l.or(r)
                    }
                    .to_value());
                }
                let l = self.eval(left, schema, row, agg)?;
                let r = self.eval(right, schema, row, agg)?;
                match op {
                    BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge => {
                        let t = match sql_cmp(&l, &r) {
                            None => siltdb::types::Truth::Unknown,
                            Some(o) => {
                                let ok = match op {
                                    BinaryOp::Eq => o == Ordering::Equal,
                                    BinaryOp::Ne => o != Ordering::Equal,
                                    BinaryOp::Lt => o == Ordering::Less,
                                    BinaryOp::Le => o != Ordering::Greater,
                                    BinaryOp::Gt => o == Ordering::Greater,
                                    BinaryOp::Ge => o != Ordering::Less,
                                    _ => unreachable!(),
                                };
                                if ok {
                                    siltdb::types::Truth::True
                                } else {
                                    siltdb::types::Truth::False
                                }
                            }
                        };
                        Ok(t.to_value())
                    }
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod => {
                        if l.is_null() || r.is_null() {
                            return Ok(Value::Null);
                        }
                        let (Value::Integer(a), Value::Integer(b)) = (&l, &r) else {
                            return Err("reference arithmetic expects integers".into());
                        };
                        Ok(match op {
                            BinaryOp::Add => Value::Integer(a + b),
                            BinaryOp::Sub => Value::Integer(a - b),
                            BinaryOp::Mul => Value::Integer(a * b),
                            BinaryOp::Div => {
                                if *b == 0 {
                                    Value::Null
                                } else {
                                    Value::Integer(a / b)
                                }
                            }
                            BinaryOp::Mod => {
                                if *b == 0 {
                                    Value::Null
                                } else {
                                    Value::Integer(a % b)
                                }
                            }
                            _ => unreachable!(),
                        })
                    }
                    BinaryOp::Concat => Ok(Value::Text(format!("{l}{r}"))),
                    _ => Err("operator not supported".into()),
                }
            }
            Expr::Function {
                name,
                args,
                distinct,
                star,
            } => {
                let upper = name.to_ascii_uppercase();
                if matches!(upper.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX") {
                    let call = AggCall {
                        func: upper.to_ascii_lowercase(),
                        arg: if *star {
                            None
                        } else {
                            args.first().map(|a| a.to_string())
                        },
                        distinct: *distinct,
                        star: *star,
                    };
                    for (c, v) in agg {
                        if *c == call {
                            return Ok(v.clone());
                        }
                    }
                    return Err(format!("aggregate {name} outside group"));
                }
                match upper.as_str() {
                    "LOWER" => Ok(Value::Text(
                        self.eval(&args[0], schema, row, agg)?
                            .to_string()
                            .to_lowercase(),
                    )),
                    "UPPER" => Ok(Value::Text(
                        self.eval(&args[0], schema, row, agg)?
                            .to_string()
                            .to_uppercase(),
                    )),
                    "LENGTH" => Ok(Value::Integer(
                        self.eval(&args[0], schema, row, agg)?.to_string().len() as i64,
                    )),
                    _ => Err(format!("function {name} not in reference")),
                }
            }
            Expr::IsNull { expr, negated } => Ok(Value::Boolean(
                self.eval(expr, schema, row, agg)?.is_null() != *negated,
            )),
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let v = self.eval(expr, schema, row, agg)?;
                let lo = self.eval(low, schema, row, agg)?;
                let hi = self.eval(high, schema, row, agg)?;
                let a = sql_cmp(&v, &lo);
                let b = sql_cmp(&v, &hi);
                let t = match (a, b) {
                    (Some(x), Some(y)) if x != Ordering::Less && y != Ordering::Greater => {
                        siltdb::types::Truth::True
                    }
                    (Some(Ordering::Less), _) | (Some(Ordering::Greater), _) => {
                        siltdb::types::Truth::False
                    }
                    (_, Some(Ordering::Less)) | (_, Some(Ordering::Greater)) => {
                        siltdb::types::Truth::False
                    }
                    _ => siltdb::types::Truth::Unknown,
                };
                Ok(if *negated { t.not() } else { t }.to_value())
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let v = self.eval(expr, schema, row, agg)?;
                let mut unknown = v.is_null();
                let mut found = false;
                for e in list {
                    let c = self.eval(e, schema, row, agg)?;
                    match sql_cmp(&v, &c) {
                        Some(Ordering::Equal) => {
                            found = true;
                            break;
                        }
                        None => unknown = true,
                        _ => {}
                    }
                }
                let t = if found {
                    siltdb::types::Truth::True
                } else if unknown {
                    siltdb::types::Truth::Unknown
                } else {
                    siltdb::types::Truth::False
                };
                Ok(if *negated { t.not() } else { t }.to_value())
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => {
                let s = self.eval(expr, schema, row, agg)?;
                let p = self.eval(pattern, schema, row, agg)?;
                match (&s, &p) {
                    (Value::Text(s), Value::Text(p)) => Ok(Value::Boolean(like(s, p) != *negated)),
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    _ => Ok(Value::Boolean(false)),
                }
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => {
                let operand = match operand {
                    Some(o) => Some(self.eval(o, schema, row, agg)?),
                    None => None,
                };
                for (w, then) in whens {
                    let v = self.eval(w, schema, row, agg)?;
                    let hit = match &operand {
                        Some(o) => sql_cmp(o, &v) == Some(Ordering::Equal),
                        None => truth_of(&v),
                    };
                    if hit {
                        return self.eval(then, schema, row, agg);
                    }
                }
                match otherwise {
                    Some(o) => self.eval(o, schema, row, agg),
                    None => Ok(Value::Null),
                }
            }
            Expr::Cast { expr, ty } => {
                let v = self.eval(expr, schema, row, agg)?;
                ty.cast(&v).map_err(|e| e.to_string())
            }
            Expr::InSubquery {
                expr,
                query,
                negated,
            } => {
                let v = self.eval(expr, schema, row, agg)?;
                let q = substitute_outer(query, schema, row);
                let rows = self.run(&q)?;
                let mut unknown = v.is_null();
                let mut found = false;
                for r in &rows {
                    match sql_cmp(&v, r.first().unwrap_or(&Value::Null)) {
                        Some(Ordering::Equal) => {
                            found = true;
                            break;
                        }
                        None => unknown = true,
                        _ => {}
                    }
                }
                let t = if found {
                    siltdb::types::Truth::True
                } else if unknown {
                    siltdb::types::Truth::Unknown
                } else {
                    siltdb::types::Truth::False
                };
                Ok(if *negated { t.not() } else { t }.to_value())
            }
            Expr::Exists { query, negated } => {
                let q = substitute_outer(query, schema, row);
                let rows = self.run(&q)?;
                Ok(Value::Boolean(rows.is_empty() == *negated))
            }
            Expr::ScalarSubquery(query) => {
                let q = substitute_outer(query, schema, row);
                let rows = self.run(&q)?;
                match rows.len() {
                    0 => Ok(Value::Null),
                    1 => Ok(rows[0].first().cloned().unwrap_or(Value::Null)),
                    _ => Err("scalar subquery returned multiple rows".into()),
                }
            }
        }
    }
}
