use super::*;

impl Parser {
    pub(super) fn expr(&mut self) -> DbResult<Expr> {
        self.expr_bp(0)
    }

    pub(super) fn expr_bp(&mut self, min_bp: u8) -> DbResult<Expr> {
        self.nested(|p| p.expr_bp_inner(min_bp))
    }

    fn expr_bp_inner(&mut self, min_bp: u8) -> DbResult<Expr> {
        let mut lhs = self.prefix()?;
        let mut links = 0;
        loop {
            // A long operator chain is a left-deep tree; the evaluator walks it
            // recursively, so its length is bounded like any other depth.
            links += if matches!(lhs, Expr::Binary { .. }) {
                1
            } else {
                8
            };
            if links > MAX_CHAIN {
                return Err(self.err_here("expression has too many operators in a row"));
            }
            if min_bp <= 5 {
                if self.is_kw("IS") {
                    self.next();
                    let negated = self.eat_kw("NOT");
                    self.expect_kw("NULL")?;
                    lhs = Expr::IsNull {
                        expr: Box::new(lhs),
                        negated,
                    };
                    continue;
                }
                let mut negated = false;
                if self.is_kw("NOT")
                    && (self.peek_kw(1, "IN")
                        || self.peek_kw(1, "BETWEEN")
                        || self.peek_kw(1, "LIKE"))
                {
                    self.next();
                    negated = true;
                }
                if self.eat_kw("IN") {
                    self.expect_symbol(Symbol::LParen)?;
                    if self.is_kw("SELECT") || self.is_kw("WITH") {
                        let query = self.select()?;
                        self.expect_symbol(Symbol::RParen)?;
                        lhs = Expr::InSubquery {
                            expr: Box::new(lhs),
                            query: Box::new(query),
                            negated,
                        };
                    } else {
                        let mut list = Vec::new();
                        if !self.is_sym(Symbol::RParen) {
                            loop {
                                list.push(self.expr()?);
                                if !self.eat_symbol(Symbol::Comma) {
                                    break;
                                }
                            }
                        }
                        self.expect_symbol(Symbol::RParen)?;
                        lhs = Expr::InList {
                            expr: Box::new(lhs),
                            list,
                            negated,
                        };
                    }
                    continue;
                }
                if self.eat_kw("BETWEEN") {
                    let low = self.expr_bp(6)?;
                    self.expect_kw("AND")?;
                    let high = self.expr_bp(6)?;
                    lhs = Expr::Between {
                        expr: Box::new(lhs),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                    };
                    continue;
                }
                if self.eat_kw("LIKE") {
                    let pattern = self.expr_bp(6)?;
                    if self.eat_kw("ESCAPE") {
                        let escape = self.expr_bp(6)?;
                        lhs = Expr::Function {
                            name: "like_escape".into(),
                            args: vec![lhs, pattern, escape],
                            distinct: false,
                            star: false,
                        };
                        if negated {
                            lhs = Expr::Unary {
                                op: UnaryOp::Not,
                                expr: Box::new(lhs),
                            };
                        }
                        continue;
                    }
                    lhs = Expr::Like {
                        expr: Box::new(lhs),
                        pattern: Box::new(pattern),
                        negated,
                    };
                    continue;
                }
            }
            let (op, lbp, rbp) = match &self.peek().kind {
                TokenKind::Word(w) if w.eq_ignore_ascii_case("OR") => (BinaryOp::Or, 1, 2),
                TokenKind::Word(w) if w.eq_ignore_ascii_case("AND") => (BinaryOp::And, 3, 4),
                TokenKind::Symbol(Symbol::Eq) => (BinaryOp::Eq, 5, 6),
                TokenKind::Symbol(Symbol::Ne) => (BinaryOp::Ne, 5, 6),
                TokenKind::Symbol(Symbol::Lt) => (BinaryOp::Lt, 5, 6),
                TokenKind::Symbol(Symbol::Le) => (BinaryOp::Le, 5, 6),
                TokenKind::Symbol(Symbol::Gt) => (BinaryOp::Gt, 5, 6),
                TokenKind::Symbol(Symbol::Ge) => (BinaryOp::Ge, 5, 6),
                TokenKind::Symbol(Symbol::Concat) => (BinaryOp::Concat, 7, 8),
                TokenKind::Symbol(Symbol::Plus) => (BinaryOp::Add, 9, 10),
                TokenKind::Symbol(Symbol::Minus) => (BinaryOp::Sub, 9, 10),
                TokenKind::Symbol(Symbol::Star) => (BinaryOp::Mul, 11, 12),
                TokenKind::Symbol(Symbol::Slash) => (BinaryOp::Div, 11, 12),
                TokenKind::Symbol(Symbol::Percent) => (BinaryOp::Mod, 11, 12),
                _ => break,
            };
            if lbp < min_bp {
                break;
            }
            self.next();
            let rhs = self.expr_bp(rbp)?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    pub(super) fn prefix(&mut self) -> DbResult<Expr> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Number(text) => {
                self.next();
                let value = if text.contains('.') || text.contains('e') || text.contains('E') {
                    Value::Real(
                        text.parse::<f64>()
                            .map_err(|_| self.err_here("invalid REAL literal"))?,
                    )
                } else {
                    // An integer too large for 64 bits is read as a REAL.
                    match text.parse::<i64>() {
                        Ok(i) => Value::Integer(i),
                        Err(_) => Value::Real(
                            text.parse::<f64>()
                                .map_err(|_| self.err_here("invalid integer literal"))?,
                        ),
                    }
                };
                Ok(Expr::Literal(value))
            }
            TokenKind::Str(s) => {
                self.next();
                Ok(Expr::Literal(Value::Text(s)))
            }
            TokenKind::Blob(b) => {
                self.next();
                Ok(Expr::Literal(Value::Blob(b)))
            }
            TokenKind::Param => {
                self.next();
                let idx = self.param_count;
                self.param_count += 1;
                Ok(Expr::Parameter(idx))
            }
            TokenKind::Symbol(Symbol::LParen) => {
                self.next();
                if self.is_kw("SELECT") || self.is_kw("WITH") {
                    let q = self.select()?;
                    self.expect_symbol(Symbol::RParen)?;
                    Ok(Expr::ScalarSubquery(Box::new(q)))
                } else {
                    let e = self.expr()?;
                    self.expect_symbol(Symbol::RParen)?;
                    Ok(e)
                }
            }
            TokenKind::Symbol(Symbol::Minus) => {
                self.next();
                // The most negative integer has no positive counterpart.
                if matches!(&self.peek().kind, TokenKind::Number(n) if n == "9223372036854775808") {
                    self.next();
                    return Ok(Expr::Literal(Value::Integer(i64::MIN)));
                }
                let e = self.expr_bp(13)?;
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(e),
                })
            }
            TokenKind::Symbol(Symbol::Plus) => {
                self.next();
                let e = self.expr_bp(13)?;
                Ok(Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(e),
                })
            }
            TokenKind::Word(w) => {
                let upper = w.to_ascii_uppercase();
                match upper.as_str() {
                    "NULL" => {
                        self.next();
                        Ok(Expr::Literal(Value::Null))
                    }
                    "TRUE" => {
                        self.next();
                        Ok(Expr::Literal(Value::Boolean(true)))
                    }
                    "FALSE" => {
                        self.next();
                        Ok(Expr::Literal(Value::Boolean(false)))
                    }
                    "NOT" => {
                        self.next();
                        let e = self.expr_bp(5)?;
                        Ok(Expr::Unary {
                            op: UnaryOp::Not,
                            expr: Box::new(e),
                        })
                    }
                    "CASE" => {
                        self.next();
                        self.case_expr()
                    }
                    "CAST" => {
                        self.next();
                        self.expect_symbol(Symbol::LParen)?;
                        let e = self.expr()?;
                        self.expect_kw("AS")?;
                        let ty_word = self.ident()?;
                        let ty = DataType::from_sql(&ty_word)
                            .ok_or_else(|| self.err_here("unknown cast type"))?;
                        self.type_length()?;
                        self.expect_symbol(Symbol::RParen)?;
                        Ok(Expr::Cast {
                            expr: Box::new(e),
                            ty,
                        })
                    }
                    "EXISTS" => {
                        self.next();
                        self.expect_symbol(Symbol::LParen)?;
                        let q = self.select()?;
                        self.expect_symbol(Symbol::RParen)?;
                        Ok(Expr::Exists {
                            query: Box::new(q),
                            negated: false,
                        })
                    }
                    _ => self.column_or_function(),
                }
            }
            TokenKind::QuotedIdent(_) => self.column_or_function(),
            _ => Err(self.err_here("expected an expression")),
        }
    }

    pub(super) fn column_or_function(&mut self) -> DbResult<Expr> {
        let quoted = matches!(self.peek().kind, TokenKind::QuotedIdent(_));
        let name = self.ident()?;
        if !quoted && is_clause_keyword(&name) {
            return Err(self.err_here("reserved keyword cannot be used as a column name"));
        }
        if self.eat_symbol(Symbol::LParen) {
            let mut distinct = false;
            let mut star = false;
            let mut args = Vec::new();
            if self.eat_symbol(Symbol::Star) {
                star = true;
            } else {
                if self.eat_kw("DISTINCT") {
                    distinct = true;
                }
                if !self.is_sym(Symbol::RParen) {
                    loop {
                        args.push(self.expr()?);
                        if !self.eat_symbol(Symbol::Comma) {
                            break;
                        }
                    }
                }
            }
            self.expect_symbol(Symbol::RParen)?;
            return Ok(Expr::Function {
                name,
                args,
                distinct,
                star,
            });
        }
        if self.eat_symbol(Symbol::Dot) {
            let col = self.ident()?;
            Ok(Expr::Column {
                table: Some(name),
                name: col,
            })
        } else {
            Ok(Expr::Column { table: None, name })
        }
    }

    pub(super) fn case_expr(&mut self) -> DbResult<Expr> {
        let operand = if self.is_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let when = self.expr()?;
            self.expect_kw("THEN")?;
            let then = self.expr()?;
            whens.push((when, then));
        }
        if whens.is_empty() {
            return Err(self.err_here("CASE needs at least one WHEN"));
        }
        let otherwise = if self.eat_kw("ELSE") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        self.expect_kw("END")?;
        Ok(Expr::Case {
            operand,
            whens,
            otherwise,
        })
    }
}
