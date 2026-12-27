//! Lazy, cache-sharing module image handles for [`super::Stacks`].

use std::path::PathBuf;
use std::sync::Arc;

use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::process_atlas::{OwnedLine, hex, symbolize_lines};
use crate::{ImageAddress, ModuleImageId};

use super::live;

#[derive(Clone, Default)]
pub(super) struct LoadedImage {
    pub(super) info: Option<Arc<DebugInfo>>,
    pub(super) identity: Option<Arc<Identity>>,
    pub(super) deferred: Option<Arc<Deferred>>,
    pub(super) v8: bool,
}

impl LoadedImage {
    pub(super) fn new(
        info: Option<Arc<DebugInfo>>,
        identity: Option<Arc<Identity>>,
        deferred: Option<Arc<Deferred>>,
    ) -> Self {
        let v8 = info
            .as_deref()
            .is_some_and(|info| microscope_lang_node::is_v8(&info.image));
        Self {
            info,
            identity,
            deferred,
            v8,
        }
    }
}

pub(super) struct LazyImage {
    pub(super) path: PathBuf,
    pub(super) id: ModuleImageId,
    pub(super) search: DebugFileSearch,
    pub(super) loaded: std::sync::OnceLock<LoadedImage>,
    pub(super) header_runtime: std::sync::OnceLock<(bool, bool)>,
}

#[derive(Clone)]
enum ImageState {
    Eager(LoadedImage),
    Lazy(Arc<LazyImage>),
}

#[derive(Clone)]
pub(super) struct Image {
    state: ImageState,
    id: ModuleImageId,
    pub(super) code_keepers:
        Arc<std::sync::OnceLock<Vec<Arc<dyn crate::runtime_model::RuntimeModel>>>>,
}

impl Default for Image {
    fn default() -> Self {
        Self::new(None, None, None)
    }
}

pub(super) struct Deferred {
    pub(super) path: PathBuf,
}

impl Image {
    pub(super) fn new(
        info: Option<Arc<DebugInfo>>,
        identity: Option<Arc<Identity>>,
        deferred: Option<Arc<Deferred>>,
    ) -> Self {
        let id = info
            .as_ref()
            .map_or(ModuleImageId::new(u32::MAX), |info| info.image.id());
        Self {
            state: ImageState::Eager(LoadedImage::new(info, identity, deferred)),
            id,
            code_keepers: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub(super) fn lazy(path: PathBuf, id: ModuleImageId, search: DebugFileSearch) -> Self {
        Self {
            state: ImageState::Lazy(Arc::new(LazyImage {
                path,
                id,
                search,
                loaded: std::sync::OnceLock::new(),
                header_runtime: std::sync::OnceLock::new(),
            })),
            id,
            code_keepers: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub(super) const fn id(&self) -> ModuleImageId {
        self.id
    }

    pub(super) fn is_loaded(&self) -> bool {
        match &self.state {
            ImageState::Eager(_) => true,
            ImageState::Lazy(lazy) => lazy.loaded.get().is_some(),
        }
    }

    fn loaded_if_ready(&self) -> Option<&LoadedImage> {
        match &self.state {
            ImageState::Eager(loaded) => Some(loaded),
            ImageState::Lazy(lazy) => lazy.loaded.get(),
        }
    }

    fn loaded(&self) -> &LoadedImage {
        match &self.state {
            ImageState::Eager(loaded) => loaded,
            ImageState::Lazy(lazy) => lazy
                .loaded
                .get_or_init(|| live::load_file_image(&lazy.path, lazy.id, &lazy.search)),
        }
    }

    pub(super) fn info(&self) -> Option<&Arc<DebugInfo>> {
        self.loaded().info.as_ref()
    }

    pub(super) fn info_if_loaded(&self) -> Option<&Arc<DebugInfo>> {
        self.loaded_if_ready()
            .and_then(|loaded| loaded.info.as_ref())
    }

    pub(super) fn identity(&self) -> Option<&Arc<Identity>> {
        self.loaded().identity.as_ref()
    }

    pub(super) fn is_v8(&self) -> bool {
        self.loaded().v8
    }

    pub(super) fn is_v8_if_loaded(&self) -> bool {
        self.loaded_if_ready().is_some_and(|loaded| loaded.v8)
    }

    pub(super) fn header_runtime_flags(&self) -> (bool, bool) {
        match &self.state {
            ImageState::Eager(_) => (false, false),
            ImageState::Lazy(lazy) => *lazy
                .header_runtime
                .get_or_init(|| live::header_runtime_flags_of(&lazy.path)),
        }
    }

    pub(super) fn symbolize_address(
        &self,
        address: ImageAddress,
        search: &DebugFileSearch,
    ) -> Option<Vec<OwnedLine>> {
        let loaded = self.loaded();
        let info = loaded.info.as_deref()?;
        let (Some(deferred), Some(identity)) = (&loaded.deferred, &loaded.identity) else {
            return Some(symbolize_lines(&info.image, address));
        };

        if let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(&deferred.path)
            && len == identity.size
            && let Ok(symbolized) = crate::debug_info::symbolize_module_file(
                &deferred.path,
                &opened,
                len,
                identity.digest,
                &[address],
                Some(&info.image),
                search,
            )
            && let Some(lines) = symbolized.lines.get(&address)
            && !lines.is_empty()
        {
            return Some(lines.clone());
        }
        Some(symbolize_lines(&info.image, address))
    }
}

#[derive(Debug)]
pub(super) struct Identity {
    pub(super) build_id: Option<String>,
    pub(super) digest: [u8; 16],
    pub(super) size: u64,
}

impl Identity {
    pub(super) fn of(data: &[u8]) -> Self {
        let build_id = crate::debug_info::macho::parse_native_object(data)
            .ok()
            .and_then(|file| object::Object::build_id(&file).ok().flatten().map(hex));
        Self {
            build_id,
            digest: twox_hash::XxHash3_128::oneshot(data).to_le_bytes(),
            size: data.len() as u64,
        }
    }
}
