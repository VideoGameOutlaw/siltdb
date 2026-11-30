//! Seeded SQL generator restricted to the dialect SiltDB and SQLite share.
//! Expressions are typed, because the two engines deliberately differ on
//! implicit text/number conversion.

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ty {
    Int,
    Real,
    Text,
}

#[derive(Clone)]
pub struct Table {
    pub name: String,
    pub cols: Vec<(String, Ty)>,
    pub next_id: i64,
}

/// Columns in scope as `alias.column`.
type Scope = Vec<(String, Ty)>;

pub struct Gen {
    state: u64,
    pub tables: Vec<Table>,
    alias: usize,
}

const WORDS: [&str; 8] = ["a", "ab", "b", "ba", "a%", "a_b", "", "zz"];
const PATTERNS: [&str; 8] = ["a%", "%b", "_", "%", "a_%", "ab", "%a%b%", ""];

impl Gen {
    pub fn new(seed: u64) -> Gen {
        Gen {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5DEE_CE66,
            tables: Vec::new(),
            alias: 0,
        }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())].clone()
    }

    fn fresh(&mut self) -> String {
        self.alias += 1;
        format!("q{}", self.alias)
    }

    // ---- schema and data

    pub fn setup(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let count = 3 + self.below(3);
        for t in 0..count {
            let name = format!("t{t}");
            let mut cols = vec![("id".to_string(), Ty::Int)];
            let extra = 2 + self.below(3);
            for c in 0..extra {
                let ty = self.pick(&[Ty::Int, Ty::Int, Ty::Real, Ty::Text]);
                cols.push((format!("c{c}"), ty));
            }
            let defs: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(i, (n, ty))| {
                    let ty = match ty {
                        Ty::Int => "INTEGER",
                        Ty::Real => "REAL",
                        Ty::Text => "TEXT",
                    };
                    let pk = if i == 0 { " PRIMARY KEY" } else { "" };
                    format!("{n} {ty}{pk}")
                })
                .collect();
            out.push(format!("CREATE TABLE {name} ({})", defs.join(", ")));
            let mut table = Table {
                name: name.clone(),
                cols,
                next_id: 1,
            };
            if self.chance(50) {
                out.push(format!("CREATE INDEX {name}_c0 ON {name} (c0)"));
            }
            let rows = self.below(14);
            for _ in 0..rows {
                out.push(self.insert(&mut table));
            }
            if self.chance(50) {
                let (a, b) = (self.below(extra), self.below(extra));
                if a != b {
                    out.push(format!("CREATE INDEX {name}_m ON {name} (c{a}, c{b})"));
                }
            }
            self.tables.push(table);
        }
        out.extend(self.dml(6));
        out
    }

    fn literal(&mut self, ty: Ty) -> String {
        match ty {
            Ty::Int => (self.below(9) as i64 - 2).to_string(),
            Ty::Real => format!("{:.2}", (self.below(17) as f64 - 4.0) / 4.0),
            Ty::Text => format!("'{}'", self.pick(&WORDS)),
        }
    }

    fn value(&mut self, ty: Ty) -> String {
        if self.chance(20) {
            "NULL".into()
        } else {
            self.literal(ty)
        }
    }

    fn insert(&mut self, table: &mut Table) -> String {
        let mut vals = vec![table.next_id.to_string()];
        table.next_id += 1;
        for (_, ty) in &table.cols[1..] {
            vals.push(self.value(*ty));
        }
        format!("INSERT INTO {} VALUES ({})", table.name, vals.join(", "))
    }

    pub fn dml(&mut self, count: usize) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..count {
            let i = self.below(self.tables.len());
            let mut table = self.tables[i].clone();
            let scope: Scope = table.cols.clone();
            let col = 1 + self.below(table.cols.len() - 1);
            let (name, ty) = table.cols[col].clone();
            match self.below(5) {
                0 | 1 => out.push(self.insert(&mut table)),
                2 => {
                    let cond = self.boolean(&scope, 1, false);
                    out.push(format!("DELETE FROM {} WHERE {cond}", table.name));
                }
                3 => {
                    let cond = self.boolean(&scope, 1, false);
                    let v = self.value(ty);
                    out.push(format!(
                        "UPDATE {} SET {name} = {v} WHERE {cond}",
                        table.name
                    ));
                }
                _ => {
                    // Reads the table it changes; must see the old contents.
                    let v = match ty {
                        Ty::Text => format!("(SELECT max({name}) FROM {})", table.name),
                        Ty::Int => format!(
                            "{name} + (SELECT count(*) FROM {} AS s WHERE s.{name} > 1)",
                            table.name
                        ),
                        Ty::Real => format!("{name} * 2"),
                    };
                    out.push(format!("UPDATE {} SET {name} = {v}", table.name));
                }
            }
            self.tables[i] = table;
        }
        out
    }

    // ---- expressions

    fn column(&mut self, scope: &Scope, ty: Ty) -> Option<String> {
        let names: Vec<String> = scope
            .iter()
            .filter(|(_, t)| *t == ty)
            .map(|(n, _)| n.clone())
            .collect();
        if names.is_empty() {
            None
        } else {
            Some(self.pick(&names))
        }
    }

    fn scalar(&mut self, scope: &Scope, ty: Ty, depth: usize, sub: bool) -> String {
        if depth == 0 || self.chance(45) {
            if self.chance(75) {
                if let Some(c) = self.column(scope, ty) {
                    return c;
                }
            }
            return self.value(ty);
        }
        let d = depth - 1;
        if self.chance(12) {
            let cond = self.boolean(scope, d, sub);
            let a = self.scalar(scope, ty, d, sub);
            let b = self.scalar(scope, ty, d, sub);
            return if self.chance(70) {
                format!("CASE WHEN {cond} THEN {a} ELSE {b} END")
            } else {
                format!("CASE WHEN {cond} THEN {a} END")
            };
        }
        if self.chance(12) {
            let a = self.scalar(scope, ty, d, sub);
            let b = self.scalar(scope, ty, d, sub);
            let f = self.pick(&["COALESCE", "NULLIF", "IFNULL"]);
            return format!("{f}({a}, {b})");
        }
        if sub && self.chance(15) {
            return self.scalar_subquery(scope, ty, d);
        }
        match ty {
            Ty::Text => {
                let a = self.scalar(scope, Ty::Text, d, sub);
                let b = self.scalar(scope, Ty::Text, d, sub);
                match self.below(4) {
                    0 => format!("({a} || {b})"),
                    1 => {
                        let p = self.below(7) as i64 - 3;
                        let n = self.below(6) as i64 - 2;
                        format!("SUBSTR({a}, {p}, {n})")
                    }
                    2 => format!("UPPER({a})"),
                    _ => format!("LOWER({a})"),
                }
            }
            Ty::Int => match self.below(8) {
                0 => {
                    let t = self.scalar(scope, Ty::Text, d, sub);
                    format!("LENGTH({t})")
                }
                1 => {
                    let a = self.scalar(scope, Ty::Int, d, sub);
                    format!("ABS({a})")
                }
                2 => {
                    let a = self.scalar(scope, Ty::Int, d, sub);
                    format!("(- {a})")
                }
                3 => {
                    let a = self.scalar(scope, Ty::Real, d, sub);
                    format!("CAST({a} AS INTEGER)")
                }
                _ => {
                    let a = self.scalar(scope, Ty::Int, d, sub);
                    let b = self.scalar(scope, Ty::Int, d, sub);
                    let op = self.pick(&["+", "-", "*", "/", "%"]);
                    format!("({a} {op} {b})")
                }
            },
            Ty::Real => {
                let a = self.scalar(scope, Ty::Real, d, sub);
                let b = if self.chance(50) {
                    self.scalar(scope, Ty::Real, d, sub)
                } else {
                    self.scalar(scope, Ty::Int, d, sub)
                };
                let op = self.pick(&["+", "-", "*", "/"]);
                format!("({a} {op} {b})")
            }
        }
    }

    fn pair(&mut self, scope: &Scope, depth: usize, sub: bool) -> (String, String) {
        match self.below(3) {
            0 => {
                let a = self.scalar(scope, Ty::Text, depth, sub);
                (a, self.scalar(scope, Ty::Text, depth, sub))
            }
            1 => {
                let a = self.scalar(scope, Ty::Int, depth, sub);
                (a, self.scalar(scope, Ty::Int, depth, sub))
            }
            _ => {
                let a = self.scalar(scope, Ty::Int, depth, sub);
                (a, self.scalar(scope, Ty::Real, depth, sub))
            }
        }
    }

    fn boolean(&mut self, scope: &Scope, depth: usize, sub: bool) -> String {
        if depth > 0 && self.chance(40) {
            let a = self.boolean(scope, depth - 1, sub);
            let b = self.boolean(scope, depth - 1, sub);
            return match self.below(5) {
                0 => format!("NOT ({a})"),
                1 | 2 => format!("({a} OR {b})"),
                _ => format!("({a} AND {b})"),
            };
        }
        let d = depth.saturating_sub(1);
        let not = if self.chance(40) { "NOT " } else { "" };
        match self.below(if sub { 12 } else { 8 }) {
            0 => {
                let (a, _) = self.pair(scope, d, sub);
                format!("{a} IS {not}NULL")
            }
            1 => {
                let a = self.scalar(scope, Ty::Int, d, sub);
                let lo = self.scalar(scope, Ty::Int, d, sub);
                let hi = self.scalar(scope, Ty::Int, d, sub);
                format!("{a} {not}BETWEEN {lo} AND {hi}")
            }
            2 => {
                let ty = self.pick(&[Ty::Int, Ty::Text, Ty::Real]);
                let a = self.scalar(scope, ty, d, sub);
                let n = 1 + self.below(3);
                let list: Vec<String> = (0..n).map(|_| self.value(ty)).collect();
                format!("{a} {not}IN ({})", list.join(", "))
            }
            3 => {
                let a = self.scalar(scope, Ty::Text, d, sub);
                let p = self.pick(&PATTERNS);
                if self.chance(25) {
                    format!(
                        "{a} {not}LIKE 'a!{}' ESCAPE '!'",
                        self.pick(&["%", "_b", "_%"])
                    )
                } else {
                    format!("{a} {not}LIKE '{p}'")
                }
            }
            // A bare column against a literal, the form indexes handle.
            4 | 5 => {
                let ty = self.pick(&[Ty::Int, Ty::Int, Ty::Text, Ty::Real]);
                let Some(c) = self.column(scope, ty) else {
                    return "1 = 1".into();
                };
                let l = self.literal(ty);
                let op = self.pick(&["=", "=", "<", "<=", ">", ">=", "<>"]);
                if self.chance(50) {
                    format!("{c} {op} {l}")
                } else {
                    format!("{l} {op} {c}")
                }
            }
            8 | 9 => {
                let (from, inner) = self.sub_from(scope);
                let cond = self.boolean(&inner, 1, depth > 1);
                let link = self.link(scope, &inner);
                format!("{not}EXISTS (SELECT 1 FROM {from} WHERE {cond}{link})")
            }
            10 => {
                let ty = self.pick(&[Ty::Int, Ty::Text]);
                let a = self.scalar(scope, ty, d, false);
                let (from, inner) = self.sub_from(scope);
                let e = self.scalar(&inner, ty, 1, false);
                let cond = self.boolean(&inner, 1, depth > 1);
                format!("{a} {not}IN (SELECT {e} FROM {from} WHERE {cond})")
            }
            11 => {
                let a = self.scalar(scope, Ty::Int, d, false);
                let s = self.scalar_subquery(scope, Ty::Int, d);
                let op = self.pick(&["=", "<", ">", "<>"]);
                format!("{a} {op} {s}")
            }
            _ => {
                let (a, b) = self.pair(scope, d, sub);
                let op = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
                format!("{a} {op} {b}")
            }
        }
    }

    /// FROM clause of a subquery and everything visible inside it.
    fn sub_from(&mut self, outer: &Scope) -> (String, Scope) {
        let t = self.below(self.tables.len());
        let table = self.tables[t].clone();
        let alias = self.fresh();
        let mut scope: Scope = Vec::new();
        for (c, ty) in &table.cols {
            scope.push((format!("{alias}.{c}"), *ty));
        }
        // Inner columns twice, so predicates are usually about the inner table.
        scope.extend(scope.clone());
        if self.chance(60) {
            scope.extend(outer.iter().filter(|(n, _)| n.contains('.')).cloned());
        }
        (format!("{} AS {alias}", table.name), scope)
    }

    fn link(&mut self, outer: &Scope, inner: &Scope) -> String {
        let outer: Scope = outer
            .iter()
            .filter(|(n, _)| n.contains('.'))
            .cloned()
            .collect();
        if self.chance(50) {
            if let (Some(o), Some((i, _))) = (
                self.column(&outer, Ty::Int),
                inner.iter().find(|(_, t)| *t == Ty::Int),
            ) {
                return format!(" AND {i} = {o}");
            }
        }
        String::new()
    }

    fn scalar_subquery(&mut self, outer: &Scope, ty: Ty, depth: usize) -> String {
        let (from, inner) = self.sub_from(outer);
        let cond = self.boolean(&inner, depth.min(1), depth > 1);
        let link = self.link(outer, &inner);
        // An aggregate over outer columns alone would belong to the outer query.
        let alias = from.rsplit(' ').next().unwrap_or_default().to_string();
        let own: Scope = inner
            .iter()
            .filter(|(n, _)| n.split('.').next() == Some(alias.as_str()))
            .cloned()
            .collect();
        let e = self.scalar(&own, ty, 1, false);
        let f = match ty {
            Ty::Text => self.pick(&["max", "min"]),
            Ty::Real => self.pick(&["max", "min", "avg", "sum"]),
            Ty::Int => self.pick(&["max", "min", "sum", "count"]),
        };
        format!("(SELECT {f}({e}) FROM {from} WHERE {cond}{link})")
    }

    // ---- queries

    /// A FROM clause over `n` inputs.
    fn from(&mut self, n: usize) -> (String, Scope) {
        let mut sql = String::new();
        let mut scope: Scope = Vec::new();
        for i in 0..n {
            let alias = self.fresh();
            let mut cols: Scope = Vec::new();
            let source = if self.chance(12) {
                let (q, types) = self.plain_select(1, true);
                for (k, ty) in types.iter().enumerate() {
                    cols.push((format!("{alias}.x{k}"), *ty));
                }
                format!("({q}) AS {alias}")
            } else {
                let t = self.below(self.tables.len());
                let table = self.tables[t].clone();
                for (c, ty) in &table.cols {
                    cols.push((format!("{alias}.{c}"), *ty));
                }
                format!("{} AS {alias}", table.name)
            };
            if i == 0 {
                sql = source;
                scope = cols;
                continue;
            }
            let both: Scope = scope.iter().chain(&cols).cloned().collect();
            let left_col = self.column(&scope, Ty::Int);
            let right_col = self.column(&cols, Ty::Int);
            let mut on = match (left_col, right_col) {
                (Some(l), Some(r)) if self.chance(90) => format!("{l} = {r}"),
                _ => self.boolean(&both, 1, false),
            };
            if self.chance(25) {
                on = format!("{on} AND {}", self.boolean(&both, 1, false));
            }
            let kind = self.pick(&["JOIN", "JOIN", "LEFT JOIN", "INNER JOIN"]);
            sql = format!("{sql} {kind} {source} ON {on}");
            scope = both;
        }
        (sql, scope)
    }

    /// `SELECT a AS x0, b AS x1, ... FROM ...`, with the column types.
    fn plain_select(&mut self, depth: usize, simple: bool) -> (String, Vec<Ty>) {
        let n = if simple { 1 } else { 1 + self.below(5) };
        let (from, scope) = if simple {
            let t = self.below(self.tables.len());
            let table = self.tables[t].clone();
            let alias = self.fresh();
            let scope = table
                .cols
                .iter()
                .map(|(c, ty)| (format!("{alias}.{c}"), *ty))
                .collect();
            (format!("{} AS {alias}", table.name), scope)
        } else {
            self.from(n)
        };
        if !simple && self.chance(12) {
            let types = scope.iter().map(|(_, ty)| *ty).collect();
            let mut sql = format!("SELECT * FROM {from}");
            if self.chance(70) {
                let cond = self.boolean(&scope, depth + 1, true);
                sql.push_str(&format!(" WHERE {cond}"));
            }
            return (sql, types);
        }
        let width = 1 + self.below(3);
        let mut types = Vec::new();
        let mut items = Vec::new();
        for k in 0..width {
            let ty = self.pick(&[Ty::Int, Ty::Real, Ty::Text]);
            let e = if self.chance(60) {
                self.scalar(&scope, ty, 0, false)
            } else {
                self.scalar(&scope, ty, depth + 1, !simple)
            };
            items.push(format!("{e} AS x{k}"));
            types.push(ty);
        }
        let distinct = if self.chance(15) { "DISTINCT " } else { "" };
        let mut sql = format!("SELECT {distinct}{} FROM {from}", items.join(", "));
        if self.chance(70) {
            let cond = self.boolean(&scope, depth + 1, !simple);
            sql.push_str(&format!(" WHERE {cond}"));
        }
        (sql, types)
    }

    fn aggregate_select(&mut self) -> (String, Vec<Ty>) {
        let n = 1 + self.below(3);
        let (from, scope) = self.from(n);
        let groups = self.below(3);
        let mut keys = Vec::new();
        for _ in 0..groups {
            let ty = self.pick(&[Ty::Int, Ty::Text]);
            if let Some(c) = self.column(&scope, ty) {
                if !keys.iter().any(|(k, _)| *k == c) {
                    keys.push((c, ty));
                }
            }
        }
        let mut items = Vec::new();
        let mut types = Vec::new();
        for (k, ty) in &keys {
            items.push(format!("{k} AS x{}", items.len()));
            types.push(*ty);
        }
        for _ in 0..1 + self.below(3) {
            let (e, ty) = self.aggregate(&scope);
            items.push(format!("{e} AS x{}", items.len()));
            types.push(ty);
        }
        if !keys.is_empty() && self.chance(20) {
            // A correlated subquery over a grouping column.
            let (k, ty) = keys[0].clone();
            let t = self.below(self.tables.len());
            let table = self.tables[t].clone();
            let alias = self.fresh();
            if let Some((c, _)) = table.cols.iter().find(|(_, t)| *t == ty) {
                items.push(format!(
                    "(SELECT count(*) FROM {} AS {alias} WHERE {alias}.{c} = {k}) AS x{}",
                    table.name,
                    items.len()
                ));
                types.push(Ty::Int);
            }
        }
        let mut sql = format!("SELECT {} FROM {from}", items.join(", "));
        if self.chance(60) {
            let cond = self.boolean(&scope, 2, true);
            sql.push_str(&format!(" WHERE {cond}"));
        }
        if !keys.is_empty() {
            let list: Vec<String> = keys.iter().map(|(k, _)| k.clone()).collect();
            sql.push_str(&format!(" GROUP BY {}", list.join(", ")));
            if self.chance(40) {
                let (e, ty) = self.aggregate(&scope);
                let l = self.literal(ty);
                let op = self.pick(&["<", ">", "=", "<>", ">="]);
                sql.push_str(&format!(" HAVING {e} {op} {l}"));
            }
        }
        (sql, types)
    }

    fn aggregate(&mut self, scope: &Scope) -> (String, Ty) {
        let distinct = if self.chance(25) { "DISTINCT " } else { "" };
        match self.below(7) {
            0 => ("count(*)".into(), Ty::Int),
            1 => {
                let ty = self.pick(&[Ty::Int, Ty::Text, Ty::Real]);
                let e = self.scalar(scope, ty, 1, false);
                (format!("count({distinct}{e})"), Ty::Int)
            }
            2 => {
                let e = self.scalar(scope, Ty::Int, 1, false);
                (format!("sum({distinct}{e})"), Ty::Int)
            }
            3 => {
                let e = self.scalar(scope, Ty::Real, 1, false);
                (format!("avg({e})"), Ty::Real)
            }
            4 => {
                let e = self.scalar(scope, Ty::Text, 1, false);
                (format!("min({e})"), Ty::Text)
            }
            5 => {
                let e = self.scalar(scope, Ty::Real, 1, false);
                (format!("max({e})"), Ty::Real)
            }
            _ => {
                let e = self.scalar(scope, Ty::Int, 1, false);
                (format!("(max({e}) - min({e}) + 1)"), Ty::Int)
            }
        }
    }

    /// A complete query and whether its row order is fully determined.
    pub fn query(&mut self) -> (String, bool) {
        let (mut sql, types) = match self.below(10) {
            0..=4 => self.plain_select(1, false),
            5..=7 => self.aggregate_select(),
            8 => {
                let (a, types) = self.plain_select(1, true);
                let mut sql = a;
                for _ in 0..1 + self.below(2) {
                    let t = self.below(self.tables.len());
                    let table = self.tables[t].clone();
                    let scope: Scope = table.cols.clone();
                    let items: Vec<String> = types
                        .iter()
                        .map(|ty| self.scalar(&scope, *ty, 1, false))
                        .collect();
                    let op = self.pick(&["UNION", "UNION ALL"]);
                    sql = format!("{sql} {op} SELECT {} FROM {}", items.join(", "), table.name);
                }
                (sql, types)
            }
            _ => {
                let (inner, types) = self.plain_select(1, true);
                let name = self.fresh();
                let scope: Scope = types
                    .iter()
                    .enumerate()
                    .map(|(k, ty)| (format!("{name}.x{k}"), *ty))
                    .collect();
                let cond = self.boolean(&scope, 2, true);
                // The CTE is visible in the main query and in a subquery.
                let sql = format!(
                    "WITH {name} AS ({inner}) SELECT x0, (SELECT count(*) FROM {name} AS z WHERE \
                     z.x0 = {name}.x0) AS n FROM {name} WHERE {cond}"
                );
                (sql, vec![types[0], Ty::Int])
            }
        };
        if !self.chance(40) {
            return (sql, false);
        }
        let mut keys: Vec<String> = (1..=types.len()).map(|i| i.to_string()).collect();
        if self.chance(50) {
            keys.rotate_left(1);
        }
        for k in &mut keys {
            if self.chance(40) {
                k.push_str(" DESC");
            }
        }
        sql.push_str(&format!(" ORDER BY {}", keys.join(", ")));
        if self.chance(50) {
            sql.push_str(&format!(" LIMIT {}", self.below(8)));
            if self.chance(40) {
                sql.push_str(&format!(" OFFSET {}", self.below(4)));
            }
        }
        (sql, true)
    }
}
