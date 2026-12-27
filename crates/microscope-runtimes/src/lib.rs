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

#[derive(Clone, PartialEq, Eq)]
pub struct ExceptionStops {
    stopping: u64,
    raised_filter: Option<Arc<str>>,
}

const _: () = assert!(runtime_model::EXCEPTION_FILTERS.len() <= 64);

impl Default for ExceptionStops {
    fn default() -> Self {
        Self::filters()
            .iter()
            .enumerate()
            .filter(|(_, filter)| filter.default)
            .fold(Self::NONE, |stops, (index, _)| Self {
                stopping: stops.stopping | Self::bit_at(index),
                raised_filter: None,
            })
    }
}

impl fmt::Debug for ExceptionStops {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_set()
            .entries(
                Self::filters()
                    .iter()
                    .filter(|filter| self.stops(filter.id))
                    .map(|filter| filter.id),
            )
            .finish()
    }
}

impl ExceptionStops {
    pub const NONE: Self = Self {
        stopping: 0,
        raised_filter: None,
    };

    #[must_use]
    pub const fn filters() -> &'static [ExceptionFilter] {
        &runtime_model::EXCEPTION_FILTERS
    }

    fn bit(filter: &str) -> Option<u64> {
        Self::filters()
            .iter()
            .position(|known| known.id == filter)
            .map(Self::bit_at)
    }

    const fn bit_at(index: usize) -> u64 {
        1 << index
    }

    #[must_use]
    pub fn stops(&self, filter: &str) -> bool {
        Self::bit(filter).is_some_and(|bit| self.stopping & bit != 0)
    }

    #[must_use]
    pub fn raised_filter(&self) -> Option<&str> {
        self.raised_filter.as_deref()
    }

    #[must_use]
    pub fn with(self, filter: &str, stops: bool) -> Option<Self> {
        let bit = Self::bit(filter)?;
        let raised_filter = if filter == "python-raised" && !stops {
            None
        } else {
            self.raised_filter
        };
        Some(Self {
            stopping: if stops {
                self.stopping | bit
            } else {
                self.stopping & !bit
            },
            raised_filter,
        })
    }

    #[must_use]
    pub fn with_raised_filter(mut self, filter: Option<Arc<str>>) -> Self {
        self.raised_filter = filter;
        self
    }
}
