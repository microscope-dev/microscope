//! Bounded lexer for Microscope SQL with exact line/column spans.

use crate::ast::Span;
use crate::error::SqlError;

/// Hard maximum query byte length (16 KiB).
pub const MAX_QUERY_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    Ident(String),
    QuotedIdent(String),
    String(String),
    Int(i64),
    Float(f64),
    // Punctuation & operators
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semicolon,
    Star,
    Plus,
    Minus,
    Slash,
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    #[must_use]
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case(kw))
    }
}

pub fn tokenize(input: &str) -> Result<Vec<Token>, SqlError> {
    if input.len() > MAX_QUERY_BYTES {
        return Err(SqlError::new(
            Some(Span::new(0, 0, 1, 1)),
            format!(
                "query exceeds maximum length of {} bytes (got {} bytes)",
                MAX_QUERY_BYTES,
                input.len()
            ),
        ));
    }

    let bytes = input.as_bytes();
    let mut pos = 0_usize;
    let mut line = 1_u32;
    let mut col = 1_u32;
    let mut tokens = Vec::new();

    while pos < bytes.len() {
        let b = bytes[pos];

        // Whitespace
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
            pos += 1;
            continue;
        }

        // Line comment: -- ...
        if b == b'-' && bytes.get(pos + 1) == Some(&b'-') {
            pos += 2;
            col += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
                col += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if b == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            let start = pos;
            let start_line = line;
            let start_col = col;
            pos += 2;
            col += 2;
            let mut closed = false;
            while pos + 1 < bytes.len() {
                if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    pos += 2;
                    col += 2;
                    closed = true;
                    break;
                }
                if bytes[pos] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                pos += 1;
            }
            if !closed {
                return Err(SqlError::new(
                    Some(Span::new(start, pos - start, start_line, start_col)),
                    "unterminated block comment",
                ));
            }
            continue;
        }

        let start = pos;
        let start_line = line;
        let start_col = col;

        // Single-quoted string literal ('...' with '' escape)
        if b == b'\'' {
            pos += 1;
            col += 1;
            let mut value = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                let ch = input[pos..].chars().next().unwrap_or('\0');
                let ch_len = ch.len_utf8();
                if ch == '\'' {
                    if bytes.get(pos + 1) == Some(&b'\'') {
                        value.push('\'');
                        pos += 2;
                        col += 2;
                        continue;
                    }
                    pos += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if ch == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                value.push(ch);
                pos += ch_len;
            }
            if !closed {
                return Err(SqlError::new(
                    Some(Span::new(start, pos - start, start_line, start_col)),
                    "unterminated string literal",
                ));
            }
            tokens.push(Token {
                kind: TokenKind::String(value),
                span: Span::new(start, pos - start, start_line, start_col),
            });
            continue;
        }

        // Double-quoted identifier ("..." with "" escape)
        if b == b'"' {
            pos += 1;
            col += 1;
            let mut ident = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                let ch = input[pos..].chars().next().unwrap_or('\0');
                let ch_len = ch.len_utf8();
                if ch == '"' {
                    if bytes.get(pos + 1) == Some(&b'"') {
                        ident.push('"');
                        pos += 2;
                        col += 2;
                        continue;
                    }
                    pos += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if ch == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                ident.push(ch);
                pos += ch_len;
            }
            if !closed {
                return Err(SqlError::new(
                    Some(Span::new(start, pos - start, start_line, start_col)),
                    "unterminated quoted identifier",
                ));
            }
            tokens.push(Token {
                kind: TokenKind::QuotedIdent(ident),
                span: Span::new(start, pos - start, start_line, start_col),
            });
            continue;
        }

        // Number (int or float)
        if b.is_ascii_digit() {
            let mut is_float = false;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
                col += 1;
            }
            if pos < bytes.len()
                && bytes[pos] == b'.'
                && bytes.get(pos + 1).is_some_and(u8::is_ascii_digit)
            {
                is_float = true;
                pos += 1;
                col += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                    col += 1;
                }
            }
            if pos < bytes.len() && (bytes[pos] == b'e' || bytes[pos] == b'E') {
                is_float = true;
                pos += 1;
                col += 1;
                if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
                    pos += 1;
                    col += 1;
                }
                let exp_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                    col += 1;
                }
                if pos == exp_start {
                    return Err(SqlError::new(
                        Some(Span::new(start, pos - start, start_line, start_col)),
                        "malformed floating-point exponent",
                    ));
                }
            }
            let slice = &input[start..pos];
            let span = Span::new(start, pos - start, start_line, start_col);
            let kind = if is_float {
                let f: f64 = slice
                    .parse()
                    .map_err(|_| SqlError::new(Some(span), format!("invalid float '{slice}'")))?;
                if !f.is_finite() {
                    return Err(SqlError::new(
                        Some(span),
                        format!("float literal '{slice}' is out of range"),
                    ));
                }
                TokenKind::Float(f)
            } else {
                let i: i64 = slice.parse().map_err(|_| {
                    SqlError::new(
                        Some(span),
                        format!("integer literal '{slice}' out of range"),
                    )
                })?;
                TokenKind::Int(i)
            };
            tokens.push(Token { kind, span });
            continue;
        }

        // Unquoted identifier or keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
                pos += 1;
                col += 1;
            }
            let slice = &input[start..pos];
            tokens.push(Token {
                kind: TokenKind::Ident(slice.to_owned()),
                span: Span::new(start, pos - start, start_line, start_col),
            });
            continue;
        }

        // Two-character operators
        if let Some(&next) = bytes.get(pos + 1) {
            let two = match (b, next) {
                (b'!', b'=') | (b'<', b'>') => Some(TokenKind::Neq),
                (b'<', b'=') => Some(TokenKind::Lte),
                (b'>', b'=') => Some(TokenKind::Gte),
                _ => None,
            };
            if let Some(kind) = two {
                pos += 2;
                col += 2;
                tokens.push(Token {
                    kind,
                    span: Span::new(start, 2, start_line, start_col),
                });
                continue;
            }
        }

        // Single-character punctuation & operators
        let single = match b {
            b'(' => Some(TokenKind::LParen),
            b')' => Some(TokenKind::RParen),
            b'[' => Some(TokenKind::LBracket),
            b']' => Some(TokenKind::RBracket),
            b',' => Some(TokenKind::Comma),
            b'.' => Some(TokenKind::Dot),
            b';' => Some(TokenKind::Semicolon),
            b'*' => Some(TokenKind::Star),
            b'+' => Some(TokenKind::Plus),
            b'-' => Some(TokenKind::Minus),
            b'/' => Some(TokenKind::Slash),
            b'=' => Some(TokenKind::Eq),
            b'<' => Some(TokenKind::Lt),
            b'>' => Some(TokenKind::Gt),
            _ => None,
        };
        if let Some(kind) = single {
            pos += 1;
            col += 1;
            tokens.push(Token {
                kind,
                span: Span::new(start, 1, start_line, start_col),
            });
            continue;
        }

        let ch = input[pos..].chars().next().unwrap_or('?');
        return Err(SqlError::new(
            Some(Span::new(start, ch.len_utf8(), start_line, start_col)),
            format!("unexpected character '{ch}'"),
        ));
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(pos, 0, line, col),
    });
    Ok(tokens)
}
