//! Access paths: sequential scan or an index for one table.

use super::*;

impl<V: Vfs> Planner<'_, V> {
    /// `p` is `column = expression` where the column belongs to `local` and
    /// the expression only uses enclosing queries.
    pub(super) fn is_outer_probe(&self, p: &Expr, local: &Schema, all: &[Schema]) -> bool {
        let Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = p
        else {
            return false;
        };
        let is_local = |e: &Expr| match e {
            Expr::Column { table, name } => {
                matches!(lookup(local, table.as_deref(), name), Ok(Some(_)))
            }
            _ => false,
        };
        let is_outer = |e: &Expr| match e {
            Expr::Column { table, name } => {
                all.iter()
                    .all(|s| matches!(lookup(s, table.as_deref(), name), Ok(None)))
                    && self
                        .outer
                        .iter()
                        .any(|s| matches!(lookup(s, table.as_deref(), name), Ok(Some(_))))
            }
            _ => false,
        };
        (is_local(left) && is_outer(right)) || (is_local(right) && is_outer(left))
    }

    pub(super) fn scan(
        &mut self,
        table: &TableSchema,
        alias: &str,
        preds: &[Expr],
        probes: &[Expr],
    ) -> DbResult<Plan> {
        let schema = Schema {
            cols: table
                .columns
                .iter()
                .map(|c| ColMeta {
                    table: Some(alias.to_string()),
                    name: c.name.clone(),
                    ty: Some(c.ty),
                })
                .collect(),
        };
        let rows = table_rows(self.storage, table);
        let sel = self.selectivity(table, preds);
        let mut est = (rows * sel).max(0.0);
        let mut index = None;
        if let Some((scan, isel)) = self.pick_index(table, alias, preds, probes) {
            est = (rows * isel.min(sel)).max(0.0);
            index = Some(scan);
        }
        let filter = and_all(preds.to_vec());
        Ok(self.plan(
            PlanNode::Scan {
                table: table.name.clone(),
                alias: alias.to_string(),
                filter,
                index,
            },
            schema,
            est.max(1.0),
        ))
    }

    pub(super) fn selectivity(&self, table: &TableSchema, preds: &[Expr]) -> f64 {
        let mut sel = 1.0;
        for p in preds {
            sel *= predicate_selectivity(self.catalog, table, p, self.params);
        }
        sel.clamp(0.00001, 1.0)
    }

    /// Cheapest usable index and the fraction of the table it returns. An
    /// index scan reads the heap in key order, so a range that keeps more than
    /// a quarter of the rows is left to the sequential scan.
    pub(super) fn pick_index(
        &self,
        table: &TableSchema,
        alias: &str,
        preds: &[Expr],
        probes: &[Expr],
    ) -> Option<(IndexScan, f64)> {
        const MAX_RANGE: f64 = 0.25;
        let rows = table_rows(self.storage, table);
        let mut best: Option<(IndexScan, f64)> = None;
        for idx in &table.indexes {
            let mut prefix = Vec::new();
            let mut sel = 1.0;
            for col in &idx.columns {
                let st = self.catalog.stats.get(&(table.name.clone(), col.clone()));
                if let Some((expr, value)) = find_eq(preds, alias, table, col, self.params) {
                    sel *= estimate_eq(st, &value);
                    prefix.push(expr);
                } else if let Some(expr) = find_probe(probes, alias, table, col) {
                    sel *= st.map_or(0.1, |s| 1.0 / s.ndv.max(1) as f64);
                    prefix.push(expr);
                } else {
                    break;
                }
            }
            let (scan, sel) = if !prefix.is_empty() {
                if idx.unique && prefix.len() == idx.columns.len() {
                    sel = 1.0 / rows.max(1.0);
                }
                (
                    IndexScan {
                        index: idx.name.clone(),
                        prefix,
                        lower: None,
                        upper: None,
                    },
                    sel,
                )
            } else {
                let first = &idx.columns[0];
                let (lower, upper) = find_range(preds, alias, table, first, self.params);
                if lower.is_none() && upper.is_none() {
                    continue;
                }
                let st = self.catalog.stats.get(&(table.name.clone(), first.clone()));
                let sel = match (st, &lower, &upper) {
                    (Some(_), _, _) => estimate_range(st, lower.as_ref(), upper.as_ref()),
                    (None, Some(_), Some(_)) => 0.1,
                    (None, _, _) => 0.333,
                };
                if sel > MAX_RANGE {
                    continue;
                }
                (
                    IndexScan {
                        index: idx.name.clone(),
                        prefix,
                        lower,
                        upper,
                    },
                    sel,
                )
            };
            if best.as_ref().is_none_or(|(_, b)| sel < *b) {
                best = Some((scan, sel));
            }
        }
        best
    }
}
