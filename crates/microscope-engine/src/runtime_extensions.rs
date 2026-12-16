//! Registers language-crate load-time [`ImageExtension`]s and combines runtime
//! model detection across `microscope-runtimes` and sibling language crates.

use std::sync::{Arc, OnceLock};

use microscope_debuginfo::ImageExtension;
use microscope_debuginfo::debug_info::DebugFileSearch;
use microscope_runtimes::runtime_model::{RuntimeImage, RuntimeModel, Unbound};

/// Returns all registered load-time [`ImageExtension`]s for language runtimes.
#[must_use]
pub fn image_extensions() -> Arc<[Arc<dyn ImageExtension>]> {
    static EXTENSIONS: OnceLock<Arc<[Arc<dyn ImageExtension>]>> = OnceLock::new();
    Arc::clone(EXTENSIONS.get_or_init(|| {
        Arc::from([
            microscope_lang_python::image_extension(),
            microscope_lang_node::image_extension(),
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
