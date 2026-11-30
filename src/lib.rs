#![forbid(unsafe_code)]
//! SiltDB: a small relational database written from scratch in Rust.
//!
//! The engine is deliberately dependency free. Storage is a checksummed,
//! page-oriented heap with a B+tree index layer, protected by a redo-only
//! write-ahead log. SQL is parsed by a hand-written lexer and Pratt parser and
//! executed by a materialising vectorised executor.

pub mod catalog;
pub mod engine;
pub mod error;
pub mod exec;
pub mod plan;
pub mod sql;
pub mod storage;
pub mod types;

pub use engine::{Database, PreparedStatement, QueryResult};
pub use error::{DbError, DbResult};
pub use types::{DataType, Value};
