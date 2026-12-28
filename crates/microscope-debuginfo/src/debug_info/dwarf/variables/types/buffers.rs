//! Pooled `gimli::DebuggingInformationEntry` buffers and direct-child DIE cursor.

use super::attrs::malformed;
use super::{Arc, Reader};

#[derive(Default)]
pub(in crate::debug_info::dwarf::variables) struct DieBuffers<'data>(
    std::sync::Mutex<Vec<gimli::DebuggingInformationEntry<Reader<'data>>>>,
);

impl<'data> DieBuffers<'data> {
    pub(super) fn take(&self) -> gimli::DebuggingInformationEntry<Reader<'data>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(gimli::DebuggingInformationEntry::null)
    }

    pub(super) fn give_back(&self, entry: gimli::DebuggingInformationEntry<Reader<'data>>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
    }

    pub(super) fn read(
        &self,
        mut raw: gimli::EntriesRaw<'_, Reader<'data>>,
        offset: gimli::UnitOffset,
    ) -> gimli::Result<SpareEntry<'_, 'data>> {
        let mut spare = SpareEntry {
            entry: self.take(),
            buffers: self,
        };

        raw.read_entry(&mut spare.entry)?;
        if spare.entry.is_null() {
            return Err(gimli::Error::NoEntryAtGivenOffset(offset.0 as u64));
        }

        Ok(spare)
    }
}

pub(in crate::debug_info::dwarf::variables) struct SpareEntry<'a, 'data> {
    entry: gimli::DebuggingInformationEntry<Reader<'data>>,
    buffers: &'a DieBuffers<'data>,
}

impl<'data> std::ops::Deref for SpareEntry<'_, 'data> {
    type Target = gimli::DebuggingInformationEntry<Reader<'data>>;

    fn deref(&self) -> &Self::Target {
        &self.entry
    }
}

impl Drop for SpareEntry<'_, '_> {
    fn drop(&mut self) {
        let entry = std::mem::replace(&mut self.entry, gimli::DebuggingInformationEntry::null());
        self.buffers.give_back(entry);
    }
}

pub(in crate::debug_info::dwarf::variables) struct Children<'a, 'data> {
    raw: gimli::EntriesRaw<'a, Reader<'data>>,
    entry: gimli::DebuggingInformationEntry<Reader<'data>>,
    buffers: &'a DieBuffers<'data>,
    started: bool,
    done: bool,
}

impl<'a, 'data> Children<'a, 'data> {
    pub(super) fn new(
        raw: gimli::EntriesRaw<'a, Reader<'data>>,
        buffers: &'a DieBuffers<'data>,
    ) -> Self {
        Self {
            entry: buffers.take(),
            raw,
            buffers,
            started: false,
            done: false,
        }
    }

    pub(in crate::debug_info::dwarf::variables) fn next_child(
        &mut self,
    ) -> std::result::Result<Option<&gimli::DebuggingInformationEntry<Reader<'data>>>, Arc<str>>
    {
        if self.done {
            return Ok(None);
        }

        match self.advance() {
            Ok(true) => Ok(Some(&self.entry)),
            Ok(false) => {
                self.done = true;
                Ok(None)
            }
            Err(error) => {
                self.done = true;
                Err(malformed(error))
            }
        }
    }

    pub(super) fn advance(&mut self) -> gimli::Result<bool> {
        if !self.started {
            self.started = true;

            let Some(parent) = self.raw.read_abbreviation()? else {
                return Ok(false);
            };

            self.raw.skip_attributes(parent.attributes())?;
            if !parent.has_children() {
                return Ok(false);
            }
        }

        while !self.raw.is_empty() {
            if self.raw.next_depth() <= 1 {
                return self.raw.read_entry(&mut self.entry);
            }

            if let Some(abbreviation) = self.raw.read_abbreviation()? {
                self.raw.skip_attributes(abbreviation.attributes())?;
            }
        }

        Ok(false)
    }
}

impl Drop for Children<'_, '_> {
    fn drop(&mut self) {
        let entry = std::mem::replace(&mut self.entry, gimli::DebuggingInformationEntry::null());
        self.buffers.give_back(entry);
    }
}
