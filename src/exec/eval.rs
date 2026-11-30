#![allow(clippy::too_many_arguments)]
use crate::engine::Database;
use crate::error::{DbError, DbResult};
use crate::plan::Schema;
use crate::sql::ast::{BinaryOp, Expr, UnaryOp};
use crate::storage::vfs::Vfs;
use crate::types::{sql_cmp, DataType, Truth, Value};

use std::cmp::Ordering;

pub struct Scope {
    pub schema: Schema,
    pub row: Vec<Value>,
}

pub fn eval<V: Vfs>(
    db: &mut Database<V>,
    expr: &Expr,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
    params: &[Value],
) -> DbResult<Value> {
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Parameter(i) => params
            .get(*i)
            .cloned()
            .ok_or_else(|| DbError::Runtime(format!("missing parameter {}", i + 1))),
        Expr::Column { table, name } => resolve_column(schema, row, table.as_deref(), name, outer),
        Expr::Unary { op, expr } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            match op {
                UnaryOp::Not => Ok(v.truth().not().to_value()),
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    other => match number(&other) {
                        Some(Num::Int(i)) => Ok(Value::Integer(-i)),
                        Some(Num::Real(f)) => Ok(Value::Real(-f)),
                        None => Err(DbError::Runtime(format!(
                            "cannot negate {}",
                            other.type_name()
                        ))),
                    },
                },
                UnaryOp::Plus => Ok(v),
            }
        }
        Expr::Binary { op, left, right } => {
            eval_binary(db, *op, left, right, schema, row, outer, params)
        }
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } => {
            if *star || *distinct {
                return Err(DbError::Runtime(format!(
                    "aggregate function {name} used outside an aggregate query"
                )));
            }
            eval_function(db, name, args, schema, row, outer, params)
        }
        Expr::IsNull { expr, negated } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            Ok(Value::Boolean(v.is_null() != *negated))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            let lo = eval(db, low, schema, row, outer, params)?;
            let hi = eval(db, high, schema, row, outer, params)?;
            let a = sql_cmp(&v, &lo).map(|o| o != Ordering::Less);
            let b = sql_cmp(&v, &hi).map(|o| o != Ordering::Greater);
            let truth = match (a, b) {
                (Some(true), Some(true)) => Truth::True,
                (Some(false), _) | (_, Some(false)) => Truth::False,
                _ => Truth::Unknown,
            };
            Ok(if *negated { truth.not() } else { truth }.to_value())
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            let mut saw_null = v.is_null();
            let mut found = false;
            for item in list {
                let candidate = eval(db, item, schema, row, outer, params)?;
                match sql_cmp(&v, &candidate) {
                    Some(Ordering::Equal) => {
                        found = true;
                        break;
                    }
                    None => saw_null = true,
                    _ => {}
                }
            }
            let truth = if found {
                Truth::True
            } else if saw_null {
                Truth::Unknown
            } else {
                Truth::False
            };
            Ok(if *negated { truth.not() } else { truth }.to_value())
        }
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            let rows = run_subquery(db, query, params, schema, row, outer)?;
            let mut saw_null = v.is_null();
            let mut found = false;
            for r in &rows {
                let candidate = r.first().cloned().unwrap_or(Value::Null);
                match sql_cmp(&v, &candidate) {
                    Some(Ordering::Equal) => {
                        found = true;
                        break;
                    }
                    None => saw_null = true,
                    _ => {}
                }
            }
            let truth = if found {
                Truth::True
            } else if saw_null {
                Truth::Unknown
            } else {
                Truth::False
            };
            Ok(if *negated { truth.not() } else { truth }.to_value())
        }
        Expr::Exists { query, negated } => {
            let rows = run_subquery(db, query, params, schema, row, outer)?;
            Ok(Value::Boolean(rows.is_empty() == *negated))
        }
        Expr::ScalarSubquery(query) => {
            let rows = run_subquery(db, query, params, schema, row, outer)?;
            match rows.len() {
                0 => Ok(Value::Null),
                1 => Ok(rows[0].first().cloned().unwrap_or(Value::Null)),
                _ => Err(DbError::Runtime(
                    "scalar subquery returned more than one row".into(),
                )),
            }
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            let p = eval(db, pattern, schema, row, outer, params)?;
            match (&v, &p) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Text(pat)) => {
                    let m = like_match(s, pat);
                    Ok(Value::Boolean(m != *negated))
                }
                _ => Ok(Value::Boolean(*negated)),
            }
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            let operand = match operand {
                Some(o) => Some(eval(db, o, schema, row, outer, params)?),
                None => None,
            };
            for (when, then) in whens {
                let w = eval(db, when, schema, row, outer, params)?;
                let matched = match &operand {
                    Some(o) => sql_cmp(o, &w) == Some(Ordering::Equal),
                    None => w.truth() == Truth::True,
                };
                if matched {
                    return eval(db, then, schema, row, outer, params);
                }
            }
            match otherwise {
                Some(e) => eval(db, e, schema, row, outer, params),
                None => Ok(Value::Null),
            }
        }
        Expr::Cast { expr, ty } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            ty.cast(&v)
        }
    }
}

fn run_subquery<V: Vfs>(
    db: &mut Database<V>,
    query: &crate::sql::ast::Select,
    params: &[Value],
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
) -> DbResult<Vec<Vec<Value>>> {
    let mut scopes = Vec::with_capacity(outer.len() + 1);
    scopes.push(Scope {
        schema: schema.clone(),
        row: row.to_vec(),
    });
    scopes.extend(outer.iter().map(|s| Scope {
        schema: s.schema.clone(),
        row: s.row.clone(),
    }));
    db.subquery_rows(query, params, &scopes)
}

fn eval_binary<V: Vfs>(
    db: &mut Database<V>,
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
    params: &[Value],
) -> DbResult<Value> {
    if op == BinaryOp::And || op == BinaryOp::Or {
        let l = eval(db, left, schema, row, outer, params)?;
        let lt = l.truth();
        if op == BinaryOp::And && lt == Truth::False {
            return Ok(Value::Boolean(false));
        }
        if op == BinaryOp::Or && lt == Truth::True {
            return Ok(Value::Boolean(true));
        }
        let r = eval(db, right, schema, row, outer, params)?;
        let rt = r.truth();
        let t = if op == BinaryOp::And {
            lt.and(rt)
        } else {
            lt.or(rt)
        };
        return Ok(t.to_value());
    }
    let l = eval(db, left, schema, row, outer, params)?;
    let r = eval(db, right, schema, row, outer, params)?;
    match op {
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let cmp = sql_cmp(&l, &r);
            let truth = match cmp {
                None => Truth::Unknown,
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
                        Truth::True
                    } else {
                        Truth::False
                    }
                }
            };
            Ok(truth.to_value())
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            arithmetic(op, &l, &r)
        }
        BinaryOp::Concat => {
            if l.is_null() || r.is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::Text(format!("{}{}", text_of(&l), text_of(&r))))
            }
        }
        _ => unreachable!(),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        other => other.to_string(),
    }
}

#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Real(f64),
}

fn number(v: &Value) -> Option<Num> {
    match v {
        Value::Integer(i) => Some(Num::Int(*i)),
        Value::Real(r) => Some(Num::Real(*r)),
        Value::Boolean(b) => Some(Num::Int(*b as i64)),
        Value::Text(s) => {
            if let Ok(i) = s.trim().parse::<i64>() {
                Some(Num::Int(i))
            } else {
                s.trim().parse::<f64>().ok().map(Num::Real)
            }
        }
        _ => None,
    }
}

fn arithmetic(op: BinaryOp, l: &Value, r: &Value) -> DbResult<Value> {
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    let (Some(a), Some(b)) = (number(l), number(r)) else {
        return Err(DbError::Runtime(
            "arithmetic requires numeric operands".into(),
        ));
    };
    let result = match (a, b) {
        (Num::Int(x), Num::Int(y)) => match op {
            BinaryOp::Add => x.checked_add(y).map(Value::Integer),
            BinaryOp::Sub => x.checked_sub(y).map(Value::Integer),
            BinaryOp::Mul => x.checked_mul(y).map(Value::Integer),
            BinaryOp::Div => {
                if y == 0 {
                    return Ok(Value::Null);
                }
                x.checked_div(y).map(Value::Integer)
            }
            BinaryOp::Mod => {
                if y == 0 {
                    return Ok(Value::Null);
                }
                x.checked_rem(y).map(Value::Integer)
            }
            _ => unreachable!(),
        }
        .unwrap_or_else(|| {
            let x = x as f64;
            let y = y as f64;
            Value::Real(match op {
                BinaryOp::Add => x + y,
                BinaryOp::Sub => x - y,
                BinaryOp::Mul => x * y,
                BinaryOp::Div => x / y,
                BinaryOp::Mod => x % y,
                _ => unreachable!(),
            })
        }),
        _ => {
            let x = match a {
                Num::Int(i) => i as f64,
                Num::Real(f) => f,
            };
            let y = match b {
                Num::Int(i) => i as f64,
                Num::Real(f) => f,
            };
            if (op == BinaryOp::Div || op == BinaryOp::Mod) && y == 0.0 {
                return Ok(Value::Null);
            }
            Value::Real(match op {
                BinaryOp::Add => x + y,
                BinaryOp::Sub => x - y,
                BinaryOp::Mul => x * y,
                BinaryOp::Div => x / y,
                BinaryOp::Mod => x % y,
                _ => unreachable!(),
            })
        }
    };
    Ok(result)
}

fn eval_function<V: Vfs>(
    db: &mut Database<V>,
    name: &str,
    args: &[Expr],
    schema: &Schema,
    row: &[Value],
    outer: &[Scope],
    params: &[Value],
) -> DbResult<Value> {
    let upper = name.to_ascii_uppercase();
    if matches!(upper.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX") {
        return Err(DbError::Runtime(format!(
            "aggregate {upper} is not valid in this context"
        )));
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval(db, a, schema, row, outer, params)?);
    }
    match upper.as_str() {
        "COALESCE" => Ok(vals
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(Value::Null)),
        "IFNULL" => {
            if vals.len() != 2 {
                return Err(DbError::Runtime("IFNULL takes 2 arguments".into()));
            }
            if vals[0].is_null() {
                Ok(vals[1].clone())
            } else {
                Ok(vals[0].clone())
            }
        }
        "NULLIF" => {
            if vals.len() != 2 {
                return Err(DbError::Runtime("NULLIF takes 2 arguments".into()));
            }
            if sql_cmp(&vals[0], &vals[1]) == Some(Ordering::Equal) {
                Ok(Value::Null)
            } else {
                Ok(vals[0].clone())
            }
        }
        "ABS" => match number(vals.first().unwrap_or(&Value::Null)) {
            Some(Num::Int(i)) => Ok(Value::Integer(i.abs())),
            Some(Num::Real(f)) => Ok(Value::Real(f.abs())),
            None => Ok(Value::Null),
        },
        "LENGTH" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Integer(s.chars().count() as i64)),
            Some(Value::Blob(b)) => Ok(Value::Integer(b.len() as i64)),
            Some(Value::Null) | None => Ok(Value::Null),
            Some(other) => Ok(Value::Integer(other.to_string().chars().count() as i64)),
        },
        "LOWER" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.to_lowercase())),
            Some(Value::Null) | None => Ok(Value::Null),
            Some(other) => Ok(Value::Text(other.to_string().to_lowercase())),
        },
        "UPPER" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.to_uppercase())),
            Some(Value::Null) | None => Ok(Value::Null),
            Some(other) => Ok(Value::Text(other.to_string().to_uppercase())),
        },
        "TYPEOF" => Ok(vals
            .first()
            .map(|v| Value::Text(v.type_name().to_ascii_lowercase()))
            .unwrap_or(Value::Null)),
        "SUBSTR" | "SUBSTRING" => {
            if vals.len() < 2 {
                return Err(DbError::Runtime("SUBSTR needs at least 2 arguments".into()));
            }
            let Value::Text(s) = &vals[0] else {
                return Ok(Value::Null);
            };
            let Some(start) = vals[1].as_i64() else {
                return Ok(Value::Null);
            };
            let chars: Vec<char> = s.chars().collect();
            let start = if start > 0 {
                (start - 1) as usize
            } else if start < 0 {
                (chars.len() as i64 + start).max(0) as usize
            } else {
                0
            };
            let len = if vals.len() >= 3 {
                vals[2].as_i64().unwrap_or(0).max(0) as usize
            } else {
                chars.len().saturating_sub(start)
            };
            let end = (start + len).min(chars.len());
            if start >= chars.len() {
                Ok(Value::Text(String::new()))
            } else {
                Ok(Value::Text(chars[start..end].iter().collect()))
            }
        }
        "ROUND" => {
            let Some(Num::Real(f)) = number(vals.first().unwrap_or(&Value::Null)) else {
                return Ok(vals.first().cloned().unwrap_or(Value::Null));
            };
            let digits = if vals.len() > 1 {
                vals[1].as_i64().unwrap_or(0).clamp(-15, 15)
            } else {
                0
            };
            let factor = 10f64.powi(digits as i32);
            Ok(Value::Real((f * factor).round() / factor))
        }
        other => Err(DbError::Runtime(format!("unknown function {other}"))),
    }
}

fn resolve_column(
    schema: &Schema,
    row: &[Value],
    table: Option<&str>,
    name: &str,
    outer: &[Scope],
) -> DbResult<Value> {
    let mut matches = Vec::new();
    for (i, c) in schema.cols.iter().enumerate() {
        if c.name.eq_ignore_ascii_case(name)
            && table
                .map(|t| {
                    c.table
                        .as_deref()
                        .is_some_and(|ct| ct.eq_ignore_ascii_case(t))
                })
                .unwrap_or(true)
        {
            matches.push(i);
        }
    }
    if matches.len() > 1 {
        return Err(DbError::Runtime(format!("ambiguous column {name}")));
    }
    if let Some(i) = matches.first() {
        return Ok(row.get(*i).cloned().unwrap_or(Value::Null));
    }
    for scope in outer {
        let mut found = Vec::new();
        for (i, c) in scope.schema.cols.iter().enumerate() {
            if c.name.eq_ignore_ascii_case(name)
                && table
                    .map(|t| {
                        c.table
                            .as_deref()
                            .is_some_and(|ct| ct.eq_ignore_ascii_case(t))
                    })
                    .unwrap_or(true)
            {
                found.push(i);
            }
        }
        if found.len() > 1 {
            return Err(DbError::Runtime(format!("ambiguous outer column {name}")));
        }
        if let Some(i) = found.first() {
            return Ok(scope.row.get(*i).cloned().unwrap_or(Value::Null));
        }
    }
    Err(DbError::Runtime(format!("no such column: {name}")))
}

pub fn like_match(text: &str, pattern: &str) -> bool {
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

pub fn compare_for_sort(a: &Value, b: &Value, asc: bool) -> Ordering {
    let mut ord = a.cmp(b);
    if !asc {
        ord = ord.reverse();
    }
    ord
}

pub fn cast_to_column(value: Value, ty: DataType) -> DbResult<Value> {
    ty.cast(&value)
}
