//! Language runtime models (Go, Tokio, Rust, CPython, Node.js/V8, async futures).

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

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use microscope_core::ExceptionFilter;
pub(crate) use microscope_primitives::span;

pub mod runtime_model;

#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

pub mod protocol {
    pub use crate::ExceptionStops;
    pub use microscope_core::{ExceptionFilter, LanguageExceptionKind};
}

/// Active language-exception stop filters and optional raised-exception type filter.
///
/// Language-agnostic at the `microscope-runtimes` layer: callers supply the
/// active runtime catalog's [`runtime_model::RuntimeDescriptor`]s or
/// [`ExceptionFilter`] slice when constructing defaults or toggling filters.
#[derive(Clone, PartialEq, Eq)]
pub struct ExceptionStops {
    stopping: BTreeSet<&'static str>,
    raised_filter: Option<Arc<str>>,
}

impl Default for ExceptionStops {
    fn default() -> Self {
        Self::defaults_for(&runtime_model::EXCEPTION_FILTERS)
    }
}

impl fmt::Debug for ExceptionStops {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(&self.stopping).finish()
    }
}

impl ExceptionStops {
    pub const NONE: Self = Self {
        stopping: BTreeSet::new(),
        raised_filter: None,
    };

    #[must_use]
    pub const fn filters() -> &'static [ExceptionFilter] {
        &runtime_model::EXCEPTION_FILTERS
    }

    #[must_use]
    pub fn defaults_for(filters: &[ExceptionFilter]) -> Self {
        let stopping = filters
            .iter()
            .filter(|filter| filter.default)
            .map(|filter| filter.id)
            .collect();
        Self {
            stopping,
            raised_filter: None,
        }
    }

    #[must_use]
    pub fn stops(&self, filter: &str) -> bool {
        self.stopping.contains(filter)
    }

    #[must_use]
    pub fn raised_filter(&self) -> Option<&str> {
        self.raised_filter.as_deref()
    }

    #[must_use]
    pub fn with(self, filter: &str, stops: bool) -> Option<Self> {
        self.with_descriptors(&runtime_model::DESCRIPTORS, filter, stops)
    }

    #[must_use]
    pub fn with_descriptors(
        mut self,
        descriptors: &[runtime_model::RuntimeDescriptor],
        filter: &str,
        stops: bool,
    ) -> Option<Self> {
        let known = descriptors
            .iter()
            .flat_map(|descriptor| descriptor.exception_filters)
            .find(|known| known.id == filter)?;
        let clears_raised_filter = !stops
            && descriptors
                .iter()
                .any(|descriptor| descriptor.type_filtered_exception == Some(known.id));
        if stops {
            self.stopping.insert(known.id);
        } else {
            self.stopping.remove(known.id);
        }
        if clears_raised_filter {
            self.raised_filter = None;
        }
        Some(self)
    }

    #[must_use]
    pub fn with_raised_filter(mut self, filter: Option<Arc<str>>) -> Self {
        self.raised_filter = filter;
        self
    }

    pub fn fmt_with(
        &self,
        filters: &[ExceptionFilter],
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        formatter
            .debug_set()
            .entries(
                filters
                    .iter()
                    .filter(|filter| self.stops(filter.id))
                    .map(|filter| filter.id),
            )
            .finish()
    }
}
