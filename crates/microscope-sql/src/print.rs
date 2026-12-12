//! Canonical AST printer for Microscope SQL (round-trip safe).

use std::fmt::Write as _;

use crate::ast::{
    BinaryOp, Expr, ExprKind, GroupItem, Literal, OrderDir, OrderExpr, Query, UnaryOp,
};

/// Prints a `Query` AST back into canonical Microscope SQL.
#[must_use]
pub fn format_query(q: &Query) -> String {
    let mut out = String::new();
    out.push_str("SELECT ");
    if q.distinct {
        out.push_str("DISTINCT ");
    }
    for (i, item) in q.select.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_expr(&mut out, &item.expr);
        if let Some(ref alias) = item.alias {
            out.push_str(" AS ");
            write_ident(&mut out, alias);
        }
    }
    out.push_str(" FROM ");
    out.push_str(q.from.as_str());

    if let Some(ref pred) = q.where_clause {
        out.push_str(" WHERE ");
        write_expr(&mut out, pred);
    }

    if !q.group_by.is_empty() {
        out.push_str(" GROUP BY ");
        for (i, item) in q.group_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            match item {
                GroupItem::Expr(e) => write_nonordinal(&mut out, e),
                GroupItem::Ordinal(ord, _) => {
                    let _ = write!(out, "{ord}");
                }
            }
        }
    }

    if let Some(ref having) = q.having {
        out.push_str(" HAVING ");
        write_expr(&mut out, having);
    }

    if !q.order_by.is_empty() {
        out.push_str(" ORDER BY ");
        for (i, item) in q.order_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            match &item.expr {
                OrderExpr::Expr(e) => write_nonordinal(&mut out, e),
                OrderExpr::Ordinal(ord) => {
                    let _ = write!(out, "{ord}");
                }
            }
            if item.dir == OrderDir::Desc {
                out.push_str(" DESC");
            }
        }
    }

    if let Some(limit) = q.limit {
        let _ = write!(out, " LIMIT {limit}");
    }
    if let Some(offset) = q.offset {
        let _ = write!(out, " OFFSET {offset}");
    }
    out
}

#[must_use]
pub fn format_expr(e: &Expr) -> String {
    let mut out = String::new();
    write_expr(&mut out, e);
    out
}

fn write_ident(out: &mut String, name: &str) {
    let simple = !name.is_empty()
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let reserved = [
        "NOT", "SELECT", "DISTINCT", "CASE", "WHEN", "CAST", "INTERVAL", "TRUE", "FALSE", "NULL",
    ]
    .iter()
    .any(|word| name.eq_ignore_ascii_case(word));
    if simple && !reserved {
        out.push_str(name);
    } else {
        out.push('"');
        for ch in name.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

fn write_nonordinal(out: &mut String, expr: &Expr) {
    if let ExprKind::Literal(Literal::Int(n)) = expr.kind {
        let _ = write!(out, "({n})");
    } else {
        write_expr(out, expr);
    }
}

fn write_expr(out: &mut String, expr: &Expr) {
    write_operand(out, expr, None);
}

// NOT binds below comparisons, arithmetic and unary minus.
fn write_tight(out: &mut String, expr: &Expr, left_of: Option<BinaryOp>) {
    let wrap = matches!(
        expr.kind,
        ExprKind::Unary {
            op: UnaryOp::Not,
            ..
        }
    );
    if wrap {
        out.push('(');
    }
    write_operand(out, expr, left_of);
    if wrap {
        out.push(')');
    }
}

fn write_operand(out: &mut String, expr: &Expr, left_of: Option<BinaryOp>) {
    match &expr.kind {
        ExprKind::Literal(lit) => match lit {
            Literal::Null => out.push_str("NULL"),
            Literal::Bool(true) => out.push_str("TRUE"),
            Literal::Bool(false) => out.push_str("FALSE"),
            Literal::Int(v) => {
                let _ = write!(out, "{v}");
            }
            Literal::Float(f) => {
                let s = f.to_string();
                out.push_str(&s);
                if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                    out.push_str(".0");
                }
            }
            Literal::String(s) => write_string(out, s),
            Literal::Interval(iv) => {
                out.push_str("INTERVAL ");
                write_string(out, &iv.format_sql());
            }
        },
        ExprKind::Column(c) => write_ident(out, c),
        ExprKind::MapIndex { map, key } => {
            write_ident(out, map);
            out.push('[');
            write_string(out, key);
            out.push(']');
        }
        ExprKind::Unary { op, expr } => {
            out.push_str(match op {
                UnaryOp::Not => "NOT ",
                UnaryOp::Neg => "- ",
            });
            if *op == UnaryOp::Neg {
                write_tight(out, expr, None);
            } else {
                write_expr(out, expr);
            }
        }
        ExprKind::Binary { left, op, right } => {
            // A flat left-associative chain must not turn into one nesting level per term.
            use BinaryOp::{Add, And, Div, Mul, Or, Sub};
            let flat = matches!(
                (left_of, op),
                (Some(And), And)
                    | (Some(Or), Or)
                    | (Some(Add | Sub), Add | Sub)
                    | (Some(Mul | Div), Mul | Div)
            );
            if !flat {
                out.push('(');
            }
            let write_child = if matches!(op, And | Or) {
                write_operand
            } else {
                write_tight
            };
            write_child(out, left, Some(*op));
            out.push(' ');
            out.push_str(match op {
                BinaryOp::Or => "OR",
                BinaryOp::And => "AND",
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "!=",
                BinaryOp::Lt => "<",
                BinaryOp::Lte => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Gte => ">=",
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Like => "LIKE",
                BinaryOp::ILike => "ILIKE",
            });
            out.push(' ');
            write_child(out, right, None);
            if !flat {
                out.push(')');
            }
        }
        ExprKind::IsNull { expr, negated } => {
            out.push('(');
            write_tight(out, expr, None);
            out.push_str(if *negated {
                " IS NOT NULL)"
            } else {
                " IS NULL)"
            });
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
        } => {
            out.push('(');
            write_tight(out, expr, None);
            out.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            write_tight(out, low, None);
            out.push_str(" AND ");
            write_tight(out, high, None);
            out.push(')');
        }
        ExprKind::InList {
            expr,
            list,
            negated,
        } => {
            out.push('(');
            write_tight(out, expr, None);
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            for (i, item) in list.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_expr(out, item);
            }
            out.push_str("))");
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            out.push_str("CASE");
            if let Some(op) = operand {
                out.push(' ');
                write_expr(out, op);
            }
            for b in branches {
                out.push_str(" WHEN ");
                write_expr(out, &b.when);
                out.push_str(" THEN ");
                write_expr(out, &b.then);
            }
            if let Some(e) = else_expr {
                out.push_str(" ELSE ");
                write_expr(out, e);
            }
            out.push_str(" END");
        }
        ExprKind::Cast { expr, target } => {
            out.push_str("CAST(");
            write_expr(out, expr);
            out.push_str(" AS ");
            out.push_str(target.as_str());
            out.push(')');
        }
        ExprKind::Function {
            name,
            distinct,
            star,
            args,
            filter,
        } => {
            write_ident(out, name);
            out.push('(');
            if *star {
                out.push('*');
            } else {
                if *distinct {
                    out.push_str("DISTINCT ");
                }
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_expr(out, arg);
                }
            }
            out.push(')');
            if let Some(pred) = filter {
                out.push_str(" FILTER (WHERE ");
                write_expr(out, pred);
                out.push(')');
            }
        }
    }
}
