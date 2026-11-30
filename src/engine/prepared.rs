use crate::engine::{Database, QueryResult};
use crate::error::{DbError, DbResult};
use crate::sql::ast::Statement;
use crate::storage::vfs::Vfs;
use crate::types::Value;

pub struct PreparedStatement {
    pub statement: Statement,
    pub params: usize,
    pub bound: Vec<Option<Value>>,
}

impl PreparedStatement {
    pub fn parameter_count(&self) -> usize {
        self.params
    }

    pub fn bind(&mut self, index: usize, value: Value) -> DbResult<()> {
        if index >= self.params {
            return Err(DbError::Runtime(format!(
                "parameter index {} out of range",
                index + 1
            )));
        }
        if self.bound.len() < self.params {
            self.bound.resize(self.params, None);
        }
        self.bound[index] = Some(value);
        Ok(())
    }

    pub fn bind_all(&mut self, values: &[Value]) -> DbResult<()> {
        if values.len() != self.params {
            return Err(DbError::Runtime(format!(
                "statement needs {} parameter(s), got {}",
                self.params,
                values.len()
            )));
        }
        self.bound = values.iter().cloned().map(Some).collect();
        Ok(())
    }

    pub fn query<V: Vfs>(&self, db: &mut Database<V>) -> DbResult<QueryResult> {
        self.check()?;
        let values: Vec<Value> = self.bound.iter().cloned().map(Option::unwrap).collect();
        db.execute_statement(&self.statement, &values)
    }

    pub fn execute<V: Vfs>(&self, db: &mut Database<V>) -> DbResult<QueryResult> {
        self.query(db)
    }

    fn check(&self) -> DbResult<()> {
        if self.bound.len() != self.params {
            return Err(DbError::Runtime(format!(
                "{} parameter(s) were not bound",
                self.params.saturating_sub(self.bound.len())
            )));
        }
        if self.bound.iter().any(Option::is_none) {
            return Err(DbError::Runtime("not all parameters were bound".into()));
        }
        Ok(())
    }
}
