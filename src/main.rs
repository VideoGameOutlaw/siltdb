#![forbid(unsafe_code)]
use siltdb::catalog::{IndexSchema, TableSchema};
use siltdb::engine::PreparedStatement;
use siltdb::sql::ast::quote_ident;
use siltdb::storage::vfs::OsVfs;
use siltdb::{Database, DbError, QueryResult, Value};

use std::io::{self, BufRead, Write};
use std::time::Instant;

struct Shell {
    db: Database<OsVfs>,
    timer: bool,
    history: Vec<String>,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path: Option<String> = None;
    let mut command: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--command" => {
                command = Some(args.next().unwrap_or_else(|| usage()));
            }
            "-h" | "--help" => {
                println!("{}", usage_text());
                return;
            }
            "-V" | "--version" => {
                println!("siltdb {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option {other}");
                std::process::exit(2);
            }
            other => {
                if path.is_some() {
                    eprintln!("only one database path is accepted");
                    std::process::exit(2);
                }
                path = Some(other.to_string());
            }
        }
    }
    let path = path.unwrap_or_else(|| usage());
    let db = match Database::open(&path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("cannot open {path}: {e}");
            std::process::exit(1);
        }
    };
    let mut shell = Shell {
        db,
        timer: false,
        history: Vec::new(),
    };
    if let Some(sql) = command {
        let code = shell.run_batch(&sql);
        if let Err(e) = shell.db.close() {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        std::process::exit(code);
    }
    shell.interactive(&path);
}

fn usage() -> ! {
    eprintln!("usage: siltdb FILE.db [-c SQL]");
    std::process::exit(2);
}

fn usage_text() -> &'static str {
    "usage: siltdb FILE.db [-c SQL]\n\
     \n\
     FILE.db is created if it does not exist. -c runs SQL and exits."
}

impl Shell {
    fn run_batch(&mut self, sql: &str) -> i32 {
        let statements = split_sql(sql);
        if statements.is_empty() {
            return 0;
        }
        for stmt in statements {
            match self.execute(&stmt) {
                Ok(result) => print_result(&result),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
        }
        0
    }

    fn execute(&mut self, sql: &str) -> Result<QueryResult, DbError> {
        let start = Instant::now();
        let result = self.db.execute(sql);
        if self.timer {
            let elapsed = start.elapsed();
            if result.is_ok() {
                eprintln!("Time: {:.3} ms", elapsed.as_secs_f64() * 1000.0);
            }
        }
        result
    }

    fn interactive(&mut self, path: &str) {
        println!("SiltDB {} on {path}", env!("CARGO_PKG_VERSION"));
        println!("Type .help for commands, .quit to exit.");
        let stdin = io::stdin();
        let mut buffer = String::new();
        loop {
            let prompt = if buffer.trim().is_empty() {
                "siltdb> "
            } else {
                "   ...> "
            };
            print!("{prompt}");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let n = stdin.lock().read_line(&mut line).unwrap_or(0);
            if n == 0 {
                if !buffer.trim().is_empty() {
                    let _ = self.exec_buffer(&mut buffer);
                }
                break;
            }
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if buffer.trim().is_empty() && trimmed.trim_start().starts_with('.') {
                if !self.meta(trimmed.trim()) {
                    break;
                }
                continue;
            }
            if buffer.is_empty() && trimmed.trim_start().starts_with('!') {
                self.recall(trimmed.trim());
                continue;
            }
            buffer.push_str(trimmed);
            buffer.push('\n');
            while let Some(pos) = top_level_semicolon(&buffer) {
                let stmt = buffer[..pos].trim().to_string();
                buffer = buffer[pos + 1..].to_string();
                if !stmt.is_empty() {
                    self.history.push(stmt.clone());
                    match self.execute(&stmt) {
                        Ok(result) => print_result(&result),
                        Err(e) => eprintln!("error: {e}"),
                    }
                }
            }
        }
        if let Err(e) = self.db.close() {
            eprintln!("error on close: {e}");
        }
    }

    fn exec_buffer(&mut self, buffer: &mut String) -> i32 {
        let stmts = split_sql(buffer);
        buffer.clear();
        for stmt in stmts {
            self.history.push(stmt.clone());
            match self.execute(&stmt) {
                Ok(result) => print_result(&result),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
        }
        0
    }

    fn recall(&mut self, line: &str) {
        let index = line[1..].trim().parse::<usize>().ok();
        let Some(index) = index else {
            eprintln!("usage: !N");
            return;
        };
        if index == 0 || index > self.history.len() {
            eprintln!("history has {} entries", self.history.len());
            return;
        }
        let stmt = self.history[index - 1].clone();
        println!("{stmt}");
        self.history.push(stmt.clone());
        match self.execute(&stmt) {
            Ok(result) => print_result(&result),
            Err(e) => eprintln!("error: {e}"),
        }
    }

    fn meta(&mut self, line: &str) -> bool {
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        match cmd {
            ".quit" | ".exit" | ".q" => return false,
            ".help" | ".h" => help(),
            ".tables" => {
                let mut names: Vec<&String> = self.db.catalog().tables.keys().collect();
                names.sort();
                for name in names {
                    println!("{name}");
                }
            }
            ".schema" => {
                let table = parts.next();
                self.schema(table);
            }
            ".dump" => self.dump(),
            ".import" => {
                let rest: Vec<&str> = parts.collect();
                if rest.len() < 2 {
                    eprintln!("usage: .import FILE TABLE [--header]");
                    return true;
                }
                let header = rest.contains(&"--header");
                let file = rest[0];
                let table = rest[1];
                if let Err(e) = self.import(file, table, header) {
                    eprintln!("import failed: {e}");
                }
            }
            ".timer" => {
                self.timer = match parts.next() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !self.timer,
                };
                println!("timer {}", if self.timer { "on" } else { "off" });
            }
            ".history" => {
                for (i, h) in self.history.iter().enumerate() {
                    println!("{:4}  {}", i + 1, h.replace('\n', " "));
                }
            }
            ".vacuum" => match self.db.vacuum() {
                Ok(n) => println!("vacuumed {n} dead row version(s)"),
                Err(e) => eprintln!("error: {e}"),
            },
            ".checkpoint" => match self.db.checkpoint() {
                Ok(()) => println!("checkpoint complete"),
                Err(e) => eprintln!("error: {e}"),
            },
            "" => {}
            other => eprintln!("unknown command {other}; try .help"),
        }
        true
    }

    fn schema(&mut self, table: Option<&str>) {
        match table {
            Some(name) => {
                if let Some(t) = self.db.catalog().table(name) {
                    print!("{}", table_ddl(t));
                    for idx in &t.indexes {
                        if !idx.primary {
                            println!("{}", index_ddl(t, idx));
                        }
                    }
                } else {
                    eprintln!("no such table: {name}");
                }
            }
            None => {
                let mut names: Vec<String> = self.db.catalog().tables.keys().cloned().collect();
                names.sort();
                for name in names {
                    if let Some(t) = self.db.catalog().table(&name) {
                        print!("{}", table_ddl(t));
                        for idx in &t.indexes {
                            if !idx.primary {
                                println!("{}", index_ddl(t, idx));
                            }
                        }
                    }
                }
            }
        }
    }

    fn dump(&mut self) {
        let order = self.dump_order();
        for name in &order {
            self.schema(Some(name));
        }
        println!("BEGIN;");
        for name in &order {
            let sql = format!("SELECT * FROM {}", quote_ident(name));
            match self.db.execute(&sql) {
                Ok(result) => {
                    for row in result.rows {
                        let vals = row
                            .iter()
                            .map(|v| v.sql_literal())
                            .collect::<Vec<_>>()
                            .join(", ");
                        println!("INSERT INTO {} VALUES ({});", quote_ident(name), vals);
                    }
                }
                Err(e) => eprintln!("dump failed for {name}: {e}"),
            }
        }
        println!("COMMIT;");
    }

    /// Tables with every referenced table before the tables that refer to it.
    fn dump_order(&self) -> Vec<String> {
        let tables = &self.db.catalog().tables;
        let mut order: Vec<String> = Vec::new();
        while order.len() < tables.len() {
            let before = order.len();
            for (name, t) in tables {
                let ready = t
                    .foreign_keys
                    .iter()
                    .all(|fk| fk.ref_table == *name || order.contains(&fk.ref_table));
                if ready && !order.contains(name) {
                    order.push(name.clone());
                }
            }
            if order.len() == before {
                break;
            }
        }
        order
    }

    fn import(&mut self, file: &str, table: &str, header: bool) -> Result<(), DbError> {
        let schema = self
            .db
            .catalog()
            .table(table)
            .ok_or_else(|| DbError::Runtime(format!("no such table: {table}")))?
            .clone();
        let text = std::fs::read_to_string(file)?;
        let mut records = parse_csv(&text)?;
        if header && !records.is_empty() {
            records.remove(0);
        }
        let sql = format!(
            "INSERT INTO {} VALUES ({})",
            quote_ident(table),
            vec!["?"; schema.columns.len()].join(", ")
        );
        let insert = self.db.prepare(&sql)?;
        self.db.execute("BEGIN")?;
        let result = self.import_rows(insert, &records, schema.columns.len());
        if result.is_err() {
            let _ = self.db.execute("ROLLBACK");
        }
        result?;
        println!("imported {} row(s) into {table}", records.len());
        Ok(())
    }

    fn import_rows(
        &mut self,
        mut insert: PreparedStatement,
        records: &[Vec<String>],
        width: usize,
    ) -> Result<(), DbError> {
        for fields in records {
            if fields.len() != width {
                return Err(DbError::Runtime(format!(
                    "CSV row has {} fields, expected {width}",
                    fields.len(),
                )));
            }
            let params: Vec<Value> = fields.iter().cloned().map(Value::Text).collect();
            insert.bind_all(&params)?;
            insert.execute(&mut self.db)?;
        }
        self.db.execute("COMMIT")?;
        Ok(())
    }
}

fn table_ddl(t: &TableSchema) -> String {
    let mut parts = Vec::new();
    for c in &t.columns {
        let mut s = format!("{} {}", quote_ident(&c.name), c.ty);
        if c.not_null {
            s.push_str(" NOT NULL");
        }
        if let Some(d) = &c.default_sql {
            s.push_str(&format!(" DEFAULT {d}"));
        }
        parts.push(s);
    }
    for fk in &t.foreign_keys {
        parts.push(format!(
            "FOREIGN KEY ({}) REFERENCES {} ({})",
            fk.columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", "),
            quote_ident(&fk.ref_table),
            fk.ref_columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for check in &t.checks {
        parts.push(format!("CHECK ({check})"));
    }
    if let Some(pk) = t.indexes.iter().find(|i| i.primary) {
        parts.push(format!(
            "PRIMARY KEY ({})",
            pk.columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    format!(
        "CREATE TABLE {} ({});\n",
        quote_ident(&t.name),
        parts.join(", ")
    )
}

fn index_ddl(t: &TableSchema, idx: &IndexSchema) -> String {
    format!(
        "CREATE {}INDEX {} ON {} ({});",
        if idx.unique { "UNIQUE " } else { "" },
        quote_ident(&idx.name),
        quote_ident(&t.name),
        idx.columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn print_result(result: &QueryResult) {
    if !result.columns.is_empty() {
        print_table(&result.columns, &result.rows);
        if result.rows.len() != 1 {
            println!("({} rows)", result.rows.len());
        } else {
            println!("(1 row)");
        }
    } else if result.affected > 0 {
        println!("{} row(s) affected", result.affected);
    }
    if let Some(message) = &result.message {
        if result.columns.is_empty() && result.affected == 0 {
            println!("{message}");
        }
    }
}

fn print_table(columns: &[String], rows: &[Vec<Value>]) {
    let display: Vec<Vec<String>> = rows.iter().map(|r| r.iter().map(cell).collect()).collect();
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in &display {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let border: String = widths
        .iter()
        .map(|w| format!("+{}", "-".repeat(*w + 2)))
        .collect::<String>()
        + "+";
    println!("{border}");
    let header = columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!(" {:<width$} ", c, width = widths[i]))
        .collect::<Vec<_>>()
        .join("|");
    println!("|{header}|");
    println!("{border}");
    for row in &display {
        let line = row
            .iter()
            .enumerate()
            .map(|(i, c)| format!(" {:<width$} ", c, width = widths[i]))
            .collect::<Vec<_>>()
            .join("|");
        println!("|{line}|");
    }
    println!("{border}");
}

fn cell(v: &Value) -> String {
    match v {
        Value::Blob(b) => {
            if b.len() <= 24 {
                v.to_string()
            } else {
                let mut s = String::from("x'");
                for byte in b.iter().take(20) {
                    s.push_str(&format!("{byte:02x}"));
                }
                s.push_str("...'");
                s
            }
        }
        Value::Text(s) => {
            if s.chars().count() <= 80 {
                s.clone()
            } else {
                format!("{}...", s.chars().take(77).collect::<String>())
            }
        }
        other => other.to_string(),
    }
}

fn help() {
    println!(
        "Meta commands:\n\
         .tables                 list tables\n\
         .schema [TABLE]         show CREATE statements\n\
         .dump                   dump schema and rows as SQL\n\
         .import FILE TABLE [--header]   import CSV\n\
         .timer on|off           toggle timing\n\
         .history                show command history\n\
         .vacuum                 reclaim dead row versions\n\
         .checkpoint             flush pages and WAL\n\
         .quit                   exit\n\
         !N                      re-run history entry N\n\
         SQL statements end with a semicolon."
    );
}

fn split_sql(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    let bytes = input.as_bytes();
    let mut single = false;
    let mut double = false;
    let mut line_comment = false;
    let mut block_comment = false;
    while pos < bytes.len() {
        let c = bytes[pos];
        if line_comment {
            if c == b'\n' {
                line_comment = false;
            }
            pos += 1;
            continue;
        }
        if block_comment {
            if c == b'*' && bytes.get(pos + 1) == Some(&b'/') {
                block_comment = false;
                pos += 2;
            } else {
                pos += 1;
            }
            continue;
        }
        if single {
            if c == b'\'' {
                if bytes.get(pos + 1) == Some(&b'\'') {
                    pos += 2;
                } else {
                    single = false;
                    pos += 1;
                }
            } else {
                pos += 1;
            }
            continue;
        }
        if double {
            if c == b'"' {
                if bytes.get(pos + 1) == Some(&b'"') {
                    pos += 2;
                } else {
                    double = false;
                    pos += 1;
                }
            } else {
                pos += 1;
            }
            continue;
        }
        if c == b'-' && bytes.get(pos + 1) == Some(&b'-') {
            line_comment = true;
            pos += 2;
        } else if c == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            block_comment = true;
            pos += 2;
        } else if c == b'\'' {
            single = true;
            pos += 1;
        } else if c == b'"' {
            double = true;
            pos += 1;
        } else if c == b';' {
            let stmt = input[start..pos].trim();
            if !stmt.is_empty() {
                out.push(stmt.to_string());
            }
            pos += 1;
            start = pos;
        } else {
            pos += 1;
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn top_level_semicolon(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut single = false;
    let mut double = false;
    let mut line_comment = false;
    let mut block_comment = false;
    while pos < bytes.len() {
        let c = bytes[pos];
        if line_comment {
            if c == b'\n' {
                line_comment = false;
            }
            pos += 1;
            continue;
        }
        if block_comment {
            if c == b'*' && bytes.get(pos + 1) == Some(&b'/') {
                block_comment = false;
                pos += 2;
            } else {
                pos += 1;
            }
            continue;
        }
        if single {
            if c == b'\'' {
                if bytes.get(pos + 1) == Some(&b'\'') {
                    pos += 2;
                } else {
                    single = false;
                    pos += 1;
                }
            } else {
                pos += 1;
            }
            continue;
        }
        if double {
            if c == b'"' {
                if bytes.get(pos + 1) == Some(&b'"') {
                    pos += 2;
                } else {
                    double = false;
                    pos += 1;
                }
            } else {
                pos += 1;
            }
            continue;
        }
        match c {
            b'-' if bytes.get(pos + 1) == Some(&b'-') => {
                line_comment = true;
                pos += 2;
            }
            b'/' if bytes.get(pos + 1) == Some(&b'*') => {
                block_comment = true;
                pos += 2;
            }
            b'\'' => {
                single = true;
                pos += 1;
            }
            b'"' => {
                double = true;
                pos += 1;
            }
            b';' => return Some(pos),
            _ => pos += 1,
        }
    }
    None
}

/// Split CSV text into records. Quoted fields may contain commas, doubled
/// quotes and line breaks; blank lines are skipped.
fn parse_csv(text: &str) -> Result<Vec<Vec<String>>, DbError> {
    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => {
                quoted = !quoted;
                was_quoted = true;
            }
            ',' if !quoted => fields.push(std::mem::take(&mut current)),
            '\r' if !quoted && chars.peek() == Some(&'\n') => {}
            '\n' if !quoted => {
                if !fields.is_empty() || !current.trim().is_empty() || was_quoted {
                    fields.push(std::mem::take(&mut current));
                    records.push(std::mem::take(&mut fields));
                }
                current.clear();
                was_quoted = false;
            }
            c => current.push(c),
        }
    }
    if quoted {
        return Err(DbError::Runtime("unterminated quote in CSV".into()));
    }
    if !fields.is_empty() || !current.trim().is_empty() || was_quoted {
        fields.push(current);
        records.push(fields);
    }
    Ok(records)
}
