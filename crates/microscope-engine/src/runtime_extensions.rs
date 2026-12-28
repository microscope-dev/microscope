//! Registers language-crate load-time [`ImageExtension`]s and combines runtime
//! model detection and metadata across `microscope-runtimes` and sibling language crates.

use std::fmt;
use std::sync::{Arc, OnceLock};

use microscope_core::ExceptionFilter;
use microscope_debuginfo::ImageExtension;
use microscope_debuginfo::debug_info::DebugFileSearch;
use microscope_runtimes::runtime_model::{
    RuntimeDescriptor, RuntimeImage, RuntimeModel, Unbound, names_prefixed_function,
};

/// Static metadata descriptors for every built-in and language-crate runtime.
pub const RUNTIME_DESCRIPTORS: &[RuntimeDescriptor] = &[
    microscope_runtimes::runtime_model::DESCRIPTORS[0],
    microscope_runtimes::runtime_model::DESCRIPTORS[1],
    microscope_runtimes::runtime_model::DESCRIPTORS[2],
    microscope_lang_python::RUNTIME_DESCRIPTOR,
    microscope_lang_node::RUNTIME_DESCRIPTOR,
];

/// Task noun `(singular, plural)` pairs across all registered task runtimes.
pub const TASK_NOUNS: [(&str, &str); 3] = [
    microscope_runtimes::runtime_model::TASK_NOUNS[0],
    microscope_runtimes::runtime_model::TASK_NOUNS[1],
    microscope_lang_node::TASK_NOUN,
];

/// Function-breakpoint prefixes owned by interpreted runtimes (`py:`, `js:`).
pub const FUNCTION_PREFIXES: [&str; 2] = [
    microscope_lang_python::FUNCTION_PREFIX,
    microscope_lang_node::FUNCTION_PREFIX,
];

/// All language-exception stop filters across Go, Rust, Python, and Node/V8.
pub const EXCEPTION_FILTERS: [ExceptionFilter; 9] = [
    microscope_runtimes::runtime_model::EXCEPTION_FILTERS[0],
    microscope_runtimes::runtime_model::EXCEPTION_FILTERS[1],
    microscope_runtimes::runtime_model::EXCEPTION_FILTERS[2],
    microscope_runtimes::runtime_model::EXCEPTION_FILTERS[3],
    microscope_lang_python::EXCEPTION_FILTERS[0],
    microscope_lang_python::EXCEPTION_FILTERS[1],
    microscope_lang_python::EXCEPTION_FILTERS[2],
    microscope_lang_node::EXCEPTION_FILTERS[0],
    microscope_lang_node::EXCEPTION_FILTERS[1],
];

/// Returns `true` when `name` uses a registered runtime function-breakpoint prefix.
#[must_use]
pub fn names_runtime_function(name: &str) -> bool {
    names_prefixed_function(name, &FUNCTION_PREFIXES)
}

/// Active language-exception stop filters across all runtimes registered in `microscope-engine`.
#[derive(Clone, PartialEq, Eq)]
pub struct ExceptionStops(microscope_runtimes::ExceptionStops);

impl Default for ExceptionStops {
    fn default() -> Self {
        Self(microscope_runtimes::ExceptionStops::defaults_for(
            &EXCEPTION_FILTERS,
        ))
    }
}

impl fmt::Debug for ExceptionStops {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt_with(&EXCEPTION_FILTERS, formatter)
    }
}

impl ExceptionStops {
    pub const NONE: Self = Self(microscope_runtimes::ExceptionStops::NONE);

    #[must_use]
    pub const fn filters() -> &'static [ExceptionFilter] {
        &EXCEPTION_FILTERS
    }

    #[must_use]
    pub fn stops(&self, filter: &str) -> bool {
        self.0.stops(filter)
    }

    #[must_use]
    pub fn raised_filter(&self) -> Option<&str> {
        self.0.raised_filter()
    }

    #[must_use]
    pub fn with(self, filter: &str, stops: bool) -> Option<Self> {
        self.0
            .with_descriptors(RUNTIME_DESCRIPTORS, filter, stops)
            .map(Self)
    }

    #[must_use]
    pub fn with_raised_filter(self, filter: Option<Arc<str>>) -> Self {
        Self(self.0.with_raised_filter(filter))
    }

    #[must_use]
    pub(crate) const fn as_runtime(&self) -> &microscope_runtimes::ExceptionStops {
        &self.0
    }

    #[must_use]
    pub(crate) fn into_runtime(self) -> microscope_runtimes::ExceptionStops {
        self.0
    }
}

/// Returns all registered load-time [`ImageExtension`]s for language runtimes.
#[must_use]
pub fn image_extensions() -> Arc<[Arc<dyn ImageExtension>]> {
    static EXTENSIONS: OnceLock<Arc<[Arc<dyn ImageExtension>]>> = OnceLock::new();
    Arc::clone(EXTENSIONS.get_or_init(|| {
        Arc::from([
            microscope_lang_python::image_extension(),
            microscope_lang_node::image_extension(),
            microscope_lang_bun::image_extension(),
        ])
    }))
}

/// Ensures `search` carries the engine's default language [`ImageExtension`]s
/// when none were explicitly attached.
#[must_use]
pub fn with_default_extensions(search: DebugFileSearch) -> DebugFileSearch {
    if search.extensions().is_empty() {
        search.with_extensions(image_extensions())
    } else {
        search
    }
}

/// Returns a default [`DebugFileSearch`] configured with the engine's language
/// [`ImageExtension`]s.
#[must_use]
pub fn default_debug_file_search() -> DebugFileSearch {
    DebugFileSearch::default().with_extensions(image_extensions())
}

/// Detects all runtime models supported by `image` across `microscope-runtimes`
/// and sibling language crates.
#[must_use]
pub fn detect_runtimes(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Vec<Result<Arc<dyn RuntimeModel>, Unbound>> {
    microscope_runtimes::runtime_model::detect(image)
        .into_iter()
        .chain(microscope_lang_python::detect(image))
        .chain(microscope_lang_node::detect(image))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exception_stops_combines_all_registered_runtimes_and_clears_type_filter() {
        let defaults = ExceptionStops::default();
        assert!(defaults.stops("unhandled"));
        assert!(defaults.stops("rust-panic"));
        assert!(defaults.stops("python-uncaught"));
        assert!(!defaults.stops("python-raised"));
        assert!(!defaults.stops("javascript-thrown"));

        let filtered = ExceptionStops::NONE
            .with("python-raised", true)
            .expect("known python filter")
            .with_raised_filter(Some(Arc::from("ValueError")));
        assert_eq!(filtered.raised_filter(), Some("ValueError"));

        // Toggling another filter preserves the raised type filter.
        let still_filtered = filtered
            .with("javascript-uncaught", true)
            .expect("known node filter");
        assert_eq!(still_filtered.raised_filter(), Some("ValueError"));

        // Disabling the type-filtered exception clears raised_filter via its descriptor.
        let cleared = still_filtered
            .with("python-raised", false)
            .expect("known python filter");
        assert_eq!(cleared.raised_filter(), None);
        assert!(cleared.stops("javascript-uncaught"));
        assert!(ExceptionStops::NONE.with("unknown-filter", true).is_none());
    }

    #[test]
    fn runtime_function_prefixes_come_from_registered_languages() {
        assert!(names_runtime_function("py:foo"));
        assert!(names_runtime_function("js:bar"));
        assert!(!names_runtime_function("py::foo"));
        assert!(!names_runtime_function("std::vec::Vec"));
    }
}
