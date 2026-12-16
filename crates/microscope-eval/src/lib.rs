//! Pure expression evaluator, type visualizers (`.views`), breakpoint conditions,
//! and project view discovery.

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
pub mod view;
pub mod view_files;

pub(crate) use microscope_primitives::span;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

use microscope_core::ViewName;

pub use condition::{Condition, LogMessage, LogSegment};
pub use eval::Evaluation;
pub use eval::bind::Mode as EvaluationMode;
pub use eval::error::{ErrorKind as ExpressionErrorKind, ExpressionError};
pub use eval::syntax::{Expression, Span};
pub use view::summary::{
    Characters, characters as characters_of, float as float_text, function as function_text,
    integer as integer_text, quoted as quoted_text, scalar as scalar_text, symbol as symbol_text,
    value as value_summary,
};
pub use view::syntax::Error as ViewFileError;

#[must_use]
pub fn built_in_views() -> Vec<std::sync::Arc<ViewName>> {
    view::ViewSet::built_in()
        .views()
        .iter()
        .map(|view| view::name_of(view))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedRun {
    pub kernel: String,

    pub events: usize,

    pub outcome: std::result::Result<usize, String>,
}

pub fn replay_kernel_runs(
    text: &str,
    wasm: Option<&[u8]>,
) -> std::result::Result<Vec<ReplayedRun>, String> {
    let recordings = view::kernel::parse_recordings(text)?;
    let mut replayed = Vec::new();

    for recording in &recordings {
        let kernel = match wasm {
            Some(wasm) => std::sync::Arc::new(view::kernel::Kernel::new(
                &recording.kernel,
                "replayed",
                wasm,
            )?),
            None => view::ViewSet::built_in()
                .kernel(&recording.kernel)
                .ok_or_else(|| format!("no built-in kernel is named `{}`", recording.kernel))?,
        };

        replayed.push(ReplayedRun {
            kernel: recording.kernel.clone(),
            events: recording.events.len(),
            outcome: view::kernel::replay(&kernel, recording),
        });
    }

    Ok(replayed)
}

#[must_use]
pub fn is_built_in_view(name: &ViewName) -> bool {
    view::ViewSet::built_in()
        .views()
        .iter()
        .any(|view| view.source == name.source && view.line == name.line)
}
