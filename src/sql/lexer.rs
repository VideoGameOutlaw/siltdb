use crate::error::{DbError, DbResult};

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    Word(String),
    QuotedIdent(String),
    Number(String),
    Str(String),
    Blob(Vec<u8>),
    Param,
    Symbol(Symbol),
    Eof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Symbol {
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Concat,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

pub fn tokenize(sql: &str) -> DbResult<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < bytes.len() {
        let c = bytes[pos];
        if c.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if c == b'-' && bytes.get(pos + 1) == Some(&b'-') {
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if c == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            let start = pos;
            pos += 2;
            let mut closed = false;
            while pos + 1 < bytes.len() {
                if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    pos += 2;
                    closed = true;
                    break;
                }
                pos += 1;
            }
            if !closed {
                return Err(err("unterminated block comment", start));
            }
            continue;
        }
        let start = pos;
        if (c == b'x' || c == b'X') && bytes.get(pos + 1) == Some(&b'\'') {
            pos += 2;
            let mut hex = Vec::new();
            loop {
                let ch = *bytes
                    .get(pos)
                    .ok_or_else(|| err("unterminated blob literal", start))?;
                if ch == b'\'' {
                    pos += 1;
                    break;
                }
                if !ch.is_ascii_hexdigit() {
                    return Err(err("invalid hex digit in blob literal", pos));
                }
                hex.push(ch);
                pos += 1;
            }
            if hex.len() % 2 != 0 {
                return Err(err(
                    "blob literal needs an even number of hex digits",
                    start,
                ));
            }
            let mut data = Vec::with_capacity(hex.len() / 2);
            for pair in hex.chunks(2) {
                let s = std::str::from_utf8(pair).unwrap();
                data.push(u8::from_str_radix(s, 16).unwrap());
            }
            out.push(Token {
                kind: TokenKind::Blob(data),
                start,
                end: pos,
            });
            continue;
        }
        if c == b'\'' {
            pos += 1;
            let mut s = String::new();
            loop {
                let ch = *bytes
                    .get(pos)
                    .ok_or_else(|| err("unterminated string literal", start))?;
                if ch == b'\'' {
                    if bytes.get(pos + 1) == Some(&b'\'') {
                        s.push('\'');
                        pos += 2;
                    } else {
                        pos += 1;
                        break;
                    }
                } else {
                    let ch_str = sql[pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| err("invalid UTF-8 in string", pos))?;
                    s.push(ch_str);
                    pos += ch_str.len_utf8();
                }
            }
            out.push(Token {
                kind: TokenKind::Str(s),
                start,
                end: pos,
            });
            continue;
        }
        if c == b'"' {
            pos += 1;
            let mut s = String::new();
            loop {
                let ch = *bytes
                    .get(pos)
                    .ok_or_else(|| err("unterminated quoted identifier", start))?;
                if ch == b'"' {
                    if bytes.get(pos + 1) == Some(&b'"') {
                        s.push('"');
                        pos += 2;
                    } else {
                        pos += 1;
                        break;
                    }
                } else {
                    let ch_str = sql[pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| err("invalid UTF-8 in identifier", pos))?;
                    s.push(ch_str);
                    pos += ch_str.len_utf8();
                }
            }
            out.push(Token {
                kind: TokenKind::QuotedIdent(s),
                start,
                end: pos,
            });
            continue;
        }
        if c.is_ascii_digit()
            || (c == b'.' && bytes.get(pos + 1).is_some_and(|b| b.is_ascii_digit()))
        {
            let mut seen_dot = false;
            while pos < bytes.len() {
                let ch = bytes[pos];
                if ch.is_ascii_digit() {
                    pos += 1;
                } else if ch == b'.' && !seen_dot {
                    seen_dot = true;
                    pos += 1;
                } else {
                    break;
                }
            }
            if pos < bytes.len() && (bytes[pos] == b'e' || bytes[pos] == b'E') {
                let save = pos;
                pos += 1;
                if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
                    pos += 1;
                }
                let digits = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == digits {
                    pos = save;
                }
            }
            let text = std::str::from_utf8(&bytes[start..pos]).unwrap();
            out.push(Token {
                kind: TokenKind::Number(text.to_string()),
                start,
                end: pos,
            });
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'$')
            {
                pos += 1;
            }
            let text = std::str::from_utf8(&bytes[start..pos]).unwrap();
            out.push(Token {
                kind: TokenKind::Word(text.to_string()),
                start,
                end: pos,
            });
            continue;
        }
        if c == b'?' {
            pos += 1;
            out.push(Token {
                kind: TokenKind::Param,
                start,
                end: pos,
            });
            continue;
        }
        let (sym, len) = match c {
            b'(' => (Symbol::LParen, 1),
            b')' => (Symbol::RParen, 1),
            b',' => (Symbol::Comma, 1),
            b';' => (Symbol::Semicolon, 1),
            b'.' => (Symbol::Dot, 1),
            b'*' => (Symbol::Star, 1),
            b'+' => (Symbol::Plus, 1),
            b'-' => (Symbol::Minus, 1),
            b'/' => (Symbol::Slash, 1),
            b'%' => (Symbol::Percent, 1),
            b'=' => (Symbol::Eq, 1),
            b'<' => match bytes.get(pos + 1) {
                Some(b'=') => (Symbol::Le, 2),
                Some(b'>') => (Symbol::Ne, 2),
                _ => (Symbol::Lt, 1),
            },
            b'>' => match bytes.get(pos + 1) {
                Some(b'=') => (Symbol::Ge, 2),
                _ => (Symbol::Gt, 1),
            },
            b'!' if bytes.get(pos + 1) == Some(&b'=') => (Symbol::Ne, 2),
            b'|' if bytes.get(pos + 1) == Some(&b'|') => (Symbol::Concat, 2),
            _ => return Err(err(&format!("unexpected character {:?}", c as char), pos)),
        };
        pos += len;
        out.push(Token {
            kind: TokenKind::Symbol(sym),
            start,
            end: pos,
        });
    }
    out.push(Token {
        kind: TokenKind::Eof,
        start: bytes.len(),
        end: bytes.len(),
    });
    Ok(out)
}

fn err(msg: &str, position: usize) -> DbError {
    DbError::ParseError {
        message: msg.to_string(),
        position,
    }
}
