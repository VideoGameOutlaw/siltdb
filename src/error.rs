use std::fmt;
use std::io;

#[derive(Debug)]
pub enum DbError {
    Io(io::Error),
    Corrupted(String),
    Full,
    NotFound(String),
    DuplicateKey(String),
    ConstraintViolation(String),
    ParseError {
        message: String,
        position: usize,
    },
    Runtime(String),
    Internal(String),
    SerializationFailure,
    /// Another process (or another handle) has the database open.
    Locked(String),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "I/O error: {e}"),
            DbError::Corrupted(msg) => write!(f, "corrupt database: {msg}"),
            DbError::Full => write!(f, "database or disk is full"),
            DbError::NotFound(msg) => write!(f, "not found: {msg}"),
            DbError::DuplicateKey(msg) => write!(f, "duplicate key: {msg}"),
            DbError::ConstraintViolation(msg) => write!(f, "constraint violation: {msg}"),
            DbError::ParseError { message, position } => {
                write!(f, "parse error at byte {position}: {message}")
            }
            DbError::Runtime(msg) => write!(f, "{msg}"),
            DbError::Internal(msg) => write!(f, "internal error: {msg}"),
            DbError::Locked(path) => {
                write!(f, "{path} is in use by another process")
            }
            DbError::SerializationFailure => {
                write!(f, "could not serialize access due to concurrent update")
            }
        }
    }
}

impl std::error::Error for DbError {}

impl From<io::Error> for DbError {
    fn from(e: io::Error) -> Self {
        DbError::Io(e)
    }
}

pub type DbResult<T> = Result<T, DbError>;
