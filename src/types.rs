use crate::error::{DbError, DbResult};
use std::cmp::Ordering;
use std::fmt;

/// 2^63, the first real number past the integer range.
pub(crate) const TWO63: f64 = 9_223_372_036_854_775_808.0;

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Boolean(bool),
    Blob(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Real,
    Text,
    Boolean,
    Blob,
}

impl DataType {
    pub fn from_sql(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "INTEGER" | "INT" | "BIGINT" | "SMALLINT" => Some(DataType::Integer),
            "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" | "NUMERIC" | "DECIMAL" => {
                Some(DataType::Real)
            }
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" | "CLOB" => Some(DataType::Text),
            "BOOLEAN" | "BOOL" => Some(DataType::Boolean),
            "BLOB" => Some(DataType::Blob),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            DataType::Integer => "INTEGER",
            DataType::Real => "REAL",
            DataType::Text => "TEXT",
            DataType::Boolean => "BOOLEAN",
            DataType::Blob => "BLOB",
        }
    }

    pub fn validate(self, value: &Value) -> bool {
        matches!(
            (self, value),
            (_, Value::Null)
                | (DataType::Integer, Value::Integer(_))
                | (DataType::Real, Value::Real(_) | Value::Integer(_))
                | (DataType::Text, Value::Text(_))
                | (DataType::Boolean, Value::Boolean(_))
                | (DataType::Blob, Value::Blob(_))
        )
    }

    /// Conversion applied when a value is stored in a column. Unlike `CAST` it
    /// refuses to lose information: a fractional or out-of-range number does
    /// not silently become a different integer.
    pub fn assign(self, value: Value) -> DbResult<Value> {
        match (self, &value) {
            (DataType::Integer, Value::Integer(_))
            | (DataType::Real, Value::Real(_))
            | (DataType::Text, Value::Text(_)) => Ok(value),
            (DataType::Integer, Value::Real(r)) => {
                let exact = r.fract() == 0.0 && (-TWO63..TWO63).contains(r);
                if !exact {
                    return Err(DbError::Runtime(format!(
                        "cannot store {r} in an INTEGER column without losing precision"
                    )));
                }
                Ok(Value::Integer(*r as i64))
            }
            _ => self.cast(&value),
        }
    }

    pub fn cast(self, value: &Value) -> DbResult<Value> {
        if value.is_null() {
            return Ok(Value::Null);
        }
        match (self, value) {
            (DataType::Integer, Value::Integer(i)) => Ok(Value::Integer(*i)),
            (DataType::Integer, Value::Real(r)) => Ok(Value::Integer(*r as i64)),
            (DataType::Integer, Value::Boolean(b)) => Ok(Value::Integer(*b as i64)),
            (DataType::Integer, Value::Text(s)) => s
                .trim()
                .parse::<i64>()
                .map(Value::Integer)
                .map_err(|_| DbError::Runtime(format!("cannot cast {s:?} to INTEGER"))),
            (DataType::Real, Value::Real(r)) => Ok(Value::Real(*r)),
            (DataType::Real, Value::Integer(i)) => Ok(Value::Real(*i as f64)),
            (DataType::Real, Value::Boolean(b)) => Ok(Value::Real(*b as i64 as f64)),
            (DataType::Real, Value::Text(s)) => parse_real(s)
                .map(Value::Real)
                .ok_or_else(|| DbError::Runtime(format!("cannot cast {s:?} to REAL"))),
            (DataType::Text, Value::Text(s)) => Ok(Value::Text(s.clone())),
            (DataType::Text, other) => Ok(Value::Text(other.to_string())),
            (DataType::Boolean, Value::Boolean(b)) => Ok(Value::Boolean(*b)),
            (DataType::Boolean, Value::Integer(i)) => Ok(Value::Boolean(*i != 0)),
            (DataType::Boolean, Value::Real(r)) => Ok(Value::Boolean(*r != 0.0)),
            (DataType::Boolean, Value::Text(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "1" => Ok(Value::Boolean(true)),
                "false" | "f" | "no" | "0" => Ok(Value::Boolean(false)),
                _ => Err(DbError::Runtime(format!("cannot cast {s:?} to BOOLEAN"))),
            },
            (DataType::Blob, Value::Blob(b)) => Ok(Value::Blob(b.clone())),
            (DataType::Blob, Value::Text(s)) => Ok(Value::Blob(s.as_bytes().to_vec())),
            (target, other) => Err(DbError::Runtime(format!(
                "cannot cast {} to {}",
                other.type_name(),
                target.name()
            ))),
        }
    }
}

/// Parse a decimal number. Unlike `f64::from_str` this rejects `nan` and `inf`.
pub(crate) fn parse_real(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.bytes()
        .any(|b| b.is_ascii_alphabetic() && !b.eq_ignore_ascii_case(&b'e'))
    {
        return None;
    }
    s.parse().ok()
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Integer(_) => "INTEGER",
            Value::Real(_) => "REAL",
            Value::Text(_) => "TEXT",
            Value::Boolean(_) => "BOOLEAN",
            Value::Blob(_) => "BLOB",
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn truth(&self) -> Truth {
        match self {
            Value::Null => Truth::Unknown,
            Value::Boolean(b) => {
                if *b {
                    Truth::True
                } else {
                    Truth::False
                }
            }
            Value::Integer(i) => {
                if *i != 0 {
                    Truth::True
                } else {
                    Truth::False
                }
            }
            Value::Real(r) => {
                if *r != 0.0 && !r.is_nan() {
                    Truth::True
                } else {
                    Truth::False
                }
            }
            Value::Text(s) => {
                if !s.is_empty() {
                    Truth::True
                } else {
                    Truth::False
                }
            }
            Value::Blob(b) => {
                if !b.is_empty() {
                    Truth::True
                } else {
                    Truth::False
                }
            }
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Integer(i) => Some(*i),
            Value::Real(r) if r.is_finite() => Some(*r as i64),
            Value::Boolean(b) => Some(*b as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Real(r) => Some(*r),
            Value::Integer(i) => Some(*i as f64),
            Value::Boolean(b) => Some(*b as i64 as f64),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }

    /// Length of the bytes `encode_into` appends.
    pub fn encoded_len(&self) -> usize {
        match self {
            Value::Null => 1,
            Value::Integer(_) | Value::Real(_) => 9,
            Value::Text(s) => 5 + s.len(),
            Value::Boolean(_) => 2,
            Value::Blob(b) => 5 + b.len(),
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Value::Null => out.push(0),
            Value::Integer(i) => {
                out.push(1);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::Real(r) => {
                out.push(2);
                out.extend_from_slice(&r.to_bits().to_le_bytes());
            }
            Value::Text(s) => {
                out.push(3);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Boolean(b) => {
                out.push(4);
                out.push(*b as u8);
            }
            Value::Blob(b) => {
                out.push(5);
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(b);
            }
        }
    }

    /// Compare the encoded value at `pos` with `other` and step over it. Uses
    /// the same total order as `Ord`.
    pub fn compare_encoded(data: &[u8], pos: &mut usize, other: &Value) -> DbResult<Ordering> {
        let bytes_at = |pos: usize| -> DbResult<&[u8]> {
            let len = u32::from_le_bytes(take::<4>(data, &mut pos.clone())?) as usize;
            data.get(pos + 4..pos + 4 + len)
                .ok_or_else(|| DbError::Corrupted("truncated value".into()))
        };
        match (data.get(*pos), other) {
            (Some(1), Value::Integer(b)) => {
                *pos += 1;
                Ok(i64::from_le_bytes(take::<8>(data, pos)?).cmp(b))
            }
            (Some(3), Value::Text(b)) => {
                let a = bytes_at(*pos + 1)?;
                *pos += 5 + a.len();
                Ok(a.cmp(b.as_bytes()))
            }
            (Some(5), Value::Blob(b)) => {
                let a = bytes_at(*pos + 1)?;
                *pos += 5 + a.len();
                Ok(a.cmp(&b[..]))
            }
            _ => Ok(Value::decode(data, pos)?.cmp(other)),
        }
    }

    pub fn decode(data: &[u8], pos: &mut usize) -> DbResult<Value> {
        let tag = *data
            .get(*pos)
            .ok_or_else(|| DbError::Corrupted("truncated value tag".into()))?;
        *pos += 1;
        match tag {
            0 => Ok(Value::Null),
            1 => {
                let bytes = take::<8>(data, pos)?;
                Ok(Value::Integer(i64::from_le_bytes(bytes)))
            }
            2 => {
                let bytes = take::<8>(data, pos)?;
                Ok(Value::Real(f64::from_bits(u64::from_le_bytes(bytes))))
            }
            3 => {
                let len = u32::from_le_bytes(take::<4>(data, pos)?) as usize;
                let bytes = data
                    .get(*pos..*pos + len)
                    .ok_or_else(|| DbError::Corrupted("truncated text".into()))?;
                *pos += len;
                Ok(Value::Text(String::from_utf8(bytes.to_vec()).map_err(
                    |_| DbError::Corrupted("invalid UTF-8 text".into()),
                )?))
            }
            4 => {
                let b = *data
                    .get(*pos)
                    .ok_or_else(|| DbError::Corrupted("truncated bool".into()))?;
                *pos += 1;
                Ok(Value::Boolean(b != 0))
            }
            5 => {
                let len = u32::from_le_bytes(take::<4>(data, pos)?) as usize;
                let bytes = data
                    .get(*pos..*pos + len)
                    .ok_or_else(|| DbError::Corrupted("truncated blob".into()))?;
                *pos += len;
                Ok(Value::Blob(bytes.to_vec()))
            }
            other => Err(DbError::Corrupted(format!("unknown value tag {other}"))),
        }
    }

    pub fn sql_literal(&self) -> String {
        match self {
            Value::Null => "NULL".into(),
            Value::Integer(i) => i.to_string(),
            Value::Real(r) => {
                if r.is_nan() {
                    "NULL".into()
                } else if r.is_infinite() {
                    // Reads back as infinity.
                    if *r > 0.0 { "9e999" } else { "-9e999" }.into()
                } else {
                    format!("{r:?}")
                }
            }
            Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.into(),
            Value::Blob(b) => {
                let mut s = String::from("x'");
                for byte in b {
                    s.push_str(&format!("{byte:02x}"));
                }
                s.push('\'');
                s
            }
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Boolean(_) => 1,
            Value::Integer(_) | Value::Real(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
        }
    }
}

fn take<const N: usize>(data: &[u8], pos: &mut usize) -> DbResult<[u8; N]> {
    let bytes = data
        .get(*pos..*pos + N)
        .ok_or_else(|| DbError::Corrupted("truncated value".into()))?;
    *pos += N;
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    Ok(out)
}

pub fn hash_key(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    match value {
        Value::Integer(i) => {
            out.push(1);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Boolean(b) => {
            out.push(1);
            out.extend_from_slice(&(*b as i64).to_le_bytes());
        }
        Value::Real(r) => {
            if r.is_nan() {
                out.push(2);
                out.extend_from_slice(&f64::NAN.to_bits().to_le_bytes());
            } else if r.fract() == 0.0 && *r >= i64::MIN as f64 && *r < TWO63 {
                out.push(1);
                out.extend_from_slice(&(*r as i64).to_le_bytes());
            } else {
                out.push(2);
                out.extend_from_slice(&r.to_bits().to_le_bytes());
            }
        }
        Value::Text(_) => {
            out.push(3);
            value.encode_into(&mut out);
        }
        Value::Blob(_) => {
            out.push(4);
            value.encode_into(&mut out);
        }
        Value::Null => out.push(0),
    }
    out
}

/// Hash key for a whole row, used by DISTINCT/UNION and constraint checks.
/// Numeric equality is canonicalised (1 and 1.0 hash the same).
pub fn hash_row(row: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in row {
        let key = hash_key(value);
        out.extend_from_slice(&(key.len() as u32).to_le_bytes());
        out.extend_from_slice(&key);
    }
    out
}

pub fn encode_row(row: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(row.len() as u32).to_le_bytes());
    for v in row {
        v.encode_into(&mut out);
    }
    out
}

pub fn decode_row(data: &[u8]) -> DbResult<Vec<Value>> {
    let count = u32::from_le_bytes(
        data.get(0..4)
            .ok_or_else(|| DbError::Corrupted("truncated row".into()))?
            .try_into()
            .unwrap(),
    ) as usize;
    if count > 1_000_000 {
        return Err(DbError::Corrupted("row has too many values".into()));
    }
    let mut pos = 4;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        row.push(Value::decode(data, &mut pos)?);
    }
    if pos != data.len() {
        return Err(DbError::Corrupted("trailing bytes in row".into()));
    }
    Ok(row)
}

fn cmp_int_real(i: i64, r: f64) -> Ordering {
    if r.is_nan() {
        return Ordering::Less;
    }
    if r == f64::INFINITY {
        return Ordering::Less;
    }
    if r == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    // 2^63 is not representable as i64; use the boundary carefully.
    if r >= TWO63 {
        return Ordering::Less;
    }
    if r < -TWO63 {
        return Ordering::Greater;
    }
    let floor = r.floor();
    let fi = floor as i64;
    match i.cmp(&fi) {
        Ordering::Equal => {
            if r > floor {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }
        other => other,
    }
}

fn cmp_real_int(r: f64, i: i64) -> Ordering {
    cmp_int_real(i, r).reverse()
}

fn numeric_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Integer(x), Value::Integer(y)) => Some(x.cmp(y)),
        (Value::Integer(x), Value::Real(y)) => Some(cmp_int_real(*x, *y)),
        (Value::Real(x), Value::Integer(y)) => Some(cmp_real_int(*x, *y)),
        (Value::Real(x), Value::Real(y)) => {
            if x.is_nan() && y.is_nan() {
                Some(Ordering::Equal)
            } else if x.is_nan() {
                Some(Ordering::Greater)
            } else if y.is_nan() {
                Some(Ordering::Less)
            } else {
                x.partial_cmp(y)
            }
        }
        (Value::Boolean(x), Value::Boolean(y)) => Some(x.cmp(y)),
        (Value::Boolean(x), other) => numeric_cmp(&Value::Integer(*x as i64), other),
        (other, Value::Boolean(y)) => numeric_cmp(other, &Value::Integer(*y as i64)),
        _ => None,
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        if let Some(o) = numeric_cmp(self, other) {
            return o;
        }
        match self.rank().cmp(&other.rank()) {
            Ordering::Equal => match (self, other) {
                (Value::Text(a), Value::Text(b)) => a.cmp(b),
                (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
                (Value::Null, Value::Null) => Ordering::Equal,
                _ => Ordering::Equal,
            },
            o => o,
        }
    }
}

/// SQL comparison. `None` means the result is unknown (NULL involved).
/// Mixed numeric/text values compare by type rank, so equality is false.
pub fn sql_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    if a.is_null() || b.is_null() {
        return None;
    }
    if let (Value::Text(x), Value::Text(y)) = (a, b) {
        return Some(x.cmp(y));
    }
    if let (Value::Blob(x), Value::Blob(y)) = (a, b) {
        return Some(x.cmp(y));
    }
    if let Some(o) = numeric_cmp(a, b) {
        return Some(o);
    }
    Some(a.rank().cmp(&b.rank()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Truth {
    True,
    False,
    Unknown,
}

impl Truth {
    #[allow(clippy::should_implement_trait)]
    pub fn not(self) -> Truth {
        match self {
            Truth::True => Truth::False,
            Truth::False => Truth::True,
            Truth::Unknown => Truth::Unknown,
        }
    }

    pub fn and(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::False, _) | (_, Truth::False) => Truth::False,
            (Truth::True, Truth::True) => Truth::True,
            _ => Truth::Unknown,
        }
    }

    pub fn or(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::True, _) | (_, Truth::True) => Truth::True,
            (Truth::False, Truth::False) => Truth::False,
            _ => Truth::Unknown,
        }
    }

    pub fn to_value(self) -> Value {
        match self {
            Truth::True => Value::Boolean(true),
            Truth::False => Value::Boolean(false),
            Truth::Unknown => Value::Null,
        }
    }
}

pub fn truth_of(value: &Value) -> bool {
    value.truth() == Truth::True
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Integer(i) => write!(f, "{i}"),
            Value::Real(r) => {
                if r.is_finite() && *r == r.trunc() && r.abs() < 1e15 {
                    write!(f, "{r:.1}")
                } else {
                    write!(f, "{r}")
                }
            }
            Value::Text(s) => write!(f, "{s}"),
            Value::Boolean(b) => write!(f, "{b}"),
            Value::Blob(b) => {
                write!(f, "x'")?;
                for byte in b {
                    write!(f, "{byte:02x}")?;
                }
                write!(f, "'")
            }
        }
    }
}
