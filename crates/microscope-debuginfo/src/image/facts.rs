//! Per-binary diagnostic facts (symbol sources, DWARF status, debug file, TLS).
//!
//! Stored inside the image so consumers can report why debug info is absent or
//! incomplete without re-opening the underlying binary.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, TableKind};
use crate::model::ThreadLocal;
use microscope_core::{
    AddressRange, DebugFile, DebugInformation, EmbeddedSymbolTable, ImageAddress,
    SymbolTableSources,
};

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct FactsBlob {
    pub address_start: u64,
    pub address_end: u64,
    pub static_table: bool,
    pub dynamic_table: bool,
    pub embedded_table: EmbeddedTableState,
    pub runtime_table: EmbeddedTableState,
    pub thread_local_storage: bool,
    pub debug_file: DebugFileState,
    pub dwarf: DwarfState,
    pub locals_left_out: Option<u32>,
    pub thread_locals: Vec<ThreadLocalEntry>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub(super) enum EmbeddedTableState {
    #[default]
    Absent,
    Loaded,
    Unusable(u32),
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub(super) enum DebugFileState {
    #[default]
    None,
    Used,
    Unusable(u32),
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub(super) enum DwarfState {
    #[default]
    Absent,
    Loaded,
    Incomplete(u32),
    Unusable(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ThreadLocalEntry {
    pub name: u32,
    pub place: ThreadLocalPlace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum ThreadLocalPlace {
    Offset(i64),
    Slot(u64),
    Dynamic(u64),
    MachOTlv(u64),
    Unknown(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the image's facts do not fit an image")]
pub struct TooLarge;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the image was built with another separate debug file")]
pub struct Unbound;

#[derive(Debug)]
pub struct Facts<'a> {
    pub address_range: AddressRange<ImageAddress>,
    pub symbol_sources: &'a SymbolTableSources,
    pub thread_local_storage: bool,
    pub thread_locals: &'a BTreeMap<Arc<str>, Result<ThreadLocal, Arc<str>>>,

    pub debug_file: Option<&'a DebugFile>,
    pub debug_information: &'a DebugInformation,
    pub locals_left_out: Option<&'a str>,
}

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    facts: &Facts<'_>,
) -> Result<(), TooLarge> {
    let mut push = |text: &str| strings.push(text).map(|id| id.0).ok_or(TooLarge);

    let debug_file = match facts.debug_file {
        None => DebugFileState::None,
        Some(DebugFile::Used(_)) => DebugFileState::Used,
        Some(DebugFile::Unusable { reason, .. }) => DebugFileState::Unusable(push(reason)?),
    };

    let dwarf = match facts.debug_information {
        DebugInformation::Absent => DwarfState::Absent,
        DebugInformation::Loaded => DwarfState::Loaded,
        DebugInformation::Incomplete { reason } => DwarfState::Incomplete(push(reason)?),
        DebugInformation::Unusable { reason } => DwarfState::Unusable(push(reason)?),
    };

    let locals_left_out = facts.locals_left_out.map(&mut push).transpose()?;
    let mut encode_table = |table: &EmbeddedSymbolTable| -> Result<EmbeddedTableState, TooLarge> {
        Ok(match table {
            EmbeddedSymbolTable::Absent => EmbeddedTableState::Absent,
            EmbeddedSymbolTable::Loaded => EmbeddedTableState::Loaded,
            EmbeddedSymbolTable::Unusable { reason } => EmbeddedTableState::Unusable(push(reason)?),
        })
    };

    let sources = facts.symbol_sources;
    let embedded_table = encode_table(&sources.embedded_table)?;
    let runtime_table = encode_table(&sources.runtime_function_table)?;

    let thread_locals = facts
        .thread_locals
        .iter()
        .map(|(name, place)| {
            let place = match place {
                Ok(ThreadLocal::Offset(offset)) => ThreadLocalPlace::Offset(*offset),
                Ok(ThreadLocal::Slot(address)) => ThreadLocalPlace::Slot(address.get()),
                Ok(ThreadLocal::Dynamic(offset)) => ThreadLocalPlace::Dynamic(*offset),
                Ok(ThreadLocal::MachOTlv(address)) => ThreadLocalPlace::MachOTlv(address.get()),
                Err(reason) => ThreadLocalPlace::Unknown(push(reason)?),
            };
            Ok(ThreadLocalEntry {
                name: push(name)?,
                place,
            })
        })
        .collect::<Result<Vec<_>, TooLarge>>()?;

    builder
        .rkyv(
            TableKind::Facts,
            &FactsBlob {
                address_start: facts.address_range.start.get(),
                address_end: facts.address_range.end.get(),
                static_table: sources.static_table,
                dynamic_table: sources.dynamic_table,
                embedded_table,
                runtime_table,
                thread_local_storage: facts.thread_local_storage,
                debug_file,
                dwarf,
                locals_left_out,
                thread_locals,
            },
        )
        .map_err(|_| TooLarge)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct FactsView<'a> {
    strings: Strings<'a>,
    data: &'a FactsBlob,
}

impl<'a> FactsView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .facts
            .get_or_init(|| image.decode_rkyv(TableKind::Facts).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub const fn address_range(self) -> AddressRange<ImageAddress> {
        AddressRange {
            start: ImageAddress::new(self.data.address_start),
            end: ImageAddress::new(self.data.address_end),
        }
    }

    #[must_use]
    pub fn symbol_sources(self) -> SymbolTableSources {
        let decode = |state| match state {
            EmbeddedTableState::Absent => EmbeddedSymbolTable::Absent,
            EmbeddedTableState::Loaded => EmbeddedSymbolTable::Loaded,
            EmbeddedTableState::Unusable(reason) => EmbeddedSymbolTable::Unusable {
                reason: self.strings.get(StrId(reason)).into(),
            },
        };

        SymbolTableSources {
            static_table: self.data.static_table,
            dynamic_table: self.data.dynamic_table,
            embedded_table: decode(self.data.embedded_table),
            runtime_function_table: decode(self.data.runtime_table),
        }
    }

    /// Rebinds the cached debug-file status to a caller-supplied host path.
    ///
    /// Images intentionally omit the separate debug file's filesystem path so
    /// caches stay relocatable; returns [`Unbound`] if presence disagrees.
    pub fn debug_file(self, path: Option<Arc<PathBuf>>) -> Result<Option<DebugFile>, Unbound> {
        match (self.data.debug_file, path) {
            (DebugFileState::None, None) => Ok(None),
            (DebugFileState::Used, Some(path)) => Ok(Some(DebugFile::Used(path))),
            (DebugFileState::Unusable(reason), Some(path)) => Ok(Some(DebugFile::Unusable {
                path,
                reason: self.strings.get(StrId(reason)).into(),
            })),
            _ => Err(Unbound),
        }
    }

    #[must_use]
    pub fn debug_information(self) -> DebugInformation {
        match self.data.dwarf {
            DwarfState::Absent => DebugInformation::Absent,
            DwarfState::Loaded => DebugInformation::Loaded,
            DwarfState::Incomplete(reason) => DebugInformation::Incomplete {
                reason: self.strings.get(StrId(reason)).into(),
            },
            DwarfState::Unusable(reason) => DebugInformation::Unusable {
                reason: self.strings.get(StrId(reason)).into(),
            },
        }
    }

    #[must_use]
    pub fn locals_left_out(self) -> Option<Arc<str>> {
        self.data
            .locals_left_out
            .map(|reason| self.strings.get(StrId(reason)).into())
    }

    #[must_use]
    pub const fn thread_local_storage(self) -> bool {
        self.data.thread_local_storage
    }

    #[must_use]
    pub fn thread_locals(
        self,
    ) -> impl ExactSizeIterator<Item = (&'a str, Result<ThreadLocal, Arc<str>>)> + 'a {
        self.data.thread_locals.iter().map(move |record| {
            (
                self.strings.get(StrId(record.name)),
                self.place(record.place),
            )
        })
    }

    #[must_use]
    pub fn thread_local(self, name: &str) -> Option<Result<ThreadLocal, Arc<str>>> {
        let index = self
            .data
            .thread_locals
            .binary_search_by(|record| self.strings.bytes(StrId(record.name)).cmp(name.as_bytes()))
            .ok()?;
        Some(self.place(self.data.thread_locals.get(index)?.place))
    }

    fn place(self, place: ThreadLocalPlace) -> Result<ThreadLocal, Arc<str>> {
        match place {
            ThreadLocalPlace::Offset(offset) => Ok(ThreadLocal::Offset(offset)),
            ThreadLocalPlace::Slot(address) => Ok(ThreadLocal::Slot(ImageAddress::new(address))),
            ThreadLocalPlace::Dynamic(offset) => Ok(ThreadLocal::Dynamic(offset)),
            ThreadLocalPlace::MachOTlv(address) => {
                Ok(ThreadLocal::MachOTlv(ImageAddress::new(address)))
            }
            ThreadLocalPlace::Unknown(reason) => Err(self.strings.get(StrId(reason)).into()),
        }
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<FactsBlob>(TableKind::Facts)? else {
        return Ok(());
    };
    let strings = image.strings();

    let valid_table = |state: &ArchivedEmbeddedTableState| match state {
        ArchivedEmbeddedTableState::Absent | ArchivedEmbeddedTableState::Loaded => true,
        ArchivedEmbeddedTableState::Unusable(reason) => strings.contains(StrId(reason.to_native())),
    };
    let valid_debug_file = match &blob.debug_file {
        ArchivedDebugFileState::None | ArchivedDebugFileState::Used => true,
        ArchivedDebugFileState::Unusable(reason) => strings.contains(StrId(reason.to_native())),
    };
    let valid_dwarf = match &blob.dwarf {
        ArchivedDwarfState::Absent | ArchivedDwarfState::Loaded => true,
        ArchivedDwarfState::Incomplete(reason) | ArchivedDwarfState::Unusable(reason) => {
            strings.contains(StrId(reason.to_native()))
        }
    };
    let valid_locals = blob
        .locals_left_out
        .as_ref()
        .is_none_or(|reason| strings.contains(StrId(reason.to_native())));

    if !valid_table(&blob.embedded_table)
        || !valid_table(&blob.runtime_table)
        || !valid_debug_file
        || !valid_dwarf
        || !valid_locals
        || blob.address_start.to_native() > blob.address_end.to_native()
    {
        return Err("the image's facts are malformed".into());
    }

    if !blob.thread_locals.iter().all(|record| {
        strings.contains(StrId(record.name.to_native()))
            && match &record.place {
                ArchivedThreadLocalPlace::Offset(_)
                | ArchivedThreadLocalPlace::Slot(_)
                | ArchivedThreadLocalPlace::Dynamic(_)
                | ArchivedThreadLocalPlace::MachOTlv(_) => true,
                ArchivedThreadLocalPlace::Unknown(reason) => {
                    strings.contains(StrId(reason.to_native()))
                }
            }
    }) || !blob.thread_locals.is_sorted_by(|earlier, later| {
        strings.bytes(StrId(earlier.name.to_native()))
            < strings.bytes(StrId(later.name.to_native()))
    }) {
        return Err("a thread-local variable is malformed or out of order".into());
    }

    Ok(())
}
