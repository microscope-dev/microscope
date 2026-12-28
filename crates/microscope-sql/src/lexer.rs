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

struct Lexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> Lexer<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn skip_trivia(&mut self) -> Result<(), SqlError> {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                if b == b'\n' {
                    self.line += 1;
                    self.col = 1;
                } else {
                    self.col += 1;
                }
                self.pos += 1;
                continue;
            }
            if b == b'-' && self.bytes.get(self.pos + 1) == Some(&b'-') {
                self.pos += 2;
                self.col += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                    self.col += 1;
                }
                continue;
            }
            if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'*') {
                let start = self.pos;
                let start_line = self.line;
                let start_col = self.col;
                self.pos += 2;
                self.col += 2;
                let mut closed = false;
                while self.pos + 1 < self.bytes.len() {
                    if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                        self.pos += 2;
                        self.col += 2;
                        closed = true;
                        break;
                    }
                    if self.bytes[self.pos] == b'\n' {
                        self.line += 1;
                        self.col = 1;
                    } else {
                        self.col += 1;
                    }
                    self.pos += 1;
                }
                if !closed {
                    return Err(SqlError::new(
                        Some(Span::new(start, self.pos - start, start_line, start_col)),
                        "unterminated block comment",
                    ));
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn lex_quoted(&mut self, quote: u8, err_msg: &str) -> Result<(String, Span), SqlError> {
        let start = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        let quote_ch = char::from(quote);
        self.pos += 1;
        self.col += 1;
        let mut out = String::new();
        let mut closed = false;
        while self.pos < self.bytes.len() {
            let ch = self.input[self.pos..].chars().next().unwrap_or('\0');
            let ch_len = ch.len_utf8();
            if ch == quote_ch {
                if self.bytes.get(self.pos + 1) == Some(&quote) {
                    out.push(quote_ch);
                    self.pos += 2;
                    self.col += 2;
                    continue;
                }
                self.pos += 1;
                self.col += 1;
                closed = true;
                break;
            }
            if ch == '\n' {
                self.line += 1;
                self.col = 1;
            } else {
                self.col += 1;
            }
            out.push(ch);
            self.pos += ch_len;
        }
        let span = Span::new(start, self.pos - start, start_line, start_col);
        if !closed {
            return Err(SqlError::new(Some(span), err_msg));
        }
        Ok((out, span))
    }

    fn lex_number(&mut self) -> Result<Token, SqlError> {
        let start = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        let mut is_float = false;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
            self.col += 1;
        }
        if self.pos < self.bytes.len()
            && self.bytes[self.pos] == b'.'
            && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
        {
            is_float = true;
            self.pos += 1;
            self.col += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
                self.col += 1;
            }
        }
        if self.pos < self.bytes.len()
            && (self.bytes[self.pos] == b'e' || self.bytes[self.pos] == b'E')
        {
            is_float = true;
            self.pos += 1;
            self.col += 1;
            if self.pos < self.bytes.len()
                && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
            {
                self.pos += 1;
                self.col += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
                self.col += 1;
            }
            if self.pos == exp_start {
                return Err(SqlError::new(
                    Some(Span::new(start, self.pos - start, start_line, start_col)),
                    "malformed floating-point exponent",
                ));
            }
        }
        let slice = &self.input[start..self.pos];
        let span = Span::new(start, self.pos - start, start_line, start_col);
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
        Ok(Token { kind, span })
    }

    fn lex_ident(&mut self) -> Token {
        let start = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
        {
            self.pos += 1;
            self.col += 1;
        }
        let slice = &self.input[start..self.pos];
        Token {
            kind: TokenKind::Ident(slice.to_owned()),
            span: Span::new(start, self.pos - start, start_line, start_col),
        }
    }

    fn lex_operator(&mut self) -> Result<Token, SqlError> {
        let start = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        let b = self.bytes[self.pos];

        if let Some(&next) = self.bytes.get(self.pos + 1) {
            let two = match (b, next) {
                (b'!', b'=') | (b'<', b'>') => Some(TokenKind::Neq),
                (b'<', b'=') => Some(TokenKind::Lte),
                (b'>', b'=') => Some(TokenKind::Gte),
                _ => None,
            };
            if let Some(kind) = two {
                self.pos += 2;
                self.col += 2;
                return Ok(Token {
                    kind,
                    span: Span::new(start, 2, start_line, start_col),
                });
            }
        }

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
            self.pos += 1;
            self.col += 1;
            return Ok(Token {
                kind,
                span: Span::new(start, 1, start_line, start_col),
            });
        }

        let ch = self.input[self.pos..].chars().next().unwrap_or('?');
        Err(SqlError::new(
            Some(Span::new(start, ch.len_utf8(), start_line, start_col)),
            format!("unexpected character '{ch}'"),
        ))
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

    let mut lexer = Lexer::new(input);
    let mut tokens = Vec::new();
    loop {
        lexer.skip_trivia()?;
        if lexer.pos >= lexer.bytes.len() {
            break;
        }
        let b = lexer.bytes[lexer.pos];
        let tok = match b {
            b'\'' => {
                let (value, span) = lexer.lex_quoted(b'\'', "unterminated string literal")?;
                Token {
                    kind: TokenKind::String(value),
                    span,
                }
            }
            b'"' => {
                let (ident, span) = lexer.lex_quoted(b'"', "unterminated quoted identifier")?;
                Token {
                    kind: TokenKind::QuotedIdent(ident),
                    span,
                }
            }
            b if b.is_ascii_digit() => lexer.lex_number()?,
            b if b.is_ascii_alphabetic() || b == b'_' => lexer.lex_ident(),
            _ => lexer.lex_operator()?,
        };
        tokens.push(tok);
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(lexer.pos, 0, lexer.line, lexer.col),
    });
    Ok(tokens)
}
