use std::sync::Arc;

use super::{Image, Mapped};
use crate::process_atlas::image_map::ProcessImageMap;

pub(super) type ModuleIndex = crate::process_atlas::image_map::ModuleIndex<Mapped>;

#[derive(Debug, Default, Clone)]
pub(super) struct Mappings(ProcessImageMap<Mapped>);

impl std::ops::Deref for Mappings {
    type Target = [Mapped];

    fn deref(&self) -> &[Mapped] {
        &self.0
    }
}

impl Mappings {
    pub(super) fn edit(&mut self) -> &mut Vec<Mapped> {
        self.0.edit()
    }

    pub(super) fn uncover(&mut self, start: u64, end: u64) {
        self.0.uncover(start, end);
    }

    pub(super) fn piece_at(&self, address: u64) -> Option<&Mapped> {
        self.0.piece_at(address)
    }

    pub(super) fn index(&mut self, images: &[Image]) -> Arc<ModuleIndex> {
        let index = self.0.index(|piece| {
            let info = images.get(piece.image)?.info.as_ref()?;
            Some((Arc::clone(&info.image), Arc::clone(&info.unwind)))
        });
        debug_assert!(index.is_disjoint(), "pieces overlap: {:?}", &*self.0);
        index
    }
}
