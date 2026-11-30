#![allow(clippy::too_many_arguments)]
use crate::engine::{Database, SubqueryResult};
use crate::error::{DbError, DbResult};
use crate::plan::bind::lookup;
use crate::plan::Schema;
use crate::sql::ast::{BinaryOp, Expr, UnaryOp};
use crate::storage::vfs::Vfs;
use crate::types::{parse_real, sql_cmp, Truth, Value};

use std::cmp::Ordering;
use std::rc::Rc;

/// A row of an enclosing query, visible to a correlated subquery.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub schema: &'a Schema,
    pub row: &'a [Value],
}

pub fn eval<V: Vfs>(
    db: &mut Database<V>,
    expr: &Expr,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope<'_>],
    params: &[Value],
) -> DbResult<Value> {
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Parameter(i) => params
            .get(*i)
            .cloned()
            .ok_or_else(|| DbError::Runtime(format!("missing parameter {}", i + 1))),
        Expr::Slot { index, label } => row
            .get(*index)
            .cloned()
            .ok_or_else(|| DbError::Internal(format!("no value for column {label}"))),
        Expr::Column { table, name } => {
            resolve_column(db, schema, row, table.as_deref(), name, outer)
        }
        Expr::Unary { op, expr } => {
            let v = eval(db, expr, schema, row, outer, params)?;
            match op {
                UnaryOp::Not => Ok(v.truth().not().to_value()),
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    other => match number(&other) {
                        Some(Num::Int(i)) => Ok(match i.checked_neg() {
                            Some(n) => Value::Integer(n),
                            None => Value::Real(-(i as f64)),
                        }),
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
        Expr::Binary { .. } => eval_binary(db, expr, schema, row, outer, params),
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
            let mut saw_null = v.is_null() && !list.is_empty();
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
            let result = run_subquery(db, query, params, schema, row, outer)?;
            one_column(db, query)?;
            let truth = result.contains(&v);
            Ok(if *negated { truth.not() } else { truth }.to_value())
        }
        Expr::Exists { query, negated } => {
            let result = run_subquery(db, query, params, schema, row, outer)?;
            Ok(Value::Boolean(result.rows.is_empty() == *negated))
        }
        Expr::ScalarSubquery(query) => {
            let result = run_subquery(db, query, params, schema, row, outer)?;
            one_column(db, query)?;
            match &result.rows[..] {
                [] => Ok(Value::Null),
                [only] => Ok(only.first().cloned().unwrap_or(Value::Null)),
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
            if v.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            let m = like_match(&text_of(&v), &text_of(&p), None);
            Ok(Value::Boolean(m != *negated))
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
    outer: &[Scope<'_>],
) -> DbResult<Rc<SubqueryResult>> {
    let mut scopes = Vec::with_capacity(outer.len() + 1);
    scopes.push(Scope { schema, row });
    scopes.extend_from_slice(outer);
    db.subquery(query, params, &scopes)
}

fn one_column<V: Vfs>(db: &Database<V>, query: &crate::sql::ast::Select) -> DbResult<()> {
    match db.subquery_width(query) {
        Some(n) if n != 1 => Err(DbError::Runtime(format!(
            "subquery used as a value returns {n} columns, expected 1"
        ))),
        _ => Ok(()),
    }
}

/// Operator chains are left-deep. Walk down the left spine and combine on the
/// way back up in a loop, so a long chain costs no stack.
fn eval_binary<V: Vfs>(
    db: &mut Database<V>,
    expr: &Expr,
    schema: &Schema,
    row: &[Value],
    outer: &[Scope<'_>],
    params: &[Value],
) -> DbResult<Value> {
    let mut spine = Vec::new();
    let mut lowest = expr;
    while let Expr::Binary { op, left, right } = lowest {
        spine.push((*op, &**right));
        lowest = left;
    }
    let mut value = eval(db, lowest, schema, row, outer, params)?;
    for (op, right) in spine.into_iter().rev() {
        if op == BinaryOp::And || op == BinaryOp::Or {
            let l = value.truth();
            let decided = if op == BinaryOp::And {
                Truth::False
            } else {
                Truth::True
            };
            if l == decided {
                value = l.to_value();
                continue;
            }
            let r = eval(db, right, schema, row, outer, params)?.truth();
            value = if op == BinaryOp::And {
                l.and(r)
            } else {
                l.or(r)
            }
            .to_value();
        } else {
            let r = eval(db, right, schema, row, outer, params)?;
            value = apply(op, &value, &r)?;
        }
    }
    Ok(value)
}

fn apply(op: BinaryOp, l: &Value, r: &Value) -> DbResult<Value> {
    let ordering = |accept: fn(Ordering) -> bool| {
        Ok(match sql_cmp(l, r) {
            None => Value::Null,
            Some(o) => Value::Boolean(accept(o)),
        })
    };
    match op {
        BinaryOp::Eq => ordering(Ordering::is_eq),
        BinaryOp::Ne => ordering(Ordering::is_ne),
        BinaryOp::Lt => ordering(Ordering::is_lt),
        BinaryOp::Le => ordering(Ordering::is_le),
        BinaryOp::Gt => ordering(Ordering::is_gt),
        BinaryOp::Ge => ordering(Ordering::is_ge),
        BinaryOp::Concat if l.is_null() || r.is_null() => Ok(Value::Null),
        BinaryOp::Concat => Ok(Value::Text(format!("{}{}", text_of(l), text_of(r)))),
        _ => arithmetic(op, l, r),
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
                parse_real(s).map(Num::Real)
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
                // i64::MIN % -1 overflows in hardware but is 0.
                Some(Value::Integer(x.wrapping_rem(y)))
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
    // Infinity minus infinity and the like have no value.
    Ok(match result {
        Value::Real(r) if r.is_nan() => Value::Null,
        other => other,
    })
}

fn eval_function<V: Vfs>(
    db: &mut Database<V>,
    name: &str,
    args: &[Expr],
    schema: &Schema,
    row: &[Value],
    outer: &[Scope<'_>],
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
            Some(Num::Int(i)) => i
                .checked_abs()
                .map(Value::Integer)
                .ok_or_else(|| DbError::Runtime("integer overflow in ABS".into())),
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
            substr(&vals)
        }
        "LIKE_ESCAPE" => {
            let [text, pattern, escape] = &vals[..] else {
                return Err(DbError::Runtime("LIKE ... ESCAPE needs 3 operands".into()));
            };
            if vals.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let escape = text_of(escape);
            let mut chars = escape.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return Err(DbError::Runtime("ESCAPE must be a single character".into()));
            };
            Ok(Value::Boolean(like_match(
                &text_of(text),
                &text_of(pattern),
                Some(c),
            )))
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

/// SQL `substr`: 1-based, a negative start counts from the end, a negative
/// length takes the characters before the start, and positions outside the
/// string are skipped rather than clamped.
fn substr(vals: &[Value]) -> DbResult<Value> {
    if vals.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let s = text_of(&vals[0]);
    let count = s.chars().count() as i128;
    let (Some(start), len) = (vals[1].as_i64(), vals.get(2).map(Value::as_i64)) else {
        return Ok(Value::Null);
    };
    let start = start as i128;
    let len = match len {
        Some(Some(n)) => Some(n as i128),
        Some(None) => return Ok(Value::Null),
        None => None,
    };
    // Half-open range over 0-based positions; it may reach outside the string.
    let first = match start {
        n if n > 0 => n - 1,
        n if n < 0 => count + n,
        _ => -1,
    };
    let (from, to) = match len {
        None => (first, count),
        Some(n) if n >= 0 => (first, first + n),
        Some(n) => (first + n, first),
    };
    let from = from.clamp(0, count) as usize;
    let to = to.clamp(0, count) as usize;
    Ok(Value::Text(
        s.chars().skip(from).take(to.saturating_sub(from)).collect(),
    ))
}

fn resolve_column<V: Vfs>(
    db: &Database<V>,
    schema: &Schema,
    row: &[Value],
    table: Option<&str>,
    name: &str,
    outer: &[Scope<'_>],
) -> DbResult<Value> {
    if let Some(i) = lookup(schema, table, name)? {
        return Ok(row.get(i).cloned().unwrap_or(Value::Null));
    }
    for (k, scope) in outer.iter().enumerate() {
        if let Some(i) = lookup(scope.schema, table, name)? {
            let level = outer.len() - 1 - k;
            db.outer_level.set(db.outer_level.get().min(level));
            return Ok(scope.row.get(i).cloned().unwrap_or(Value::Null));
        }
    }
    Err(DbError::Runtime(format!("no such column: {name}")))
}

/// Greedy wildcard match with a single backtrack point: O(text * pattern) time
/// in the worst case and no allocation per position.
pub fn like_match(text: &str, pattern: &str, escape: Option<char>) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum P {
        Any,
        One,
        Char(char),
    }
    let mut pat = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        pat.push(match c {
            c if Some(c) == escape => match chars.next() {
                Some(next) => P::Char(next),
                // A dangling escape matches nothing.
                None => return false,
            },
            '%' => P::Any,
            '_' => P::One,
            c => P::Char(c),
        });
    }
    let t: Vec<char> = text.chars().collect();
    let (mut i, mut j) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while i < t.len() {
        match pat.get(j) {
            Some(P::Any) => {
                back = Some((j, i));
                j += 1;
            }
            Some(P::One) => {
                i += 1;
                j += 1;
            }
            Some(P::Char(c)) if *c == t[i] => {
                i += 1;
                j += 1;
            }
            _ => match back {
                Some((bj, bi)) => {
                    back = Some((bj, bi + 1));
                    i = bi + 1;
                    j = bj + 1;
                }
                None => return false,
            },
        }
    }
    pat[j..].iter().all(|p| *p == P::Any)
}
