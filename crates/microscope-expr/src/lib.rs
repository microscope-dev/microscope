//! Pure expression parser, binder, evaluator, scalar value summaries, and
//! breakpoint conditions.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub mod condition;
pub mod eval;
pub mod summary;

pub use condition::{Condition, LogMessage, LogSegment};
pub use eval::Evaluation;
pub use eval::bind::Mode as EvaluationMode;
pub use eval::error::{ErrorKind as ExpressionErrorKind, ExpressionError};
pub use eval::syntax::{Expression, Span};
pub use summary::{
    Characters, characters as characters_of, float as float_text, function as function_text,
    integer as integer_text, quoted as quoted_text, scalar as scalar_text, symbol as symbol_text,
    value as value_summary,
};
