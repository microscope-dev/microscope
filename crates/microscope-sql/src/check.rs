//! Static type checker, enum validator, and function allowlist verifier for Microscope SQL.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{
    BinaryOp, Expr, ExprKind, GroupItem, Interval, Literal, OrderExpr, Query, Span, TableName,
    TypeName, UnaryOp,
};
use crate::catalog::{
    AttrScope, ColumnType, FUNCTIONS, MetricKind, Severity, SignalKind, SpanKind, SpanStatus,
    function_spec, table_spec,
};
use crate::error::{SqlError, did_you_mean};
use crate::interp::{ColumnMeta, expr_contains_aggregate};

/// Result of checking a parsed query against the Microscope SQL catalog.
#[expect(
    clippy::struct_excessive_bools,
    reason = "public CheckedQuery exposes independent query-capability flags for downstream planners"
)]
#[derive(Clone, Debug)]
pub struct CheckedQuery {
    pub query: Query,
    pub columns: Vec<ColumnMeta>,
    pub referenced_columns: BTreeSet<String>,
    pub uses_raw_only: bool,
    pub is_aggregate: bool,
    pub uses_rate_or_increase: bool,
    pub uses_quantile: bool,
    pub uses_histogram_value: bool,
    pub uses_search: bool,
    pub has_explicit_ts: bool,
    pub has_explicit_counter_filter: bool,
    pub time_bucket_ns: Option<i64>,
    pub aliases: BTreeMap<String, Expr>,
}

/// Validates `query` against the catalog and returns a `CheckedQuery`.
pub fn check(query: Query) -> Result<CheckedQuery, SqlError> {
    let mut checker = Checker::new(query.from);

    if let Some(ref pred) = query.where_clause {
        let ty = checker.check_expr(pred, ExprScope::NONE)?;
        if ty != ColumnType::Bool {
            return Err(SqlError::new(
                Some(pred.span),
                format!("WHERE clause must evaluate to bool, got {}", ty.as_str()),
            ));
        }
        if crate::interp::expr_mentions_ts(pred) {
            checker.flags |= Checker::HAS_EXPLICIT_TS;
        }
    }

    let CheckedSelect {
        columns: out_cols,
        mut has_agg,
        nested,
    } = checker.check_select(&query.select)?;
    let time_bucket_ns = checker.check_group_by(&query.group_by, &query.select)?;

    if let Some(ref having) = query.having {
        has_agg = true;
        let ty = checker.check_expr(having, ExprScope::AGG_AND_ALIAS)?;
        if ty != ColumnType::Bool {
            return Err(SqlError::new(
                Some(having.span),
                format!("HAVING clause must evaluate to bool, got {}", ty.as_str()),
            ));
        }
    }

    let is_aggregate = has_agg || !query.group_by.is_empty();
    if let Some((span, ty)) = nested
        && (is_aggregate || query.distinct)
    {
        return Err(nested_misuse(span, ty));
    }

    checker.check_order_by(&query.order_by, &out_cols, is_aggregate)?;

    let has_explicit_counter_filter = query
        .where_clause
        .as_ref()
        .is_some_and(expr_filters_kind_counter);

    let uses_raw_only = checker.has_flag(Checker::USES_RAW_ONLY);
    let uses_rate_or_increase = checker.has_flag(Checker::USES_RATE_OR_INCREASE);
    let uses_quantile = checker.has_flag(Checker::USES_QUANTILE);
    let uses_histogram_value = checker.has_flag(Checker::USES_HISTOGRAM_VALUE);
    let uses_search = checker.has_flag(Checker::USES_SEARCH);
    let has_explicit_ts = checker.has_flag(Checker::HAS_EXPLICIT_TS);

    Ok(CheckedQuery {
        query,
        columns: out_cols,
        referenced_columns: checker.referenced_columns,
        uses_raw_only,
        is_aggregate,
        uses_rate_or_increase,
        uses_quantile,
        uses_histogram_value,
        uses_search,
        has_explicit_ts,
        has_explicit_counter_filter,
        time_bucket_ns,
        aliases: checker.aliases,
    })
}

fn nested_misuse(span: Span, ty: ColumnType) -> SqlError {
    let hint = if ty == ColumnType::Map {
        "; index a key like attrs['user.id']"
    } else {
        ""
    };
    SqlError::new(
        Some(span),
        format!(
            "{} columns can only be selected as they are, without grouping{hint}",
            ty.as_str()
        ),
    )
}

#[derive(Clone, Copy)]
struct ExprScope {
    allow_agg: bool,
    allow_alias: bool,
}

impl ExprScope {
    const NONE: Self = Self {
        allow_agg: false,
        allow_alias: false,
    };
    const AGG_ONLY: Self = Self {
        allow_agg: true,
        allow_alias: false,
    };
    const AGG_AND_ALIAS: Self = Self {
        allow_agg: true,
        allow_alias: true,
    };
}

struct CheckedSelect {
    columns: Vec<ColumnMeta>,
    has_agg: bool,
    nested: Option<(Span, ColumnType)>,
}

struct FuncCall<'a> {
    span: Span,
    name: &'a str,
    distinct: bool,
    star: bool,
    args: &'a [Expr],
    filter: Option<&'a Expr>,
}

struct Checker {
    table: TableName,
    referenced_columns: BTreeSet<String>,
    flags: u8,
    aliases: BTreeMap<String, Expr>,
    alias_types: BTreeMap<String, ColumnType>,
}

impl Checker {
    const USES_RAW_ONLY: u8 = 1 << 0;
    const USES_RATE_OR_INCREASE: u8 = 1 << 1;
    const USES_QUANTILE: u8 = 1 << 2;
    const USES_HISTOGRAM_VALUE: u8 = 1 << 3;
    const USES_SEARCH: u8 = 1 << 4;
    const HAS_EXPLICIT_TS: u8 = 1 << 5;
    /// Set while checking a SELECT item that is just a column.
    const WHOLE_COLUMN: u8 = 1 << 6;

    const fn new(table: TableName) -> Self {
        Self {
            table,
            referenced_columns: BTreeSet::new(),
            flags: 0,
            aliases: BTreeMap::new(),
            alias_types: BTreeMap::new(),
        }
    }

    const fn has_flag(&self, bit: u8) -> bool {
        (self.flags & bit) != 0
    }

    fn check_select(
        &mut self,
        select: &[crate::ast::SelectItem],
    ) -> Result<CheckedSelect, SqlError> {
        let mut out_cols = Vec::with_capacity(select.len());
        let mut has_agg = false;
        let mut nested = None;
        for (idx, item) in select.iter().enumerate() {
            if expr_contains_aggregate(&item.expr) {
                has_agg = true;
            }
            if matches!(item.expr.kind, ExprKind::Column(_)) {
                self.flags |= Self::WHOLE_COLUMN;
            } else {
                self.flags &= !Self::WHOLE_COLUMN;
            }
            let ty = self.check_expr(&item.expr, ExprScope::AGG_ONLY)?;
            self.flags &= !Self::WHOLE_COLUMN;
            if ty == ColumnType::Distribution {
                return Err(SqlError::new(
                    Some(item.span),
                    "histogram column 'value' can only be used inside quantile(q, value)",
                ));
            }
            if ty.is_nested() {
                nested = nested.or(Some((item.span, ty)));
            }
            let col_name = item
                .alias
                .clone()
                .unwrap_or_else(|| default_col_name(&item.expr, idx));
            if let Some(ref alias) = item.alias {
                let lower = alias.to_ascii_lowercase();
                self.aliases.insert(lower.clone(), item.expr.clone());
                self.alias_types.insert(lower, ty);
            }
            out_cols.push(ColumnMeta { name: col_name, ty });
        }
        Ok(CheckedSelect {
            columns: out_cols,
            has_agg,
            nested,
        })
    }

    fn check_group_by(
        &mut self,
        group_by: &[GroupItem],
        select: &[crate::ast::SelectItem],
    ) -> Result<Option<i64>, SqlError> {
        let mut time_bucket_ns = None;
        for item in group_by {
            match item {
                GroupItem::Ordinal(ord, span) => {
                    let idx = usize::try_from(*ord).unwrap_or(0).saturating_sub(1);
                    let Some(sel) = select.get(idx) else {
                        return Err(SqlError::new(
                            Some(*span),
                            format!(
                                "GROUP BY ordinal {ord} is out of range (SELECT has {} items)",
                                select.len()
                            ),
                        ));
                    };
                    if expr_contains_aggregate(&sel.expr) {
                        return Err(SqlError::new(
                            Some(*span),
                            "GROUP BY cannot reference an aggregate expression",
                        ));
                    }
                    if let Some(iv) = extract_time_bucket_ns(&sel.expr) {
                        time_bucket_ns = Some(iv);
                    }
                }
                GroupItem::Expr(expr) => {
                    let resolved = resolve_alias_expr(expr, &self.aliases);
                    if expr_contains_aggregate(&resolved) {
                        return Err(SqlError::new(
                            Some(expr.span),
                            "GROUP BY cannot contain aggregate functions",
                        ));
                    }
                    let _ = self.check_expr(&resolved, ExprScope::NONE)?;
                    if let Some(iv) = extract_time_bucket_ns(&resolved) {
                        time_bucket_ns = Some(iv);
                    }
                }
            }
        }
        Ok(time_bucket_ns)
    }

    fn check_order_by(
        &mut self,
        order_by: &[crate::ast::OrderItem],
        out_cols: &[ColumnMeta],
        is_aggregate: bool,
    ) -> Result<(), SqlError> {
        for item in order_by {
            match &item.expr {
                OrderExpr::Ordinal(ord) => {
                    let idx = usize::try_from(*ord).unwrap_or(0).saturating_sub(1);
                    if idx >= out_cols.len() {
                        return Err(SqlError::new(
                            Some(item.span),
                            format!(
                                "ORDER BY ordinal {ord} is out of range (SELECT has {} items)",
                                out_cols.len()
                            ),
                        ));
                    }
                    if let Some(ty) = out_cols.get(idx).map(|col| col.ty)
                        && ty.is_nested()
                    {
                        return Err(nested_misuse(item.span, ty));
                    }
                }
                OrderExpr::Expr(expr) => {
                    let scope = ExprScope {
                        allow_agg: is_aggregate,
                        allow_alias: true,
                    };
                    let _ = self.check_expr(expr, scope)?;
                }
            }
        }
        Ok(())
    }

    fn check_column(
        &mut self,
        span: Span,
        name: &str,
        allow_alias: bool,
    ) -> Result<ColumnType, SqlError> {
        let spec = table_spec(self.table);
        let lower = name.to_ascii_lowercase();
        if let Some(col) = spec.column(&lower) {
            if col.ty.is_nested() && !self.has_flag(Self::WHOLE_COLUMN) {
                return Err(nested_misuse(span, col.ty));
            }
            self.referenced_columns.insert(col.name.to_owned());
            if col.raw_only {
                self.flags |= Self::USES_RAW_ONLY;
            }
            return Ok(col.ty);
        }
        if allow_alias && let Some(&ty) = self.alias_types.get(&lower) {
            if ty.is_nested() {
                return Err(nested_misuse(span, ty));
            }
            return Ok(ty);
        }
        let cols = spec.column_names();
        let mut err = SqlError::new(
            Some(span),
            format!("unknown column '{name}' on table '{}'", self.table.as_str()),
        );
        if let Some(suggestion) = did_you_mean(name, &cols) {
            err = err.with_hint(format!(
                "did you mean '{suggestion}'? (run `microscope sql schema {}` for all columns)",
                self.table.as_str()
            ));
        } else {
            err = err.with_hint(format!("available columns: {}", cols.join(", ")));
        }
        Err(err)
    }

    fn check_map_index(&mut self, span: Span, map: &str) -> Result<ColumnType, SqlError> {
        let spec = table_spec(self.table);
        let lower = map.to_ascii_lowercase();
        let Some(col) = spec.column(&lower) else {
            let cols = spec.column_names();
            let mut err = SqlError::new(
                Some(span),
                format!(
                    "unknown map column '{map}' on table '{}'",
                    self.table.as_str()
                ),
            );
            if let Some(s) = did_you_mean(map, &cols) {
                err = err.with_hint(format!("did you mean '{s}'?"));
            }
            return Err(err);
        };
        if col.ty != ColumnType::Map {
            return Err(SqlError::new(
                Some(span),
                format!("column '{}' is {}, not a map", col.name, col.ty.as_str()),
            ));
        }
        self.referenced_columns.insert(col.name.to_owned());
        if col.raw_only {
            self.flags |= Self::USES_RAW_ONLY;
        }
        Ok(ColumnType::String)
    }

    fn check_case(
        &mut self,
        operand: Option<&Expr>,
        branches: &[crate::ast::CaseBranch],
        else_expr: Option<&Expr>,
        scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let op_ty = match operand {
            Some(op) => Some(self.check_expr(op, scope)?),
            None => None,
        };
        let mut result_ty: Option<ColumnType> = None;
        for b in branches {
            let wt = self.check_expr(&b.when, scope)?;
            if let Some(ot) = op_ty {
                validate_enum_literal(ot, &b.when)?;
                if !types_comparable(ot, wt) {
                    return Err(SqlError::new(
                        Some(b.when.span),
                        format!(
                            "CASE WHEN type {} does not match operand type {}",
                            wt.as_str(),
                            ot.as_str()
                        ),
                    ));
                }
            } else if wt != ColumnType::Bool {
                return Err(SqlError::new(
                    Some(b.when.span),
                    format!("CASE WHEN condition must be bool, got {}", wt.as_str()),
                ));
            }
            let tt = self.check_expr(&b.then, scope)?;
            if result_ty.is_none() {
                result_ty = Some(tt);
            }
        }
        if let Some(e) = else_expr {
            let et = self.check_expr(e, scope)?;
            if result_ty.is_none() {
                result_ty = Some(et);
            }
        }
        Ok(result_ty.unwrap_or(ColumnType::String))
    }

    fn check_expr(&mut self, expr: &Expr, scope: ExprScope) -> Result<ColumnType, SqlError> {
        match &expr.kind {
            ExprKind::Literal(lit) => Ok(match lit {
                Literal::Bool(_) => ColumnType::Bool,
                Literal::Int(_) => ColumnType::Int,
                Literal::Float(_) => ColumnType::Float,
                Literal::Null | Literal::String(_) => ColumnType::String,
                Literal::Interval(_) => ColumnType::Duration,
            }),
            ExprKind::Column(name) => self.check_column(expr.span, name, scope.allow_alias),
            ExprKind::MapIndex { map, .. } => self.check_map_index(expr.span, map),
            ExprKind::Unary { op, expr: inner } => {
                let ty = self.check_expr(inner, scope)?;
                match op {
                    UnaryOp::Not => {
                        if ty != ColumnType::Bool {
                            return Err(SqlError::new(
                                Some(expr.span),
                                format!("NOT expects bool, got {}", ty.as_str()),
                            ));
                        }
                        Ok(ColumnType::Bool)
                    }
                    UnaryOp::Neg => {
                        if !ty.is_numeric() && ty != ColumnType::Duration {
                            return Err(SqlError::new(
                                Some(expr.span),
                                format!(
                                    "unary '-' expects numeric or duration, got {}",
                                    ty.as_str()
                                ),
                            ));
                        }
                        Ok(ty)
                    }
                }
            }
            ExprKind::Binary { left, op, right } => {
                let lt = self.check_expr(left, scope)?;
                let rt = self.check_expr(right, scope)?;
                Self::check_binary(expr.span, *op, left, lt, right, rt)
            }
            ExprKind::IsNull { expr: inner, .. } => {
                let _ = self.check_expr(inner, scope)?;
                Ok(ColumnType::Bool)
            }
            ExprKind::Between {
                expr: inner,
                low,
                high,
                ..
            } => self.check_between(expr.span, inner, low, high, scope),
            ExprKind::InList {
                expr: inner, list, ..
            } => self.check_in_list(inner, list, scope),
            ExprKind::Case {
                operand,
                branches,
                else_expr,
            } => self.check_case(operand.as_deref(), branches, else_expr.as_deref(), scope),
            ExprKind::Cast {
                expr: inner,
                target,
            } => {
                let _ = self.check_expr(inner, scope)?;
                Ok(match target {
                    TypeName::Int => ColumnType::Int,
                    TypeName::Float => ColumnType::Float,
                    TypeName::String => ColumnType::String,
                    TypeName::Bool => ColumnType::Bool,
                    TypeName::Timestamp => ColumnType::Timestamp,
                    TypeName::Duration => ColumnType::Duration,
                })
            }
            ExprKind::Function {
                name,
                distinct,
                star,
                args,
                filter,
            } => self.check_function(
                &FuncCall {
                    span: expr.span,
                    name,
                    distinct: *distinct,
                    star: *star,
                    args,
                    filter: filter.as_deref(),
                },
                scope,
            ),
        }
    }

    fn check_between(
        &mut self,
        span: Span,
        inner: &Expr,
        low: &Expr,
        high: &Expr,
        scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let vt = self.check_expr(inner, scope)?;
        let lt = self.check_expr(low, scope)?;
        let ht = self.check_expr(high, scope)?;
        validate_enum_literal(vt, low)?;
        validate_enum_literal(vt, high)?;
        if !types_comparable(vt, lt) || !types_comparable(vt, ht) {
            return Err(SqlError::new(
                Some(span),
                format!(
                    "incompatible types in BETWEEN: {}, {}, {}",
                    vt.as_str(),
                    lt.as_str(),
                    ht.as_str()
                ),
            ));
        }
        Ok(ColumnType::Bool)
    }

    fn check_in_list(
        &mut self,
        inner: &Expr,
        list: &[Expr],
        scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let vt = self.check_expr(inner, scope)?;
        for item in list {
            let it = self.check_expr(item, scope)?;
            validate_enum_literal(vt, item)?;
            if !types_comparable(vt, it) {
                return Err(SqlError::new(
                    Some(item.span),
                    format!(
                        "incompatible type in IN list: expected {}, got {}",
                        vt.as_str(),
                        it.as_str()
                    ),
                ));
            }
        }
        Ok(ColumnType::Bool)
    }

    fn check_binary(
        span: Span,
        op: BinaryOp,
        left: &Expr,
        lt: ColumnType,
        right: &Expr,
        rt: ColumnType,
    ) -> Result<ColumnType, SqlError> {
        match op {
            BinaryOp::And | BinaryOp::Or => {
                if lt != ColumnType::Bool || rt != ColumnType::Bool {
                    return Err(SqlError::new(
                        Some(span),
                        format!(
                            "logical operator requires bool operands, got {} and {}",
                            lt.as_str(),
                            rt.as_str()
                        ),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Like | BinaryOp::ILike => {
                if !is_string_like(lt) || !is_string_like(rt) {
                    return Err(SqlError::new(
                        Some(span),
                        format!(
                            "LIKE/ILIKE requires string operands, got {} and {}",
                            lt.as_str(),
                            rt.as_str()
                        ),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte => {
                validate_enum_literal(lt, right)?;
                validate_enum_literal(rt, left)?;
                validate_id_literal(lt, right)?;
                validate_id_literal(rt, left)?;
                if !types_comparable(lt, rt) {
                    return Err(SqlError::new(
                        Some(span),
                        format!("cannot compare {} and {}", lt.as_str(), rt.as_str()),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                Self::check_binary_arithmetic(span, op, lt, rt)
            }
        }
    }

    fn check_binary_arithmetic(
        span: Span,
        op: BinaryOp,
        lt: ColumnType,
        rt: ColumnType,
    ) -> Result<ColumnType, SqlError> {
        match op {
            BinaryOp::Add | BinaryOp::Sub => {
                if (lt == ColumnType::Timestamp && rt == ColumnType::Duration)
                    || (op == BinaryOp::Add
                        && lt == ColumnType::Duration
                        && rt == ColumnType::Timestamp)
                {
                    return Ok(ColumnType::Timestamp);
                }
                if (op == BinaryOp::Sub
                    && lt == ColumnType::Timestamp
                    && rt == ColumnType::Timestamp)
                    || (lt == ColumnType::Duration && rt == ColumnType::Duration)
                {
                    return Ok(ColumnType::Duration);
                }
                if lt.is_numeric() && rt.is_numeric() {
                    return Ok(if lt == ColumnType::Float || rt == ColumnType::Float {
                        ColumnType::Float
                    } else {
                        ColumnType::Int
                    });
                }
                Err(SqlError::new(
                    Some(span),
                    format!(
                        "cannot apply arithmetic to {} and {}",
                        lt.as_str(),
                        rt.as_str()
                    ),
                ))
            }
            BinaryOp::Mul => {
                if lt.is_numeric() && rt.is_numeric() {
                    Ok(if lt == ColumnType::Float || rt == ColumnType::Float {
                        ColumnType::Float
                    } else {
                        ColumnType::Int
                    })
                } else {
                    Err(SqlError::new(
                        Some(span),
                        format!("cannot multiply {} and {}", lt.as_str(), rt.as_str()),
                    ))
                }
            }
            BinaryOp::Div => {
                if (lt.is_numeric() || lt == ColumnType::Duration)
                    && (rt.is_numeric() || rt == ColumnType::Duration)
                {
                    Ok(ColumnType::Float)
                } else {
                    Err(SqlError::new(
                        Some(span),
                        format!("cannot divide {} and {}", lt.as_str(), rt.as_str()),
                    ))
                }
            }
            _ => Err(SqlError::new(Some(span), "unsupported arithmetic operator")),
        }
    }

    fn validate_function_call(
        &mut self,
        lower: &str,
        call: &FuncCall<'_>,
        scope: ExprScope,
    ) -> Result<&'static crate::catalog::FunctionSpec, SqlError> {
        let Some(spec) = function_spec(lower) else {
            let names: Vec<&str> = FUNCTIONS.iter().map(|f| f.name).collect();
            let mut err =
                SqlError::new(Some(call.span), format!("unknown function '{}'", call.name));
            if let Some(s) = did_you_mean(call.name, &names) {
                err = err.with_hint(format!("did you mean '{s}'?"));
            } else {
                err = err.with_hint(format!("supported functions: {}", names.join(", ")));
            }
            return Err(err);
        };

        if spec.is_aggregate && !scope.allow_agg {
            return Err(SqlError::new(
                Some(call.span),
                format!("aggregate function '{}()' is not allowed here", call.name),
            ));
        }

        if !spec.is_aggregate && call.filter.is_some() {
            return Err(SqlError::new(
                Some(call.span),
                format!(
                    "FILTER (WHERE ...) is only allowed on aggregate functions, not '{}()'",
                    call.name
                ),
            ));
        }

        if let Some(pred) = call.filter {
            let pt = self.check_expr(pred, ExprScope::NONE)?;
            if pt != ColumnType::Bool {
                return Err(SqlError::new(
                    Some(pred.span),
                    format!("FILTER predicate must be bool, got {}", pt.as_str()),
                ));
            }
        }

        if call.star && lower != "count" {
            return Err(SqlError::new(
                Some(call.span),
                format!(
                    "'*' argument is only allowed in count(*), not '{}(*)'",
                    call.name
                ),
            ));
        }
        if call.distinct && lower != "count" {
            return Err(SqlError::new(
                Some(call.span),
                format!(
                    "DISTINCT is only supported in count(DISTINCT x), not '{}()'",
                    call.name
                ),
            ));
        }

        let num_args = if call.star { 0 } else { call.args.len() };
        if !call.star && (num_args < spec.min_args || num_args > spec.max_args) {
            return Err(SqlError::new(
                Some(call.span),
                format!(
                    "{}() expects {}{} argument(s), got {num_args}",
                    spec.name,
                    spec.min_args,
                    if spec.max_args > spec.min_args {
                        format!("..={}", spec.max_args)
                    } else {
                        String::new()
                    }
                ),
            )
            .with_hint(format!("signature: {}", spec.signature)));
        }

        Ok(spec)
    }

    fn check_function(
        &mut self,
        call: &FuncCall<'_>,
        scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let lower = call.name.to_ascii_lowercase();
        let spec = self.validate_function_call(&lower, call, scope)?;
        // Prevent nested aggregates inside aggregate arguments.
        let child_scope = ExprScope {
            allow_agg: if spec.is_aggregate {
                false
            } else {
                scope.allow_agg
            },
            allow_alias: scope.allow_alias,
        };
        if spec.is_aggregate {
            self.check_aggregate_function(&lower, call, child_scope)
        } else {
            self.check_scalar_function(&lower, call, child_scope)
        }
    }

    fn check_aggregate_function(
        &mut self,
        lower: &str,
        call: &FuncCall<'_>,
        child_scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let args = call.args;
        match lower {
            "count" => {
                for arg in args {
                    let _ = self.check_expr(arg, child_scope)?;
                }
                Ok(ColumnType::Int)
            }
            "sum" | "avg" => {
                let at = self.check_expr(&args[0], child_scope)?;
                if !at.is_numeric() && at != ColumnType::Duration {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects numeric or duration, got {}", at.as_str()),
                    ));
                }
                if lower == "avg" && at == ColumnType::Int {
                    Ok(ColumnType::Float)
                } else {
                    Ok(at)
                }
            }
            "min" | "max" => {
                let at = self.check_expr(&args[0], child_scope)?;
                if matches!(
                    at,
                    ColumnType::Map | ColumnType::Distribution | ColumnType::StringList
                ) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() cannot be applied to {}", at.as_str()),
                    ));
                }
                Ok(at)
            }
            "rate" | "increase" => {
                if self.table != TableName::Metrics {
                    return Err(SqlError::new(
                        Some(call.span),
                        format!("{lower}() is only valid on the metrics table"),
                    ));
                }
                if !matches!(&args[0].kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("value"))
                {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() must be called as {lower}(value)"),
                    ));
                }
                let _ = self.check_expr(&args[0], ExprScope::NONE)?;
                self.flags |= Self::USES_RATE_OR_INCREASE;
                Ok(ColumnType::Float)
            }
            "last" => {
                if !table_spec(self.table).has_ts {
                    return Err(SqlError::new(
                        Some(call.span),
                        format!(
                            "last() requires a timestamped table, not '{}'",
                            self.table.as_str()
                        ),
                    ));
                }
                self.check_expr(&args[0], ExprScope::NONE)
            }
            "quantile" => self.check_quantile_function(args),
            _ => Err(SqlError::new(
                Some(call.span),
                format!("unsupported function '{}'", call.name),
            )),
        }
    }

    fn check_quantile_function(&mut self, args: &[Expr]) -> Result<ColumnType, SqlError> {
        self.flags |= Self::USES_QUANTILE;
        let q = match &args[0].kind {
            ExprKind::Literal(Literal::Float(f)) => *f,
            ExprKind::Literal(Literal::Int(i)) => {
                return Err(SqlError::new(
                    Some(args[0].span),
                    format!("quantile q must be strictly between 0 and 1, got {i}"),
                ));
            }
            _ => {
                return Err(SqlError::new(
                    Some(args[0].span),
                    "quantile(q, expr) requires a float literal q in (0, 1)",
                ));
            }
        };
        if !(0.0 < q && q < 1.0) {
            return Err(SqlError::new(
                Some(args[0].span),
                format!("quantile q must be strictly between 0 and 1, got {q}"),
            ));
        }
        let vt = self.check_expr(&args[1], ExprScope::NONE)?;
        match vt {
            ColumnType::Duration => Ok(ColumnType::Duration),
            ColumnType::Int | ColumnType::Float => Ok(ColumnType::Float),
            ColumnType::Distribution => {
                self.flags |= Self::USES_HISTOGRAM_VALUE;
                Ok(ColumnType::Float)
            }
            _ => Err(SqlError::new(
                Some(args[1].span),
                format!(
                    "quantile() expects duration, numeric, or histogram value, got {}",
                    vt.as_str()
                ),
            )),
        }
    }

    fn check_scalar_function(
        &mut self,
        lower: &str,
        call: &FuncCall<'_>,
        child_scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let args = call.args;
        match lower {
            "now" => Ok(ColumnType::Timestamp),
            "time_bucket" => self.check_time_bucket_function(args, child_scope),
            "search" | "lower" | "upper" | "length" | "substr" | "split_part" => {
                self.check_string_function(lower, call, child_scope)
            }
            "abs" => {
                let t = self.check_expr(&args[0], child_scope)?;
                if !t.is_numeric() && t != ColumnType::Duration {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("abs() expects numeric or duration, got {}", t.as_str()),
                    ));
                }
                Ok(t)
            }
            "round" | "floor" | "ceil" => {
                let t0 = self.check_expr(&args[0], child_scope)?;
                if !t0.is_numeric() {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects numeric, got {}", t0.as_str()),
                    ));
                }
                if let Some(a1) = args.get(1) {
                    let t1 = self.check_expr(a1, child_scope)?;
                    if t1 != ColumnType::Int {
                        return Err(SqlError::new(
                            Some(a1.span),
                            "round() digits argument must be int",
                        ));
                    }
                }
                Ok(ColumnType::Float)
            }
            "coalesce" | "nullif" => {
                let mut ty = ColumnType::String;
                for (i, arg) in args.iter().enumerate() {
                    let t = self.check_expr(arg, child_scope)?;
                    if (i == 0 && !matches!(arg.kind, ExprKind::Literal(Literal::Null)))
                        || (ty == ColumnType::String
                            && matches!(args[0].kind, ExprKind::Literal(Literal::Null)))
                    {
                        ty = t;
                    }
                }
                Ok(ty)
            }
            _ => Err(SqlError::new(
                Some(call.span),
                format!("unsupported function '{}'", call.name),
            )),
        }
    }

    fn check_time_bucket_function(
        &mut self,
        args: &[Expr],
        child_scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let t0 = self.check_expr(&args[0], child_scope)?;
        if t0 != ColumnType::Timestamp {
            return Err(SqlError::new(
                Some(args[0].span),
                format!(
                    "time_bucket() first argument must be timestamp, got {}",
                    t0.as_str()
                ),
            ));
        }
        match &args[1].kind {
            ExprKind::Literal(Literal::String(s)) => {
                Interval::parse(s).map_err(|m| SqlError::new(Some(args[1].span), m))?;
            }
            ExprKind::Literal(Literal::Interval(_)) => {}
            _ => {
                return Err(SqlError::new(
                    Some(args[1].span),
                    "time_bucket() second argument must be an interval string literal, e.g. '5 minutes'",
                ));
            }
        }
        Ok(ColumnType::Timestamp)
    }

    fn check_string_function(
        &mut self,
        lower: &str,
        call: &FuncCall<'_>,
        child_scope: ExprScope,
    ) -> Result<ColumnType, SqlError> {
        let args = call.args;
        match lower {
            "search" => {
                let t0 = self.check_expr(&args[0], child_scope)?;
                if !is_string_like(t0) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!(
                            "search() first argument must be string, got {}",
                            t0.as_str()
                        ),
                    ));
                }
                if !matches!(&args[1].kind, ExprKind::Literal(Literal::String(_))) {
                    return Err(SqlError::new(
                        Some(args[1].span),
                        "search() second argument must be a string literal",
                    ));
                }
                self.flags |= Self::USES_SEARCH | Self::USES_RAW_ONLY;
                Ok(ColumnType::Bool)
            }
            "lower" | "upper" => {
                let t = self.check_expr(&args[0], child_scope)?;
                if !is_string_like(t) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects string, got {}", t.as_str()),
                    ));
                }
                Ok(ColumnType::String)
            }
            "length" => {
                let t = self.check_expr(&args[0], child_scope)?;
                if !is_string_like(t) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("length() expects string, got {}", t.as_str()),
                    ));
                }
                Ok(ColumnType::Int)
            }
            "substr" => {
                let t0 = self.check_expr(&args[0], child_scope)?;
                let t1 = self.check_expr(&args[1], child_scope)?;
                if !is_string_like(t0) || t1 != ColumnType::Int {
                    return Err(SqlError::new(
                        Some(call.span),
                        "substr(s, start[, len]) expects (string, int[, int])",
                    ));
                }
                if let Some(a2) = args.get(2) {
                    let t2 = self.check_expr(a2, child_scope)?;
                    if t2 != ColumnType::Int {
                        return Err(SqlError::new(Some(a2.span), "substr() length must be int"));
                    }
                }
                Ok(ColumnType::String)
            }
            "split_part" => {
                let t0 = self.check_expr(&args[0], child_scope)?;
                let t1 = self.check_expr(&args[1], child_scope)?;
                let t2 = self.check_expr(&args[2], child_scope)?;
                if !is_string_like(t0) || !is_string_like(t1) || t2 != ColumnType::Int {
                    return Err(SqlError::new(
                        Some(call.span),
                        "split_part(s, delim, index) expects (string, string, int)",
                    ));
                }
                Ok(ColumnType::String)
            }
            _ => Err(SqlError::new(
                Some(call.span),
                format!("unsupported function '{}'", call.name),
            )),
        }
    }
}

const fn is_string_like(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::String
            | ColumnType::TraceId
            | ColumnType::SpanId
            | ColumnType::Severity
            | ColumnType::SpanKind
            | ColumnType::SpanStatus
            | ColumnType::MetricKind
            | ColumnType::SignalKind
            | ColumnType::AttrScope
    )
}

fn types_comparable(a: ColumnType, b: ColumnType) -> bool {
    if a == b {
        return true;
    }
    if a.is_numeric() && b.is_numeric() {
        return true;
    }
    matches!(
        (a, b),
        (
            ColumnType::Timestamp
                | ColumnType::Severity
                | ColumnType::SpanKind
                | ColumnType::SpanStatus
                | ColumnType::MetricKind
                | ColumnType::SignalKind
                | ColumnType::AttrScope
                | ColumnType::TraceId
                | ColumnType::SpanId,
            ColumnType::String
        ) | (
            ColumnType::String,
            ColumnType::Timestamp
                | ColumnType::Severity
                | ColumnType::SpanKind
                | ColumnType::SpanStatus
                | ColumnType::MetricKind
                | ColumnType::SignalKind
                | ColumnType::AttrScope
                | ColumnType::TraceId
                | ColumnType::SpanId
        )
    )
}

fn validate_enum_literal(ty: ColumnType, expr: &Expr) -> Result<(), SqlError> {
    let ExprKind::Literal(Literal::String(s)) = &expr.kind else {
        return Ok(());
    };
    let (valid, names, label) = match ty {
        ColumnType::Severity => (Severity::parse(s).is_some(), Severity::NAMES, "severity"),
        ColumnType::SpanKind => (SpanKind::parse(s).is_some(), SpanKind::NAMES, "span kind"),
        ColumnType::SpanStatus => (
            SpanStatus::parse(s).is_some(),
            SpanStatus::NAMES,
            "span status",
        ),
        ColumnType::MetricKind => (
            MetricKind::parse(s).is_some(),
            MetricKind::NAMES,
            "metric kind",
        ),
        ColumnType::SignalKind => (SignalKind::parse(s).is_some(), SignalKind::NAMES, "signal"),
        ColumnType::AttrScope => (AttrScope::parse(s).is_some(), AttrScope::NAMES, "scope"),
        _ => return Ok(()),
    };
    if !valid {
        let mut err = SqlError::new(Some(expr.span), format!("invalid {label} '{s}'"));
        if let Some(hint) = did_you_mean(s, names) {
            err = err.with_hint(format!(
                "did you mean '{hint}'? (valid values: {})",
                names.join(", ")
            ));
        } else {
            err = err.with_hint(format!("valid values: {}", names.join(", ")));
        }
        return Err(err);
    }
    Ok(())
}

fn validate_id_literal(ty: ColumnType, expr: &Expr) -> Result<(), SqlError> {
    let ExprKind::Literal(Literal::String(s)) = &expr.kind else {
        return Ok(());
    };
    match ty {
        ColumnType::TraceId => {
            if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(SqlError::new(
                    Some(expr.span),
                    format!("invalid trace_id '{s}': expected 32 hex characters"),
                ));
            }
        }
        ColumnType::SpanId if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            return Err(SqlError::new(
                Some(expr.span),
                format!("invalid span_id '{s}': expected 16 hex characters"),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn resolve_alias_expr(expr: &Expr, aliases: &BTreeMap<String, Expr>) -> Expr {
    if let ExprKind::Column(c) = &expr.kind
        && let Some(aliased) = aliases.get(&c.to_ascii_lowercase())
    {
        return aliased.clone();
    }
    expr.clone()
}

fn extract_time_bucket_ns(expr: &Expr) -> Option<i64> {
    if let ExprKind::Function { name, args, .. } = &expr.kind
        && name.eq_ignore_ascii_case("time_bucket")
        && args.len() == 2
    {
        match &args[1].kind {
            ExprKind::Literal(Literal::String(s)) => Interval::parse(s).ok().map(|i| i.nanos),
            ExprKind::Literal(Literal::Interval(iv)) => Some(iv.nanos),
            _ => None,
        }
    } else {
        None
    }
}

fn default_col_name(expr: &Expr, idx: usize) -> String {
    match &expr.kind {
        ExprKind::Column(c) => c.clone(),
        ExprKind::MapIndex { map, key } => format!("{map}['{key}']"),
        ExprKind::Function { name, .. } => name.clone(),
        _ => format!("col_{}", idx + 1),
    }
}

fn expr_filters_kind_counter(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => expr_filters_kind_counter(left) || expr_filters_kind_counter(right),
        ExprKind::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            (matches!(&left.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("kind"))
                && matches!(&right.kind, ExprKind::Literal(Literal::String(s)) if s.eq_ignore_ascii_case("counter")))
                || (matches!(&right.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("kind"))
                    && matches!(&left.kind, ExprKind::Literal(Literal::String(s)) if s.eq_ignore_ascii_case("counter")))
        }
        _ => false,
    }
}
