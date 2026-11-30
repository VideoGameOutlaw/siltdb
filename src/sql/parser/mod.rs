mod ddl;
mod expr;
use crate::error::{DbError, DbResult};
use crate::sql::ast::*;
use crate::sql::lexer::{tokenize, Symbol, Token, TokenKind};
use crate::types::{DataType, Value};

pub fn parse_statement(sql: &str) -> DbResult<Statement> {
    let mut p = Parser::new(sql)?;
    let stmt = p.statement()?;
    p.eat_symbol(Symbol::Semicolon);
    p.expect_eof()?;
    Ok(stmt)
}

pub fn parse_expression(sql: &str) -> DbResult<Expr> {
    let mut p = Parser::new(sql)?;
    let expr = p.expr()?;
    p.expect_eof()?;
    Ok(expr)
}

pub fn count_parameters(sql: &str) -> DbResult<usize> {
    let tokens = tokenize(sql)?;
    Ok(tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Param))
        .count())
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    param_count: usize,
    depth: usize,
}

/// Nesting limit for parentheses, subqueries and other recursive syntax. Keeps
/// parsing, planning and evaluation within a 2 MiB thread stack.
const MAX_NESTING: usize = 48;
/// Limit on chained operators. They build left-deep trees.
const MAX_CHAIN: usize = 400;
/// Limit on joins and UNION terms, whose plans are executed recursively.
const MAX_LINKS: usize = 64;

impl Parser {
    pub fn new(sql: &str) -> DbResult<Parser> {
        Ok(Parser {
            tokens: tokenize(sql)?,
            pos: 0,
            param_count: 0,
            depth: 0,
        })
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> DbResult<T>) -> DbResult<T> {
        if self.depth >= MAX_NESTING {
            return Err(self.err_here("statement is nested too deeply"));
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_n(&self, n: usize) -> &Token {
        self.tokens
            .get(self.pos + n)
            .unwrap_or_else(|| self.tokens.last().unwrap())
    }

    fn next(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn err_here(&self, msg: &str) -> DbError {
        DbError::ParseError {
            message: msg.to_string(),
            position: self.peek().start,
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn peek_kw(&self, n: usize, kw: &str) -> bool {
        matches!(&self.peek_n(n).kind, TokenKind::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> DbResult<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err_here(&format!("expected {kw}")))
        }
    }

    fn is_sym(&self, s: Symbol) -> bool {
        matches!(self.peek().kind, TokenKind::Symbol(x) if x == s)
    }

    fn eat_symbol(&mut self, s: Symbol) -> bool {
        if self.is_sym(s) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_symbol(&mut self, s: Symbol) -> DbResult<()> {
        if self.eat_symbol(s) {
            Ok(())
        } else {
            Err(self.err_here(&format!("expected {}", symbol_name(s))))
        }
    }

    fn expect_eof(&self) -> DbResult<()> {
        if matches!(self.peek().kind, TokenKind::Eof) {
            Ok(())
        } else {
            Err(self.err_here("unexpected trailing input"))
        }
    }

    fn ident(&mut self) -> DbResult<String> {
        match self.next().kind {
            TokenKind::Word(w) => Ok(w.to_ascii_lowercase()),
            TokenKind::QuotedIdent(w) => Ok(w),
            _ => Err(DbError::ParseError {
                message: "expected an identifier".into(),
                position: self.tokens[self.pos.saturating_sub(1)].start,
            }),
        }
    }

    fn alias(&mut self) -> DbResult<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.ident()?));
        }
        if let TokenKind::QuotedIdent(_) = self.peek().kind {
            return Ok(Some(self.ident()?));
        }
        if let TokenKind::Word(w) = &self.peek().kind {
            if !is_clause_keyword(w) {
                let w = w.clone();
                self.next();
                return Ok(Some(w.to_ascii_lowercase()));
            }
        }
        Ok(None)
    }

    fn statement(&mut self) -> DbResult<Statement> {
        self.nested(Self::statement_inner)
    }

    fn statement_inner(&mut self) -> DbResult<Statement> {
        if self.eat_kw("EXPLAIN") {
            let analyze = self.eat_kw("ANALYZE");
            let stmt = self.statement()?;
            return Ok(Statement::Explain {
                analyze,
                statement: Box::new(stmt),
            });
        }
        if self.eat_kw("CREATE") {
            return self.create();
        }
        if self.eat_kw("DROP") {
            return self.drop_stmt();
        }
        if self.eat_kw("INSERT") {
            return self.insert();
        }
        if self.is_kw("SELECT") || self.is_kw("WITH") {
            return Ok(Statement::Select(self.select()?));
        }
        if self.eat_kw("UPDATE") {
            return self.update();
        }
        if self.eat_kw("DELETE") {
            return self.delete();
        }
        if self.eat_kw("BEGIN") {
            self.eat_kw("TRANSACTION");
            return Ok(Statement::Begin);
        }
        if self.eat_kw("COMMIT") || self.eat_kw("END") {
            self.eat_kw("TRANSACTION");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") || self.eat_kw("ABORT") {
            self.eat_kw("TRANSACTION");
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("ANALYZE") {
            let table = if matches!(
                self.peek().kind,
                TokenKind::Word(_) | TokenKind::QuotedIdent(_)
            ) && !self.is_kw(";")
            {
                Some(self.ident()?)
            } else {
                None
            };
            return Ok(Statement::Analyze { table });
        }
        Err(self.err_here("expected a SQL statement"))
    }

    fn insert(&mut self) -> DbResult<Statement> {
        self.expect_kw("INTO")?;
        let table = self.ident()?;
        let columns = if self.eat_symbol(Symbol::LParen) {
            let cols = self.ident_list()?;
            self.expect_symbol(Symbol::RParen)?;
            Some(cols)
        } else {
            None
        };
        let source = if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect_symbol(Symbol::LParen)?;
                let mut row = Vec::new();
                if !self.is_sym(Symbol::RParen) {
                    loop {
                        row.push(self.expr()?);
                        if !self.eat_symbol(Symbol::Comma) {
                            break;
                        }
                    }
                }
                self.expect_symbol(Symbol::RParen)?;
                if row.is_empty() {
                    return Err(self.err_here("VALUES row cannot be empty"));
                }
                rows.push(row);
                if !self.eat_symbol(Symbol::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else if self.is_kw("SELECT") || self.is_kw("WITH") {
            InsertSource::Select(Box::new(self.select()?))
        } else {
            return Err(self.err_here("expected VALUES or SELECT"));
        };
        Ok(Statement::Insert(Insert {
            table,
            columns,
            source,
        }))
    }

    fn update(&mut self) -> DbResult<Statement> {
        let table = self.ident()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect_symbol(Symbol::Eq)?;
            let expr = self.expr()?;
            assignments.push((col, expr));
            if !self.eat_symbol(Symbol::Comma) {
                break;
            }
        }
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Statement::Update(Update {
            table,
            assignments,
            filter,
        }))
    }

    fn delete(&mut self) -> DbResult<Statement> {
        self.expect_kw("FROM")?;
        let table = self.ident()?;
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Statement::Delete(Delete { table, filter }))
    }

    fn select(&mut self) -> DbResult<Select> {
        self.nested(Self::select_inner)
    }

    fn select_inner(&mut self) -> DbResult<Select> {
        let mut with = Vec::new();
        if self.eat_kw("WITH") {
            loop {
                let name = self.ident()?;
                let columns = if self.eat_symbol(Symbol::LParen) {
                    let cols = self.ident_list()?;
                    self.expect_symbol(Symbol::RParen)?;
                    Some(cols)
                } else {
                    None
                };
                self.expect_kw("AS")?;
                self.expect_symbol(Symbol::LParen)?;
                let query = self.select()?;
                self.expect_symbol(Symbol::RParen)?;
                with.push(Cte {
                    name,
                    columns,
                    query: Box::new(query),
                });
                if !self.eat_symbol(Symbol::Comma) {
                    break;
                }
            }
        }
        let body = self.set_expr()?;
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                let asc = if self.eat_kw("DESC") {
                    false
                } else {
                    self.eat_kw("ASC");
                    true
                };
                order_by.push(OrderItem { expr, asc });
                if !self.eat_symbol(Symbol::Comma) {
                    break;
                }
            }
        }
        let limit = if self.eat_kw("LIMIT") {
            Some(self.expr()?)
        } else {
            None
        };
        let offset = if self.eat_kw("OFFSET") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Select {
            with,
            body: Box::new(body),
            order_by,
            limit,
            offset,
        })
    }

    fn set_expr(&mut self) -> DbResult<SetExpr> {
        let mut left = SetExpr::Select(Box::new(self.select_core()?));
        let mut links = 0;
        while self.eat_kw("UNION") {
            links += 1;
            if links > MAX_LINKS {
                return Err(self.err_here("too many UNION terms"));
            }
            let all = self.eat_kw("ALL");
            if !all {
                self.eat_kw("DISTINCT");
            }
            let right = SetExpr::Select(Box::new(self.select_core()?));
            left = SetExpr::Union {
                all,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn select_core(&mut self) -> DbResult<SelectCore> {
        self.expect_kw("SELECT")?;
        let distinct = if self.eat_kw("DISTINCT") {
            true
        } else {
            self.eat_kw("ALL");
            false
        };
        let mut projection = Vec::new();
        loop {
            projection.push(self.select_item()?);
            if !self.eat_symbol(Symbol::Comma) {
                break;
            }
        }
        let mut from = Vec::new();
        if self.eat_kw("FROM") {
            loop {
                from.push(self.parse_from_item()?);
                if !self.eat_symbol(Symbol::Comma) {
                    break;
                }
            }
        }
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.expr()?);
                if !self.eat_symbol(Symbol::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("HAVING") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(SelectCore {
            distinct,
            projection,
            from,
            filter,
            group_by,
            having,
        })
    }

    fn select_item(&mut self) -> DbResult<SelectItem> {
        if self.eat_symbol(Symbol::Star) {
            return Ok(SelectItem::Wildcard);
        }
        if let TokenKind::Word(_) | TokenKind::QuotedIdent(_) = &self.peek().kind {
            if matches!(self.peek_n(1).kind, TokenKind::Symbol(Symbol::Dot))
                && matches!(self.peek_n(2).kind, TokenKind::Symbol(Symbol::Star))
            {
                let table = self.ident()?;
                self.expect_symbol(Symbol::Dot)?;
                self.expect_symbol(Symbol::Star)?;
                return Ok(SelectItem::QualifiedWildcard(table));
            }
        }
        let expr = self.expr()?;
        let alias = self.alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_from_item(&mut self) -> DbResult<FromItem> {
        let mut item = self.parse_from_primary()?;
        let mut links = 0;
        loop {
            links += 1;
            if links > MAX_LINKS {
                return Err(self.err_here("too many joins"));
            }
            let kind = if self.eat_kw("JOIN") {
                JoinKind::Inner
            } else if self.eat_kw("INNER") {
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.eat_kw("LEFT") {
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Left
            } else if self.eat_kw("CROSS") {
                self.expect_kw("JOIN")?;
                JoinKind::Cross
            } else {
                break;
            };
            let right = self.parse_from_primary()?;
            let on = if kind != JoinKind::Cross || self.is_kw("ON") {
                if self.eat_kw("ON") {
                    Some(self.expr()?)
                } else {
                    None
                }
            } else {
                None
            };
            item = FromItem::Join {
                left: Box::new(item),
                right: Box::new(right),
                kind,
                on,
            };
        }
        Ok(item)
    }

    fn parse_from_primary(&mut self) -> DbResult<FromItem> {
        if self.eat_symbol(Symbol::LParen) {
            let query = self.select()?;
            self.expect_symbol(Symbol::RParen)?;
            let alias = self.alias()?.unwrap_or_else(|| "subquery".into());
            return Ok(FromItem::Subquery {
                query: Box::new(query),
                alias,
            });
        }
        let name = self.ident()?;
        let alias = self.alias()?;
        Ok(FromItem::Table { name, alias })
    }

    fn ident_list(&mut self) -> DbResult<Vec<String>> {
        let mut out = Vec::new();
        loop {
            out.push(self.ident()?);
            if !self.eat_symbol(Symbol::Comma) {
                break;
            }
        }
        Ok(out)
    }
}

pub(super) fn is_clause_keyword(w: &str) -> bool {
    matches!(
        w.to_ascii_uppercase().as_str(),
        "FROM"
            | "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "ON"
            | "AND"
            | "OR"
            | "AS"
            | "SET"
            | "VALUES"
            | "RETURNING"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "ASC"
            | "DESC"
            | "IS"
            | "ISNULL"
            | "NOTNULL"
            | "IN"
            | "BETWEEN"
            | "LIKE"
            | "NOT"
    )
}

fn symbol_name(s: Symbol) -> &'static str {
    match s {
        Symbol::LParen => "(",
        Symbol::RParen => ")",
        Symbol::Comma => ",",
        Symbol::Semicolon => ";",
        Symbol::Dot => ".",
        Symbol::Star => "*",
        Symbol::Plus => "+",
        Symbol::Minus => "-",
        Symbol::Slash => "/",
        Symbol::Percent => "%",
        Symbol::Eq => "=",
        Symbol::Ne => "<>",
        Symbol::Lt => "<",
        Symbol::Le => "<=",
        Symbol::Gt => ">",
        Symbol::Ge => ">=",
        Symbol::Concat => "||",
    }
}
