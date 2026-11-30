use super::*;

impl Parser {
    pub(super) fn create(&mut self) -> DbResult<Statement> {
        let unique = self.eat_kw("UNIQUE");
        if self.eat_kw("TABLE") {
            if unique {
                return Err(self.err_here("UNIQUE is not valid before TABLE"));
            }
            return self.create_table();
        }
        if self.eat_kw("INDEX") {
            return self.create_index(unique);
        }
        Err(self.err_here("expected TABLE or INDEX after CREATE"))
    }

    pub(super) fn create_table(&mut self) -> DbResult<Statement> {
        let if_not_exists = self.eat_if_not_exists();
        let name = self.ident()?;
        self.expect_symbol(Symbol::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        loop {
            if self.eat_kw("CONSTRAINT") {
                // Names are accepted and not kept.
                self.ident()?;
            }
            if self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("CHECK")
                || self.is_kw("FOREIGN")
            {
                constraints.push(self.table_constraint()?);
            } else {
                columns.push(self.column_def()?);
            }
            if !self.eat_symbol(Symbol::Comma) {
                break;
            }
        }
        self.expect_symbol(Symbol::RParen)?;
        Ok(Statement::CreateTable(CreateTable {
            name,
            if_not_exists,
            columns,
            constraints,
        }))
    }

    pub(super) fn eat_if_not_exists(&mut self) -> bool {
        if self.is_kw("IF") && self.peek_kw(1, "NOT") && self.peek_kw(2, "EXISTS") {
            self.next();
            self.next();
            self.next();
            true
        } else {
            false
        }
    }

    pub(super) fn eat_if_exists(&mut self) -> bool {
        if self.is_kw("IF") && self.peek_kw(1, "EXISTS") {
            self.next();
            self.next();
            true
        } else {
            false
        }
    }

    pub(super) fn column_def(&mut self) -> DbResult<ColumnDef> {
        let name = self.ident()?;
        let ty_word = self.ident()?;
        let ty_text = if ty_word == "double" && self.is_kw("PRECISION") {
            self.next();
            "double precision".to_string()
        } else {
            ty_word
        };
        let ty = DataType::from_sql(&ty_text)
            .ok_or_else(|| self.err_here(&format!("unknown type {ty_text}")))?;
        self.type_length()?;
        let mut constraints = Vec::new();
        loop {
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                constraints.push(ColumnConstraint::NotNull);
            } else if self.eat_kw("NULL") {
                constraints.push(ColumnConstraint::Null);
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                constraints.push(ColumnConstraint::PrimaryKey);
            } else if self.eat_kw("UNIQUE") {
                constraints.push(ColumnConstraint::Unique);
            } else if self.eat_kw("DEFAULT") {
                let expr = self.expr()?;
                constraints.push(ColumnConstraint::Default(expr));
            } else if self.eat_kw("CHECK") {
                self.expect_symbol(Symbol::LParen)?;
                let expr = self.expr()?;
                self.expect_symbol(Symbol::RParen)?;
                constraints.push(ColumnConstraint::Check(expr));
            } else if self.eat_kw("REFERENCES") {
                constraints.push(ColumnConstraint::References(self.ref_spec()?));
            } else if self.eat_kw("CONSTRAINT") {
                let _ = self.ident()?;
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name,
            ty,
            constraints,
        })
    }

    pub(super) fn ref_spec(&mut self) -> DbResult<RefSpec> {
        let table = self.ident()?;
        let mut columns = Vec::new();
        if self.eat_symbol(Symbol::LParen) {
            columns = self.ident_list()?;
            self.expect_symbol(Symbol::RParen)?;
        }
        Ok(RefSpec { table, columns })
    }

    pub(super) fn table_constraint(&mut self) -> DbResult<TableConstraint> {
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            self.expect_symbol(Symbol::LParen)?;
            let cols = self.ident_list()?;
            self.expect_symbol(Symbol::RParen)?;
            return Ok(TableConstraint::PrimaryKey(cols));
        }
        if self.eat_kw("UNIQUE") {
            self.expect_symbol(Symbol::LParen)?;
            let cols = self.ident_list()?;
            self.expect_symbol(Symbol::RParen)?;
            return Ok(TableConstraint::Unique(cols));
        }
        if self.eat_kw("CHECK") {
            self.expect_symbol(Symbol::LParen)?;
            let expr = self.expr()?;
            self.expect_symbol(Symbol::RParen)?;
            return Ok(TableConstraint::Check(expr));
        }
        self.expect_kw("FOREIGN")?;
        self.expect_kw("KEY")?;
        self.expect_symbol(Symbol::LParen)?;
        let columns = self.ident_list()?;
        self.expect_symbol(Symbol::RParen)?;
        self.expect_kw("REFERENCES")?;
        let reference = self.ref_spec()?;
        Ok(TableConstraint::ForeignKey { columns, reference })
    }

    pub(super) fn create_index(&mut self, unique: bool) -> DbResult<Statement> {
        let if_not_exists = self.eat_if_not_exists();
        let name = self.ident()?;
        self.expect_kw("ON")?;
        let table = self.ident()?;
        self.expect_symbol(Symbol::LParen)?;
        let columns = self.ident_list()?;
        self.expect_symbol(Symbol::RParen)?;
        Ok(Statement::CreateIndex(CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        }))
    }

    pub(super) fn drop_stmt(&mut self) -> DbResult<Statement> {
        if self.eat_kw("TABLE") {
            let if_exists = self.eat_if_exists();
            let name = self.ident()?;
            Ok(Statement::DropTable { name, if_exists })
        } else if self.eat_kw("INDEX") {
            let if_exists = self.eat_if_exists();
            let name = self.ident()?;
            Ok(Statement::DropIndex { name, if_exists })
        } else {
            Err(self.err_here("expected TABLE or INDEX after DROP"))
        }
    }

    /// `(n)` or `(n, m)` after a type name. Lengths are not enforced.
    pub(super) fn type_length(&mut self) -> DbResult<()> {
        if !self.eat_symbol(Symbol::LParen) {
            return Ok(());
        }
        loop {
            match self.next().kind {
                TokenKind::Number(_) => {}
                _ => return Err(self.err_here("expected a length after the type name")),
            }
            if !self.eat_symbol(Symbol::Comma) {
                break;
            }
        }
        self.expect_symbol(Symbol::RParen)
    }
}
