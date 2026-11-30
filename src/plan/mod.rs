pub mod bind;
pub mod cte;
pub mod planner;
pub mod stats;

use crate::sql::ast::Expr;
use crate::types::{DataType, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct ColMeta {
    pub table: Option<String>,
    pub name: String,
    pub ty: Option<DataType>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    pub cols: Vec<ColMeta>,
}

impl Schema {
    pub fn new() -> Self {
        Schema::default()
    }

    pub fn concat(&self, other: &Schema) -> Schema {
        let mut cols = self.cols.clone();
        cols.extend(other.cols.iter().cloned());
        Schema { cols }
    }

    pub fn column_names(&self) -> Vec<String> {
        self.cols.iter().map(|c| c.name.clone()).collect()
    }
}

pub use crate::sql::ast::JoinKind;

#[derive(Clone, Debug)]
pub enum JoinMethod {
    NestedLoop,
    Hash {
        left_key: Expr,
        right_key: Expr,
    },
    IndexNestedLoop {
        index: String,
        outer_key: Expr,
        inner_column: String,
    },
    Merge {
        left_key: Expr,
        right_key: Expr,
    },
}

#[derive(Clone, Debug)]
pub struct IndexScan {
    pub index: String,
    /// Equality values for the leading columns: literals, parameters, or
    /// columns of an enclosing query.
    pub prefix: Vec<Expr>,
    /// Inclusive bounds on the first column when `prefix` is empty. The scan's
    /// filter still decides strictness.
    pub lower: Option<Value>,
    pub upper: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub func: AggFunc,
    pub arg: Option<Expr>,
    pub distinct: bool,
}

impl AggCall {
    pub fn label(&self) -> String {
        match self.func {
            AggFunc::Count => "count".into(),
            AggFunc::Sum => "sum".into(),
            AggFunc::Avg => "avg".into(),
            AggFunc::Min => "min".into(),
            AggFunc::Max => "max".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Projection {
    pub expr: Expr,
    pub name: String,
}

#[derive(Clone, Debug)]
pub enum OrderKey {
    Ordinal(usize),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub struct SortKey {
    pub key: OrderKey,
    pub asc: bool,
}

#[derive(Clone, Debug)]
pub enum PlanNode {
    OneRow,
    Values {
        rows: Vec<Vec<Value>>,
    },
    Scan {
        table: String,
        alias: String,
        filter: Option<Expr>,
        index: Option<IndexScan>,
    },
    Filter {
        input: Box<Plan>,
        predicate: Expr,
    },
    Project {
        input: Box<Plan>,
        items: Vec<Projection>,
    },
    Rename {
        input: Box<Plan>,
        table: String,
        columns: Option<Vec<String>>,
    },
    Join {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        condition: Option<Expr>,
        method: JoinMethod,
    },
    Aggregate {
        input: Box<Plan>,
        group_by: Vec<Expr>,
        calls: Vec<AggCall>,
        having: Option<Expr>,
    },
    Sort {
        input: Box<Plan>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Plan>,
        limit: Option<Expr>,
        offset: Option<Expr>,
    },
    Distinct {
        input: Box<Plan>,
    },
    Truncate {
        input: Box<Plan>,
        keep: usize,
    },
    Union {
        left: Box<Plan>,
        right: Box<Plan>,
        all: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub id: usize,
    pub schema: Schema,
    pub node: PlanNode,
    pub est_rows: f64,
}

impl Plan {
    pub fn label(&self) -> String {
        match &self.node {
            PlanNode::OneRow => "OneRow".into(),
            PlanNode::Values { rows } => format!("Values ({} rows)", rows.len()),
            PlanNode::Scan {
                table,
                alias,
                index,
                filter,
            } => {
                let mut s = format!("Scan {table}");
                if alias != table {
                    s.push_str(&format!(" AS {alias}"));
                }
                if let Some(idx) = index {
                    s.push_str(&format!(" using index {}", idx.index));
                }
                if filter.is_some() {
                    s.push_str(" (filter)");
                }
                s
            }
            PlanNode::Filter { .. } => "Filter".into(),
            PlanNode::Project { .. } => "Project".into(),
            PlanNode::Rename { table, .. } => format!("Rename {table}"),
            PlanNode::Join { kind, method, .. } => {
                let k = match kind {
                    JoinKind::Inner => "InnerJoin",
                    JoinKind::Left => "LeftJoin",
                    JoinKind::Cross => "CrossJoin",
                };
                let m = match method {
                    JoinMethod::NestedLoop => "nested loop",
                    JoinMethod::Hash { .. } => "hash",
                    JoinMethod::IndexNestedLoop { .. } => "index nested loop",
                    JoinMethod::Merge { .. } => "merge",
                };
                format!("{k} [{m}]")
            }
            PlanNode::Aggregate {
                group_by, calls, ..
            } => {
                format!(
                    "Aggregate (groups {}, aggs {})",
                    group_by.len(),
                    calls.len()
                )
            }
            PlanNode::Sort { .. } => "Sort".into(),
            PlanNode::Limit { .. } => "Limit".into(),
            PlanNode::Distinct { .. } => "Distinct".into(),
            PlanNode::Truncate { keep, .. } => format!("Truncate to {keep} columns"),
            PlanNode::Union { all, .. } => {
                if *all {
                    "UnionAll".into()
                } else {
                    "Union".into()
                }
            }
        }
    }

    pub fn children(&self) -> Vec<&Plan> {
        match &self.node {
            PlanNode::OneRow | PlanNode::Values { .. } | PlanNode::Scan { .. } => Vec::new(),
            PlanNode::Filter { input, .. }
            | PlanNode::Project { input, .. }
            | PlanNode::Rename { input, .. }
            | PlanNode::Aggregate { input, .. }
            | PlanNode::Sort { input, .. }
            | PlanNode::Limit { input, .. }
            | PlanNode::Distinct { input, .. }
            | PlanNode::Truncate { input, .. } => vec![input],
            PlanNode::Join { left, right, .. } | PlanNode::Union { left, right, .. } => {
                vec![left, right]
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RunStat {
    pub id: usize,
    pub rows: usize,
    pub micros: u128,
}
