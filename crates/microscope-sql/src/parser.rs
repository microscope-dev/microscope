//! Bounded recursive-descent parser for Microscope SQL.

use crate::ast::{
    BinaryOp, CaseBranch, Expr, ExprKind, GroupItem, Interval, Literal, OrderDir, OrderExpr,
    OrderItem, Query, SelectItem, Span, TableName, TypeName, UnaryOp,
};
use crate::error::{SqlError, did_you_mean};
use crate::lexer::{Token, TokenKind, tokenize};

/// Maximum AST nesting depth.
pub const MAX_AST_DEPTH: usize = 64;
/// Maximum total AST expression nodes.
pub const MAX_AST_NODES: usize = 1024;

/// Parses a Microscope SQL query string into an AST.
pub fn parse(input: &str) -> Result<Query, SqlError> {
    let tokens = tokenize(input)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
        nodes: 0,
    };
    p.parse_query()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    nodes: usize,
}

const FORBIDDEN_TOP_KEYWORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "DROP", "CREATE", "ALTER", "TRUNCATE", "GRANT", "REVOKE", "SET",
    "EXPLAIN", "SHOW", "PRAGMA", "ATTACH", "DETACH", "COPY", "MERGE", "REPLACE", "CALL",
];

const RESERVED_ALIAS_STOPWORDS: &[&str] = &[
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "CROSS",
    "FULL",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "ASC",
    "DESC",
    "AND",
    "OR",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "SETTINGS",
    "FORMAT",
];

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| &self.tokens[self.tokens.len() - 1])
    }

    fn peek_n(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .unwrap_or_else(|| &self.tokens[self.tokens.len() - 1])
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if self.peek().is_keyword(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<Span, SqlError> {
        if self.peek().is_keyword(kw) {
            Ok(self.advance().span)
        } else {
            Err(SqlError::new(
                Some(self.peek().span),
                format!("expected keyword {kw}"),
            ))
        }
    }

    fn bump_node(&mut self, span: Span) -> Result<(), SqlError> {
        self.nodes += 1;
        if self.nodes > MAX_AST_NODES {
            return Err(SqlError::new(
                Some(span),
                format!("query exceeds maximum AST size of {MAX_AST_NODES} nodes"),
            ));
        }
        Ok(())
    }

    fn enter_depth(&mut self, span: Span) -> Result<(), SqlError> {
        self.depth += 1;
        if self.depth > MAX_AST_DEPTH {
            return Err(SqlError::new(
                Some(span),
                format!("query exceeds maximum nesting depth of {MAX_AST_DEPTH}"),
            ));
        }
        Ok(())
    }

    const fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_query(&mut self) -> Result<Query, SqlError> {
        let first = self.peek().clone();
        if first.is_keyword("WITH") {
            return Err(SqlError::new(
                Some(first.span),
                "WITH (CTEs) is not supported yet",
            )
            .with_hint(
                "rewrite as a single SELECT over logs, spans, metrics, histograms, series, or attributes",
            ));
        }
        if let TokenKind::Ident(ref kw) = first.kind
            && FORBIDDEN_TOP_KEYWORDS
                .iter()
                .any(|f| kw.eq_ignore_ascii_case(f))
        {
            return Err(SqlError::new(
                Some(first.span),
                format!(
                    "{} is not allowed; only read-only SELECT queries are supported",
                    kw.to_ascii_uppercase()
                ),
            ));
        }

        if !self.eat_keyword("SELECT") {
            return Err(
                SqlError::new(Some(first.span), "expected SELECT at start of query")
                    .with_hint("run `microscope schema` to see tables and example queries"),
            );
        }

        let distinct = self.eat_keyword("DISTINCT");
        let select = self.parse_select_list()?;

        self.expect_keyword("FROM")?;
        let (from, from_span) = self.parse_table_name()?;

        // Check unsupported clauses right after FROM.
        self.reject_unsupported_clause()?;

        let where_clause = if self.eat_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        self.reject_unsupported_clause()?;

        let group_by = if self.eat_keyword("GROUP") {
            self.expect_keyword("BY")?;
            self.parse_group_by()?
        } else {
            Vec::new()
        };

        let having = if self.eat_keyword("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        self.reject_unsupported_clause()?;

        let order_by = if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            self.parse_order_by()?
        } else {
            Vec::new()
        };

        let limit = if self.eat_keyword("LIMIT") {
            Some(self.parse_non_negative_u64("LIMIT")?)
        } else {
            None
        };

        let offset = if self.eat_keyword("OFFSET") {
            Some(self.parse_non_negative_u64("OFFSET")?)
        } else {
            None
        };

        // Reject trailing unsupported clauses or multiple statements.
        self.reject_unsupported_clause()?;

        if matches!(self.peek().kind, TokenKind::Semicolon) {
            self.advance();
            if !matches!(self.peek().kind, TokenKind::Eof) {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "multiple SQL statements are not allowed",
                ));
            }
        }

        if !matches!(self.peek().kind, TokenKind::Eof) {
            return Err(SqlError::new(
                Some(self.peek().span),
                format!("unexpected token {:?}", self.peek().kind),
            ));
        }

        Ok(Query {
            distinct,
            select,
            from,
            from_span,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn reject_unsupported_clause(&self) -> Result<(), SqlError> {
        let tok = self.peek();
        if tok.is_keyword("JOIN")
            || tok.is_keyword("INNER")
            || tok.is_keyword("LEFT")
            || tok.is_keyword("RIGHT")
            || tok.is_keyword("FULL")
            || tok.is_keyword("CROSS")
            || tok.is_keyword("NATURAL")
            || matches!(tok.kind, TokenKind::Comma)
        {
            return Err(SqlError::new(Some(tok.span), "JOIN is not supported yet").with_hint(
                "to see the logs of one trace, filter logs by trace_id (see `microscope schema logs`), or run `microscope trace <id>`",
            ));
        }
        if tok.is_keyword("UNION") || tok.is_keyword("INTERSECT") || tok.is_keyword("EXCEPT") {
            return Err(SqlError::new(
                Some(tok.span),
                "UNION / INTERSECT / EXCEPT is not supported yet",
            )
            .with_hint(
                "combine filters with OR or use aggregate FILTER (WHERE ...) in a single SELECT",
            ));
        }
        if tok.is_keyword("SETTINGS") || tok.is_keyword("FORMAT") {
            return Err(SqlError::new(
                Some(tok.span),
                "engine-specific SETTINGS and FORMAT clauses are not allowed",
            )
            .with_hint("use the CLI --format flag instead"));
        }
        Ok(())
    }

    fn parse_table_name(&mut self) -> Result<(TableName, Span), SqlError> {
        let tok = self.advance();
        let name = match tok.kind {
            TokenKind::Ident(ref s) | TokenKind::QuotedIdent(ref s) => s.clone(),
            TokenKind::LParen => {
                return Err(
                    SqlError::new(Some(tok.span), "subqueries in FROM are not supported")
                        .with_hint("query logs, spans, metrics, histograms, series, or attributes directly"),
                );
            }
            _ => {
                return Err(
                    SqlError::new(Some(tok.span), "expected table name after FROM").with_hint(
                        "valid tables: logs, spans, metrics, histograms, series, attributes",
                    ),
                );
            }
        };

        // Reject table functions like `file(...)` or qualified `system.tables`.
        if matches!(self.peek().kind, TokenKind::LParen) {
            return Err(SqlError::new(
                Some(tok.span),
                "table functions are not allowed",
            ));
        }
        if matches!(self.peek().kind, TokenKind::Dot) {
            return Err(SqlError::new(
                Some(tok.span),
                "qualified table names (database.table) are not allowed",
            )
            .with_hint("valid tables: logs, spans, metrics, histograms, series, attributes"));
        }

        if let Some(table) = TableName::parse(&name) {
            Ok((table, tok.span))
        } else {
            let names: Vec<&str> = TableName::ALL.iter().map(|t| t.as_str()).collect();
            let mut err = SqlError::new(Some(tok.span), format!("unknown table '{name}'"));
            if let Some(suggestion) = did_you_mean(&name, &names) {
                err = err.with_hint(format!(
                    "did you mean '{suggestion}'? (tables: {})",
                    names.join(", ")
                ));
            } else {
                err = err.with_hint(format!("valid tables: {}", names.join(", ")));
            }
            Err(err)
        }
    }

    fn parse_select_list(&mut self) -> Result<Vec<SelectItem>, SqlError> {
        let mut items = Vec::new();
        loop {
            let start = self.peek().span;
            if matches!(self.peek().kind, TokenKind::Star) {
                return Err(SqlError::new(
                    Some(start),
                    "SELECT * is not supported; list the columns you need",
                )
                .with_hint("run `microscope schema <table>` to see available columns"));
            }
            let expr = self.parse_expr()?;
            let alias = if self.eat_keyword("AS") {
                Some(self.parse_ident("column alias")?)
            } else if let TokenKind::Ident(ref s) = self.peek().kind
                && !RESERVED_ALIAS_STOPWORDS
                    .iter()
                    .any(|kw| s.eq_ignore_ascii_case(kw))
            {
                Some(self.parse_ident("column alias")?)
            } else {
                None
            };
            items.push(SelectItem {
                expr,
                alias,
                span: start,
            });
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        if items.is_empty() {
            return Err(SqlError::new(
                Some(self.peek().span),
                "SELECT list cannot be empty",
            ));
        }
        Ok(items)
    }

    fn parse_group_by(&mut self) -> Result<Vec<GroupItem>, SqlError> {
        let mut items = Vec::new();
        loop {
            let tok = self.peek().clone();
            if let TokenKind::Int(n) = tok.kind
                && !matches!(
                    self.peek_n(1).kind,
                    TokenKind::Plus | TokenKind::Minus | TokenKind::Star | TokenKind::Slash
                )
            {
                self.advance();
                let ord = u32::try_from(n).map_err(|_| {
                    SqlError::new(
                        Some(tok.span),
                        "GROUP BY ordinal must be a positive integer",
                    )
                })?;
                if ord == 0 {
                    return Err(SqlError::new(
                        Some(tok.span),
                        "GROUP BY ordinal is 1-based and must be >= 1",
                    ));
                }
                items.push(GroupItem::Ordinal(ord, tok.span));
            } else {
                items.push(GroupItem::Expr(self.parse_expr()?));
            }
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(items)
    }

    fn parse_order_by(&mut self) -> Result<Vec<OrderItem>, SqlError> {
        let mut items = Vec::new();
        loop {
            let tok = self.peek().clone();
            let expr = if let TokenKind::Int(n) = tok.kind
                && !matches!(
                    self.peek_n(1).kind,
                    TokenKind::Plus | TokenKind::Minus | TokenKind::Star | TokenKind::Slash
                ) {
                self.advance();
                let ord = u32::try_from(n).map_err(|_| {
                    SqlError::new(
                        Some(tok.span),
                        "ORDER BY ordinal must be a positive integer",
                    )
                })?;
                if ord == 0 {
                    return Err(SqlError::new(
                        Some(tok.span),
                        "ORDER BY ordinal is 1-based and must be >= 1",
                    ));
                }
                OrderExpr::Ordinal(ord)
            } else {
                OrderExpr::Expr(self.parse_expr()?)
            };
            let dir = if self.eat_keyword("DESC") {
                OrderDir::Desc
            } else {
                let _ = self.eat_keyword("ASC");
                OrderDir::Asc
            };
            items.push(OrderItem {
                expr,
                dir,
                span: tok.span,
            });
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(items)
    }

    fn parse_non_negative_u64(&mut self, clause: &str) -> Result<u64, SqlError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Int(n) if n >= 0 => Ok(n as u64),
            _ => Err(SqlError::new(
                Some(tok.span),
                format!("{clause} expects a non-negative integer"),
            )),
        }
    }

    fn parse_ident(&mut self, context: &str) -> Result<String, SqlError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) | TokenKind::QuotedIdent(s) => Ok(s),
            _ => Err(SqlError::new(
                Some(tok.span),
                format!("expected identifier for {context}"),
            )),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        let span = self.peek().span;
        self.enter_depth(span)?;
        let res = self.parse_or();
        self.leave_depth();
        res
    }

    fn parse_or(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_and()?;
        while self.eat_keyword("OR") {
            let span = left.span;
            let right = self.parse_and()?;
            self.bump_node(span)?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op: BinaryOp::Or,
                    right: Box::new(right),
                },
                span,
            );
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_not()?;
        while self.eat_keyword("AND") {
            let span = left.span;
            let right = self.parse_not()?;
            self.bump_node(span)?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op: BinaryOp::And,
                    right: Box::new(right),
                },
                span,
            );
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, SqlError> {
        let tok = self.peek().clone();
        if self.eat_keyword("NOT") {
            self.enter_depth(tok.span)?;
            let inner = self.parse_not()?;
            self.leave_depth();
            self.bump_node(tok.span)?;
            return Ok(Expr::new(
                ExprKind::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                },
                tok.span,
            ));
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_additive()?;
        let span = left.span;

        // IS [NOT] NULL
        if self.eat_keyword("IS") {
            let negated = self.eat_keyword("NOT");
            self.expect_keyword("NULL")?;
            self.bump_node(span)?;
            return Ok(Expr::new(
                ExprKind::IsNull {
                    expr: Box::new(left),
                    negated,
                },
                span,
            ));
        }

        // [NOT] IN / BETWEEN / LIKE / ILIKE
        let negated = if self.peek().is_keyword("NOT")
            && (self.peek_n(1).is_keyword("IN")
                || self.peek_n(1).is_keyword("BETWEEN")
                || self.peek_n(1).is_keyword("LIKE")
                || self.peek_n(1).is_keyword("ILIKE"))
        {
            self.advance();
            true
        } else {
            false
        };

        if self.eat_keyword("IN") {
            if !matches!(self.peek().kind, TokenKind::LParen) {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "expected '(' after IN",
                ));
            }
            self.advance();
            if self.peek().is_keyword("SELECT") {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "subqueries inside IN (...) are not supported",
                ));
            }
            let mut list = Vec::new();
            if !matches!(self.peek().kind, TokenKind::RParen) {
                loop {
                    list.push(self.parse_expr()?);
                    if matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            if !matches!(self.peek().kind, TokenKind::RParen) {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "expected ')' closing IN list",
                ));
            }
            self.advance();
            if list.is_empty() {
                return Err(SqlError::new(Some(span), "IN list cannot be empty"));
            }
            self.bump_node(span)?;
            return Ok(Expr::new(
                ExprKind::InList {
                    expr: Box::new(left),
                    list,
                    negated,
                },
                span,
            ));
        }

        if self.eat_keyword("BETWEEN") {
            let low = self.parse_additive()?;
            self.expect_keyword("AND")?;
            let high = self.parse_additive()?;
            self.bump_node(span)?;
            return Ok(Expr::new(
                ExprKind::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                },
                span,
            ));
        }

        if self.eat_keyword("LIKE") || self.eat_keyword("ILIKE") {
            let op = if self.tokens[self.pos - 1].is_keyword("ILIKE") {
                BinaryOp::ILike
            } else {
                BinaryOp::Like
            };
            let right = self.parse_additive()?;
            self.bump_node(span)?;
            let mut expr = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                span,
            );
            if negated {
                self.bump_node(span)?;
                expr = Expr::new(
                    ExprKind::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(expr),
                    },
                    span,
                );
            }
            return Ok(expr);
        }

        let op = match self.peek().kind {
            TokenKind::Eq => Some(BinaryOp::Eq),
            TokenKind::Neq => Some(BinaryOp::Neq),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Lte => Some(BinaryOp::Lte),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::Gte => Some(BinaryOp::Gte),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            let right = self.parse_additive()?;
            self.bump_node(span)?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                span,
            );
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            let span = left.span;
            self.bump_node(span)?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                span,
            );
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            let span = left.span;
            self.bump_node(span)?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                span,
            );
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, SqlError> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Minus => {
                self.advance();
                self.enter_depth(tok.span)?;
                let inner = self.parse_unary()?;
                self.leave_depth();
                self.bump_node(tok.span)?;
                Ok(Expr::new(
                    ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(inner),
                    },
                    tok.span,
                ))
            }
            TokenKind::Plus => {
                self.advance();
                self.enter_depth(tok.span)?;
                let inner = self.parse_unary()?;
                self.leave_depth();
                Ok(inner)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Int(v) => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::Int(v)), tok.span))
            }
            TokenKind::Float(v) => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::Float(v)), tok.span))
            }
            TokenKind::String(s) => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::String(s)), tok.span))
            }
            TokenKind::LParen => {
                self.advance();
                if self.peek().is_keyword("SELECT") {
                    return Err(SqlError::new(
                        Some(self.peek().span),
                        "subqueries are not supported yet",
                    ));
                }
                let inner = self.parse_expr()?;
                if !matches!(self.peek().kind, TokenKind::RParen) {
                    return Err(SqlError::new(
                        Some(self.peek().span),
                        "expected ')' closing parenthesized expression",
                    ));
                }
                self.advance();
                Ok(inner)
            }
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("NULL") => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::Null), tok.span))
            }
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("TRUE") => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::Bool(true)), tok.span))
            }
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("FALSE") => {
                self.advance();
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Literal(Literal::Bool(false)), tok.span))
            }
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("INTERVAL") => {
                self.advance();
                let lit = self.advance();
                let TokenKind::String(text) = lit.kind else {
                    return Err(SqlError::new(
                        Some(lit.span),
                        "INTERVAL expects a string literal, e.g. INTERVAL '15 minutes'",
                    ));
                };
                let iv =
                    Interval::parse(&text).map_err(|msg| SqlError::new(Some(lit.span), msg))?;
                self.bump_node(tok.span)?;
                Ok(Expr::new(
                    ExprKind::Literal(Literal::Interval(iv)),
                    tok.span,
                ))
            }
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("CASE") => self.parse_case(),
            TokenKind::Ident(ref kw) if kw.eq_ignore_ascii_case("CAST") => self.parse_cast(),
            TokenKind::Ident(name) | TokenKind::QuotedIdent(name) => {
                self.advance();
                if matches!(self.peek().kind, TokenKind::LParen) {
                    return self.parse_function(name, tok.span);
                }
                if matches!(self.peek().kind, TokenKind::LBracket) {
                    self.advance();
                    let key_tok = self.advance();
                    let TokenKind::String(key) = key_tok.kind else {
                        return Err(SqlError::new(
                            Some(key_tok.span),
                            "map index key must be a string literal, e.g. attrs['user.id']",
                        ));
                    };
                    if !matches!(self.peek().kind, TokenKind::RBracket) {
                        return Err(SqlError::new(
                            Some(self.peek().span),
                            "expected ']' closing map index",
                        ));
                    }
                    self.advance();
                    self.bump_node(tok.span)?;
                    return Ok(Expr::new(ExprKind::MapIndex { map: name, key }, tok.span));
                }
                self.bump_node(tok.span)?;
                Ok(Expr::new(ExprKind::Column(name), tok.span))
            }
            _ => Err(SqlError::new(
                Some(tok.span),
                format!("expected expression, found {:?}", tok.kind),
            )),
        }
    }

    fn parse_case(&mut self) -> Result<Expr, SqlError> {
        let start = self.advance().span;
        let operand = if self.peek().is_keyword("WHEN") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut branches = Vec::new();
        while self.eat_keyword("WHEN") {
            let when = self.parse_expr()?;
            self.expect_keyword("THEN")?;
            let then = self.parse_expr()?;
            branches.push(CaseBranch { when, then });
        }
        if branches.is_empty() {
            return Err(SqlError::new(
                Some(self.peek().span),
                "CASE requires at least one WHEN ... THEN branch",
            ));
        }
        let else_expr = if self.eat_keyword("ELSE") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_keyword("END")?;
        self.bump_node(start)?;
        Ok(Expr::new(
            ExprKind::Case {
                operand,
                branches,
                else_expr,
            },
            start,
        ))
    }

    fn parse_cast(&mut self) -> Result<Expr, SqlError> {
        let start = self.advance().span;
        if !matches!(self.peek().kind, TokenKind::LParen) {
            return Err(SqlError::new(
                Some(self.peek().span),
                "expected '(' after CAST",
            ));
        }
        self.advance();
        let expr = self.parse_expr()?;
        self.expect_keyword("AS")?;
        let type_tok = self.advance();
        let type_name = match type_tok.kind {
            TokenKind::Ident(ref s) => s.as_str(),
            _ => {
                return Err(SqlError::new(
                    Some(type_tok.span),
                    "expected type name after AS in CAST",
                ));
            }
        };
        let target = TypeName::parse(type_name).ok_or_else(|| {
            SqlError::new(
                Some(type_tok.span),
                format!("unknown CAST target type '{type_name}'"),
            )
            .with_hint("valid types: INT, FLOAT, STRING, BOOL, TIMESTAMP, DURATION")
        })?;
        if !matches!(self.peek().kind, TokenKind::RParen) {
            return Err(SqlError::new(
                Some(self.peek().span),
                "expected ')' closing CAST",
            ));
        }
        self.advance();
        self.bump_node(start)?;
        Ok(Expr::new(
            ExprKind::Cast {
                expr: Box::new(expr),
                target,
            },
            start,
        ))
    }

    fn parse_function(&mut self, name: String, span: Span) -> Result<Expr, SqlError> {
        self.advance(); // consume '('
        let mut distinct = false;
        let mut star = false;
        let mut args = Vec::new();

        if !matches!(self.peek().kind, TokenKind::RParen) {
            if matches!(self.peek().kind, TokenKind::Star) {
                self.advance();
                star = true;
            } else {
                distinct = self.eat_keyword("DISTINCT");
                loop {
                    args.push(self.parse_expr()?);
                    if matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
        }
        if !matches!(self.peek().kind, TokenKind::RParen) {
            return Err(SqlError::new(
                Some(self.peek().span),
                format!("expected ')' closing call to {name}()"),
            ));
        }
        self.advance();

        // Reject window functions `OVER (...)`.
        if self.peek().is_keyword("OVER") {
            return Err(SqlError::new(
                Some(self.peek().span),
                "window functions (OVER) are not supported yet",
            )
            .with_hint("use rate(value) or increase(value) for counter rates, or GROUP BY time_bucket(...)"));
        }

        // Optional `FILTER (WHERE <expr>)`
        let filter = if self.eat_keyword("FILTER") {
            if !matches!(self.peek().kind, TokenKind::LParen) {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "expected '(' after FILTER",
                ));
            }
            self.advance();
            self.expect_keyword("WHERE")?;
            let pred = self.parse_expr()?;
            if !matches!(self.peek().kind, TokenKind::RParen) {
                return Err(SqlError::new(
                    Some(self.peek().span),
                    "expected ')' closing FILTER (WHERE ...)",
                ));
            }
            self.advance();
            Some(Box::new(pred))
        } else {
            None
        };

        self.bump_node(span)?;
        Ok(Expr::new(
            ExprKind::Function {
                name,
                distinct,
                star,
                args,
                filter,
            },
            span,
        ))
    }
}
