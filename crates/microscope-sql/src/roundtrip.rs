use crate::ast::{Expr, ExprKind, GroupItem, Query, Span};
use crate::{format_query, parse};

pub fn assert_roundtrip(query: &Query) {
    let printed = format_query(query);
    assert_eq!(
        parse(&printed).map(strip_spans_query),
        Ok(strip_spans_query(query.clone())),
        "round-trip failed for printed SQL: {printed}"
    );
}

fn strip_spans_query(mut q: Query) -> Query {
    q.from_span = Span::default();
    for s in &mut q.select {
        s.span = Span::default();
        strip_spans_expr(&mut s.expr);
    }
    if let Some(ref mut w) = q.where_clause {
        strip_spans_expr(w);
    }
    for g in &mut q.group_by {
        match g {
            GroupItem::Expr(e) => strip_spans_expr(e),
            GroupItem::Ordinal(_, sp) => *sp = Span::default(),
        }
    }
    if let Some(ref mut h) = q.having {
        strip_spans_expr(h);
    }
    for o in &mut q.order_by {
        o.span = Span::default();
        if let crate::ast::OrderExpr::Expr(ref mut e) = o.expr {
            strip_spans_expr(e);
        }
    }
    q
}

fn strip_spans_expr(e: &mut Expr) {
    e.span = Span::default();
    match &mut e.kind {
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => strip_spans_expr(expr),
        ExprKind::Binary { left, right, .. } => {
            strip_spans_expr(left);
            strip_spans_expr(right);
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            strip_spans_expr(expr);
            strip_spans_expr(low);
            strip_spans_expr(high);
        }
        ExprKind::InList { expr, list, .. } => {
            strip_spans_expr(expr);
            for item in list {
                strip_spans_expr(item);
            }
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                strip_spans_expr(op);
            }
            for b in branches {
                strip_spans_expr(&mut b.when);
                strip_spans_expr(&mut b.then);
            }
            if let Some(el) = else_expr {
                strip_spans_expr(el);
            }
        }
        ExprKind::Function { args, filter, .. } => {
            for a in args {
                strip_spans_expr(a);
            }
            if let Some(f) = filter {
                strip_spans_expr(f);
            }
        }
        ExprKind::Literal(_) | ExprKind::Column(_) | ExprKind::MapIndex { .. } => {}
    }
}
