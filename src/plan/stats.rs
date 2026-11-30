use crate::catalog::{ColumnStats, TableSchema};
use crate::storage::heap::Heap;
use crate::storage::store::Storage;
use crate::storage::vfs::Vfs;
use crate::types::{sql_cmp, Value};

use std::cmp::Ordering;

pub fn estimate_eq(stats: Option<&ColumnStats>, value: &Value) -> f64 {
    let Some(st) = stats else {
        return 0.1;
    };
    if value.is_null() || st.rows == 0 {
        return if value.is_null() { 0.0 } else { 0.1 };
    }
    if sql_cmp(value, &st.min) == Some(Ordering::Less)
        || sql_cmp(value, &st.max) == Some(Ordering::Greater)
    {
        return 0.00001;
    }
    (1.0 / st.ndv.max(1) as f64).clamp(0.00001, 1.0)
}

pub fn estimate_range(
    stats: Option<&ColumnStats>,
    low: Option<&Value>,
    high: Option<&Value>,
) -> f64 {
    let Some(st) = stats else {
        return 0.333;
    };
    if st.rows == 0 {
        return 0.0;
    }
    let hi = high.map(|v| cdf(st, v)).unwrap_or(1.0);
    let lo = low
        .map(|v| cdf(st, v) - 1.0 / st.ndv.max(1) as f64)
        .unwrap_or(0.0);
    (hi - lo).clamp(0.0, 1.0)
}

fn cdf(st: &ColumnStats, value: &Value) -> f64 {
    if sql_cmp(value, &st.min) == Some(Ordering::Less) {
        return 0.0;
    }
    if sql_cmp(value, &st.max) != Some(Ordering::Less) {
        return 1.0;
    }
    if st.buckets.is_empty() || st.rows == 0 {
        return 0.5;
    }
    let mut prev_val = st.min.clone();
    let mut prev_count = 0u64;
    for (bound, cum) in &st.buckets {
        if sql_cmp(value, bound) != Some(Ordering::Greater) {
            let span = numeric_span(&prev_val, bound);
            let frac = if span > 0.0 {
                ((numeric(value) - numeric(&prev_val)) / span).clamp(0.0, 1.0)
            } else {
                0.5
            };
            let bucket_count = cum.saturating_sub(prev_count);
            let count = prev_count as f64 + frac * bucket_count as f64;
            return (count / st.rows as f64).clamp(0.0, 1.0);
        }
        prev_val = bound.clone();
        prev_count = *cum;
    }
    1.0
}

fn numeric(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

fn numeric_span(a: &Value, b: &Value) -> f64 {
    (numeric(b) - numeric(a)).abs()
}

pub fn table_rows<V: Vfs>(storage: &Storage<V>, table: &TableSchema) -> f64 {
    let heap = Heap::from_meta(table.heap_meta);
    heap.count(storage).unwrap_or(100) as f64
}

pub fn join_rows(left: f64, right: f64, selectivity: f64) -> f64 {
    (left * right * selectivity).max(1.0)
}
