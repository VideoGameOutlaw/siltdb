//! FROM clauses: flattening inner joins, join order, and join methods.

use super::*;

impl<V: Vfs> Planner<'_, V> {
    pub(super) fn plan_from(
        &mut self,
        items: &[FromItem],
        where_conjuncts: &[Expr],
    ) -> DbResult<(Plan, Vec<Expr>)> {
        if items.is_empty() {
            let plan = self.plan(PlanNode::OneRow, Schema::new(), 1.0);
            return Ok((plan, where_conjuncts.to_vec()));
        }
        let any_left = items.iter().any(contains_left_join);
        if any_left {
            let mut plan = self.plan_from_item(&items[0])?;
            for item in &items[1..] {
                let right = self.plan_from_item(item)?;
                plan = self.join(plan, right, JoinKind::Cross, None)?;
            }
            return Ok((plan, where_conjuncts.to_vec()));
        }
        let mut specs: Vec<LeafSpec> = Vec::new();
        let mut predicates: Vec<Expr> = Vec::new();
        for item in items {
            self.flatten_inner(item, &mut specs, &mut predicates)?;
        }
        predicates.extend(where_conjuncts.iter().cloned());
        if specs.len() >= usize::BITS as usize {
            return Err(DbError::Runtime(format!(
                "{} tables in one FROM clause, the limit is {}",
                specs.len(),
                usize::BITS - 1
            )));
        }
        let schemas: Vec<Schema> = specs.iter().map(|s| s.schema.clone()).collect();
        let refs: Vec<usize> = predicates.iter().map(|p| refs_of(p, &schemas)).collect();

        let mut single: Vec<Vec<Expr>> = vec![Vec::new(); specs.len()];
        let mut leftover = Vec::new();
        let mut preds: Vec<(Expr, usize)> = Vec::new();
        for (p, r) in predicates.into_iter().zip(refs) {
            if r.count_ones() == 1 {
                single[r.trailing_zeros() as usize].push(p);
            } else if r == 0 {
                leftover.push(p);
            } else {
                preds.push((p, r));
            }
        }
        // `local = outer.column` in a correlated subquery cannot be pushed into
        // the scan's filter by reference counting, but it can drive an index.
        let mut probes: Vec<Vec<Expr>> = vec![Vec::new(); specs.len()];
        if !self.outer.is_empty() {
            for p in &leftover {
                for (i, spec) in specs.iter().enumerate() {
                    if self.is_outer_probe(p, &spec.schema, &schemas) {
                        probes[i].push(p.clone());
                    }
                }
            }
        }
        let from_order = Schema {
            cols: schemas.iter().flat_map(|s| s.cols.clone()).collect(),
        };
        let widths: Vec<usize> = schemas.iter().map(|s| s.cols.len()).collect();
        let mut leaves = Vec::new();
        for (i, spec) in specs.into_iter().enumerate() {
            leaves.push(self.materialize_leaf(spec, &single[i], &probes[i])?);
        }

        if leaves.len() > 8 {
            // Too many inputs to enumerate. Keep source order, but prefer a
            // next input that is connected to what has been joined already.
            let mut remaining: Vec<(usize, Plan)> =
                leaves.into_iter().map(|l| l.plan).enumerate().collect();
            let (first, mut plan) = remaining.remove(0);
            let mut mask = 1usize << first;
            let mut order = vec![first];
            let mut used = Vec::new();
            while !remaining.is_empty() {
                let pos = remaining
                    .iter()
                    .position(|(i, _)| {
                        let bit = 1usize << i;
                        condition_for(&preds, mask, bit, mask | bit).0.is_some()
                    })
                    .unwrap_or(0);
                let (i, right) = remaining.remove(pos);
                order.push(i);
                let bit = 1usize << i;
                let (cond, now) = condition_for(&preds, mask, bit, mask | bit);
                used.extend(now);
                mask |= bit;
                let kind = if cond.is_some() {
                    JoinKind::Inner
                } else {
                    JoinKind::Cross
                };
                plan = self.join(plan, right, kind, cond)?;
            }
            for (i, (p, _)) in preds.iter().enumerate() {
                if !used.contains(&i) {
                    leftover.push(p.clone());
                }
            }
            plan = self.in_from_order(plan, &order, &widths, from_order);
            return Ok((plan, leftover));
        }

        let n = leaves.len();
        let full = (1usize << n) - 1;
        // For each set of inputs: the cheapest plan, the predicates it applied,
        // the join order, and its total cost.
        let mut best: HashMap<usize, (Plan, Vec<usize>, Vec<usize>, f64)> = HashMap::new();
        for (i, leaf) in leaves.iter().enumerate() {
            best.insert(
                1 << i,
                (leaf.plan.clone(), Vec::new(), vec![i], leaf.plan.est_rows),
            );
        }
        for mask in 1usize..=full {
            if mask.count_ones() < 2 {
                continue;
            }
            let mut choice: Option<(Plan, Vec<usize>, Vec<usize>, f64)> = None;
            for (i, leaf) in leaves.iter().enumerate() {
                let bit = 1usize << i;
                if mask & bit == 0 {
                    continue;
                }
                let prev_mask = mask ^ bit;
                let Some((prev, prev_used, prev_order, prev_cost)) = best.get(&prev_mask).cloned()
                else {
                    continue;
                };
                let (cond, used_now) = condition_for(&preds, prev_mask, bit, mask);
                let mut used = prev_used;
                used.extend(used_now);
                let kind = if cond.is_some() {
                    JoinKind::Inner
                } else {
                    JoinKind::Cross
                };
                let joined = self.join(prev.clone(), leaf.plan.clone(), kind, cond)?;
                let cost = prev_cost + join_cost(&joined, &prev, &leaf.plan);
                if choice.as_ref().is_none_or(|(_, _, _, c)| cost < *c) {
                    let mut order = prev_order;
                    order.push(i);
                    choice = Some((joined, used, order, cost));
                }
            }
            if let Some(choice) = choice {
                best.insert(mask, choice);
            }
        }
        let (plan, used, order, _) = best
            .remove(&full)
            .ok_or_else(|| DbError::Internal("join enumeration produced no plan".into()))?;
        for (i, (p, _)) in preds.iter().enumerate() {
            if !used.contains(&i) {
                leftover.push(p.clone());
            }
        }
        let plan = self.in_from_order(plan, &order, &widths, from_order);
        Ok((plan, leftover))
    }

    /// `SELECT *` lists columns in the order of the FROM clause, whatever order
    /// the inputs were joined in.
    pub(super) fn in_from_order(
        &mut self,
        plan: Plan,
        order: &[usize],
        widths: &[usize],
        schema: Schema,
    ) -> Plan {
        if order.windows(2).all(|w| w[0] < w[1]) {
            return plan;
        }
        let mut items = Vec::with_capacity(schema.cols.len());
        for (input, width) in widths.iter().enumerate() {
            let start: usize = order
                .iter()
                .take_while(|i| **i != input)
                .map(|i| widths[*i])
                .sum();
            for index in start..start + width {
                let name = plan.schema.cols[index].name.clone();
                items.push(Projection {
                    expr: Expr::Slot {
                        index,
                        label: name.clone(),
                    },
                    name,
                });
            }
        }
        let est = plan.est_rows;
        self.plan(
            PlanNode::Project {
                input: Box::new(plan),
                items,
            },
            schema,
            est,
        )
    }

    pub(super) fn flatten_inner(
        &mut self,
        item: &FromItem,
        specs: &mut Vec<LeafSpec>,
        preds: &mut Vec<Expr>,
    ) -> DbResult<()> {
        match item {
            FromItem::Join {
                left,
                right,
                kind,
                on,
            } if *kind != JoinKind::Left => {
                self.flatten_inner(left, specs, preds)?;
                self.flatten_inner(right, specs, preds)?;
                if let Some(on) = on {
                    preds.extend(conjuncts(on));
                }
                Ok(())
            }
            _ => {
                let plan = self.plan_from_item(item)?;
                let table = match item {
                    // A CTE shadows a table of the same name.
                    FromItem::Table { name, .. } if !self.ctes.contains_key(name) => {
                        self.catalog.table(name).cloned()
                    }
                    _ => None,
                };
                let (alias, schema) = match item {
                    FromItem::Table { name, alias } => (
                        alias.clone().unwrap_or_else(|| name.clone()),
                        plan.schema.clone(),
                    ),
                    FromItem::Subquery { alias, .. } => (alias.clone(), plan.schema.clone()),
                    _ => (String::new(), plan.schema.clone()),
                };
                specs.push(LeafSpec {
                    plan,
                    schema,
                    table,
                    alias,
                });
                Ok(())
            }
        }
    }

    pub(super) fn materialize_leaf(
        &mut self,
        spec: LeafSpec,
        preds: &[Expr],
        probes: &[Expr],
    ) -> DbResult<LeafSpec> {
        if let Some(table) = &spec.table {
            let alias = spec.alias.clone();
            let scan = self.scan(table, &alias, preds, probes)?;
            return Ok(LeafSpec {
                plan: scan,
                schema: spec.schema,
                table: spec.table,
                alias,
            });
        }
        let mut plan = spec.plan;
        if let Some(f) = and_all(preds.to_vec()) {
            let est = plan.est_rows * 0.5;
            let schema = plan.schema.clone();
            plan = self.plan(
                PlanNode::Filter {
                    input: Box::new(plan),
                    predicate: f,
                },
                schema,
                est,
            );
        }
        Ok(LeafSpec {
            plan,
            schema: spec.schema,
            table: None,
            alias: spec.alias,
        })
    }

    pub(super) fn plan_from_item(&mut self, item: &FromItem) -> DbResult<Plan> {
        match item {
            FromItem::Table { name, alias } => {
                if let Some(def) = self.ctes.get(name).cloned() {
                    if self.planning_cte.iter().any(|c| c == name) {
                        return Err(DbError::Runtime(format!(
                            "recursive CTE {name} is not supported"
                        )));
                    }
                    self.planning_cte.push(name.clone());
                    let inner = self.select(&def.select)?;
                    self.planning_cte.pop();
                    if let Some(cols) = &def.columns {
                        if cols.len() != inner.schema.cols.len() {
                            return Err(DbError::Runtime(format!(
                                "CTE {name} names {} columns but returns {}",
                                cols.len(),
                                inner.schema.cols.len()
                            )));
                        }
                    }
                    let table = alias.clone().unwrap_or_else(|| name.clone());
                    let schema = renamed_schema(&inner.schema, &table, def.columns.as_deref());
                    let est = inner.est_rows;
                    return Ok(self.plan(
                        PlanNode::Rename {
                            input: Box::new(inner),
                            table,
                            columns: def.columns,
                        },
                        schema,
                        est,
                    ));
                }
                let table = self
                    .catalog
                    .table(name)
                    .cloned()
                    .ok_or_else(|| DbError::Runtime(format!("no such table: {name}")))?;
                let alias = alias.clone().unwrap_or_else(|| name.clone());
                self.scan(&table, &alias, &[], &[])
            }
            FromItem::Subquery { query, alias } => {
                let inner = self.select(query)?;
                let schema = renamed_schema(&inner.schema, alias, None);
                let est = inner.est_rows;
                Ok(self.plan(
                    PlanNode::Rename {
                        input: Box::new(inner),
                        table: alias.clone(),
                        columns: None,
                    },
                    schema,
                    est,
                ))
            }
            FromItem::Join {
                left,
                right,
                kind,
                on,
            } => {
                let l = self.plan_from_item(left)?;
                let r = self.plan_from_item(right)?;
                self.join(l, r, *kind, on.clone())
            }
        }
    }

    pub(super) fn join(
        &mut self,
        left: Plan,
        right: Plan,
        kind: JoinKind,
        condition: Option<Expr>,
    ) -> DbResult<Plan> {
        let schema = left.schema.concat(&right.schema);
        let method = choose_method(&left, &right, condition.as_ref(), kind, self.catalog);
        let sel = match kind {
            JoinKind::Cross => 1.0,
            JoinKind::Inner => 0.15,
            JoinKind::Left => 0.35,
        };
        let equi = condition
            .as_ref()
            .and_then(|c| equi_pair(c, &left.schema, &right.schema));
        let sel =
            match equi {
                // Each row meets the rows sharing its key: 1 / distinct keys.
                Some((lk, rk)) => {
                    let ndv = distinct_keys(&left, &lk, self.catalog, self.storage)
                        .max(distinct_keys(&right, &rk, self.catalog, self.storage));
                    1.0 / ndv.max(1.0)
                }
                None => sel,
            };
        let est = join_rows(left.est_rows, right.est_rows, sel);
        let est = if kind == JoinKind::Left {
            est.max(left.est_rows)
        } else {
            est
        };
        Ok(self.plan(
            PlanNode::Join {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                condition,
                method,
            },
            schema,
            est,
        ))
    }
}
