//! Indexed, read-only debug information for a single binary or shared library.
//!
//! [`seal`] packs raw [`ModuleMetadata`] into a flat cacheable `Image`, and
//! [`ModuleImage`] layers lazy secondary indices on top of it.

use std::collections::{BTreeMap, HashMap};

use rayon::slice::ParallelSliceMut as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::image::functions::{CodeInstance, Function, FunctionView};
use crate::image::lines::LineView;
use crate::image::symbols::{Symbol, SymbolView};
use microscope_core::type_identity::NameIndex as _;
use microscope_core::{Error, Result};

mod locations;

pub use locations::PackageInfo;

use super::{
    AddressRange, BreakpointEntry, CodeInstanceId, CodeInstanceInfo, CodeInstanceKind, CodeRole,
    FunctionId, FunctionInfo, GlobalVariableId, GlobalVariableInfo, GotSlot, ImageAddress,
    ImageAddressDescription, ImageLocation, InlineChain, InlineFrameLookup, LineEntry, LineNumber,
    ModuleImageId, SectionId, SectionInfo, SectionLocation, SourceFile, SourceFileId,
    SourceLanguage, SourceLocation, StatementRow, SymbolExtentProvenance, SymbolId, SymbolInfo,
    SymbolKind, SymbolLocation, SymbolTableSources, TargetDescription, TypeId, TypeInfo, TypeNode,
    TypeReference,
};

#[derive(Default)]
pub struct ModuleMetadata {
    pub functions: Vec<FunctionInfo>,
    pub code_instances: Vec<CodeInstanceInfo>,
    pub symbols: Vec<SymbolInfo>,
    pub symbol_sources: SymbolTableSources,

    pub got_slots: Vec<GotSlot>,
    pub types: Arc<[TypeNode]>,

    pub locations: crate::image::locations::LocationsBuilder,

    pub variables: crate::image::variables::Variables,

    pub calls: crate::image::calls::Calls,

    pub type_facts: crate::image::type_facts::TypeFacts,

    pub files: crate::image::lines::Files,

    pub lines: crate::image::lines::LineTables,

    pub unwind: Option<crate::image::unwind::Unwind>,
    pub sections: Vec<SectionInfo>,

    pub resumes: crate::image::resumes::Resumes,

    pub thread_local_storage: bool,

    pub declarations: crate::image::declarations::Declarations,

    pub packages: Vec<PackageInfo>,

    pub debug_file: Option<microscope_core::DebugFile>,

    pub debug_information: microscope_core::DebugInformation,

    pub locals_left_out: Option<Arc<str>>,

    pub embedded_views: Vec<u8>,

    pub extensions: Vec<(crate::extension::ExtensionTag, Vec<u8>)>,

    pub thread_locals: BTreeMap<Arc<str>, std::result::Result<ThreadLocal, Arc<str>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadLocal {
    Offset(i64),

    Slot(ImageAddress),

    Dynamic(u64),

    /// Mach-O `__DATA,__thread_vars` (`S_THREAD_LOCAL_VARIABLES`) 24-byte
    /// `tlv_descriptor` address (`{ thunk, key, offset }`).
    MachOTlv(ImageAddress),
}

struct TypeNames<'a>(&'a crate::image::types::TypeTable);

impl microscope_core::type_identity::NameIndex for TypeNames<'_> {
    fn image(&self) -> Option<ModuleImageId> {
        Some(self.0.image())
    }

    fn by_name(&self, name: &str) -> Vec<TypeId> {
        self.0.view().named(name).collect()
    }

    fn by_base(&self, base: &str) -> Vec<TypeId> {
        self.0.view().with_base(base).collect()
    }
}

#[derive(Debug)]
struct RangeIndexEntry<T> {
    start: u64,
    end: u64,
    prefix_max_end: u64,
    value: T,
}

/// Interval index for overlapping address ranges.
///
/// Entries are sorted by `start` and store a running `prefix_max_end`, so a
/// backward scan from the insertion point stops as soon as no earlier interval
/// can cover the queried address.
#[derive(Debug)]
struct RangeIndex<T> {
    entries: Arc<[RangeIndexEntry<T>]>,
}

impl<T: Copy + Ord> RangeIndex<T> {
    fn new(entries: impl IntoIterator<Item = (AddressRange<ImageAddress>, T)>) -> Self {
        let mut entries = entries
            .into_iter()
            .map(|(range, value)| RangeIndexEntry {
                start: range.start.get(),
                end: range.end.get(),
                prefix_max_end: 0,
                value,
            })
            .collect::<Vec<_>>();
        entries.sort_unstable_by_key(|entry| (entry.start, entry.end, entry.value));

        let mut prefix_max_end = 0;

        for entry in &mut entries {
            prefix_max_end = prefix_max_end.max(entry.end);
            entry.prefix_max_end = prefix_max_end;
        }

        Self {
            entries: entries.into(),
        }
    }

    fn containing(&self, address: ImageAddress) -> impl Iterator<Item = T> + '_ {
        let address = address.get();
        let mut index = self.entries.partition_point(|entry| entry.start <= address);

        std::iter::from_fn(move || {
            while index > 0 {
                index -= 1;
                let entry = self.entries.get(index)?;
                if entry.prefix_max_end <= address {
                    return None;
                }

                if address < entry.end {
                    return Some(entry.value);
                }
            }

            None
        })
    }
}

fn grouped_index<K: Ord, V: Ord>(
    entries: impl IntoIterator<Item = (K, V)>,
) -> BTreeMap<K, Arc<[V]>> {
    let mut entries = entries.into_iter().collect::<Vec<_>>();
    entries.sort_unstable();
    entries.dedup_by(|later, earlier| (*later).cmp(earlier).is_eq());
    let mut grouped = Vec::new();
    let mut entries = entries.into_iter().peekable();

    while let Some((key, value)) = entries.next() {
        let mut values = vec![value];
        while let Some((_, value)) = entries.next_if(|(next, _)| next.cmp(&key).is_eq()) {
            values.push(value);
        }

        grouped.push((key, Arc::from(values)));
    }

    grouped.into_iter().collect()
}

fn global_selectors(image: &ModuleImage) -> Vec<(Arc<str>, GlobalVariableId)> {
    let mut selectors = Vec::new();
    for global in image.globals() {
        selectors.push((Arc::clone(&global.name), global.id));
        selectors.push((Arc::clone(&global.qualified_name), global.id));
        if let Some(linkage_name) = &global.linkage_name {
            selectors.push((Arc::clone(linkage_name), global.id));
        }

        if let Some(declaration) = &global.declaration
            && let Some(source) = image.source_file(declaration.file)
        {
            let path = source.path.to_string_lossy();
            selectors.push((
                format!("{path}::{}", global.qualified_name).into(),
                global.id,
            ));
            if let Some(file_name) = source.path.file_name() {
                let file_name = file_name.to_string_lossy();
                selectors.push((
                    format!("{file_name}::{}", global.qualified_name).into(),
                    global.id,
                ));
            }
        }
    }

    selectors
}

fn function_starts(symbols: &[SymbolInfo]) -> Vec<ImageAddress> {
    let mut starts = symbols
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Function && symbol.extent.is_some())
        .map(|symbol| symbol.address)
        .collect::<Vec<_>>();
    starts.sort_unstable();
    starts.dedup();
    starts
}

fn source_files(tables: &crate::image::Image) -> Arc<[SourceFile]> {
    let paths = crate::image::Paths(tables.bytes(crate::image::TableKind::Paths));
    tables
        .table::<crate::image::lines::FileRecord>()
        .iter()
        .zip(0u32..)
        .map(|(file, index)| SourceFile {
            id: SourceFileId::new(index),
            path: Arc::new(
                paths
                    .get(crate::image::PathId(file.path.get()))
                    .to_path_buf(),
            ),
        })
        .collect()
}

pub type SealError = Box<dyn std::error::Error + Send + Sync>;

const SMALL_SEAL_SYMBOLS: usize = 4_096;

pub fn seal(
    target: TargetDescription,
    address_range: AddressRange<ImageAddress>,
    mut metadata: ModuleMetadata,
) -> std::result::Result<crate::image::Image, SealError> {
    validate_dense_ids(&metadata);
    microscope_infra::count!("types", metadata.types.len());
    let phase = microscope_infra::span!("image.seal");
    let small = metadata.functions.is_empty()
        && metadata.types.is_empty()
        && metadata.variables.objects.is_empty()
        && metadata.variables.functions.is_empty()
        && metadata.symbols.len() < SMALL_SEAL_SYMBOLS;
    let work = || {
        metadata.lines.clip_at(&function_starts(&metadata.symbols));
        seal_image(target, address_range, metadata)
    };
    let tables = if small {
        microscope_infra::pool::install_small(work)??
    } else {
        microscope_infra::pool::install(work)??
    };
    drop(phase);
    microscope_infra::count!("image_bytes", tables.as_bytes().len());

    Ok(tables)
}

const DROP_QUEUE_CAPACITY: usize = 64;

fn drop_queue() -> Option<&'static std::sync::mpsc::SyncSender<Box<dyn Send>>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<Box<dyn Send>>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn Send>>(DROP_QUEUE_CAPACITY);
            std::thread::Builder::new()
                .name("microscope-drop-worker".to_owned())
                .spawn(move || {
                    while let Ok(item) = rx.recv() {
                        drop(item);
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Offloads dropping large temporary structures to a single bounded background worker.
///
/// Prevents big binary unloads from stalling the caller while ensuring heavy
/// image churn never spawns unbounded OS threads. Falls back to dropping
/// synchronously on the calling thread when the queue is full or unavailable.
pub fn free<T: Send + 'static>(sealed: T, records: usize) {
    if records > 1_000
        && let Some(queue) = drop_queue()
    {
        // `TrySendError` owns the boxed value, so discarding it drops `sealed`
        // synchronously on the calling thread when the queue is full.
        let _ = queue.try_send(Box::new(sealed));
    }
}

fn seal_image(
    target: TargetDescription,
    address_range: AddressRange<ImageAddress>,
    mut metadata: ModuleMetadata,
) -> std::result::Result<crate::image::Image, SealError> {
    let variables = std::mem::take(&mut metadata.variables);
    let types = std::mem::take(&mut metadata.types);
    let functions = std::mem::take(&mut metadata.functions);
    let code_instances = std::mem::take(&mut metadata.code_instances);
    let metadata = &metadata;

    let mut builder = crate::image::Builder::new(target);
    let mut strings = crate::image::StringsBuilder::default();
    let (code, encoded) = rayon::join(
        || encode_without_strings(target, metadata, &code_instances),
        || {
            let (classes, before) = rayon::join(
                || {
                    let _phase = microscope_infra::span!("image.type_classes");
                    type_classes(&types)
                },
                || {
                    encode_strings_before_types(
                        &mut builder,
                        &mut strings,
                        address_range,
                        metadata,
                        variables,
                    )
                },
            );

            before?;
            let phase = microscope_infra::span!("image.encode_types");
            crate::image::types::add_to(
                &mut builder,
                &mut strings,
                &crate::image::types::Types {
                    nodes: &types,
                    classes: &classes?,
                },
            )?;
            drop(phase);
            let records = types.len();
            free(types, records);
            crate::image::packages::add_to(
                &mut builder,
                &mut strings,
                metadata
                    .packages
                    .iter()
                    .map(|package| (&*package.path, &*package.name)),
                &locations::packaged_names(&functions, &metadata.packages),
            )?;
            crate::image::functions::add_functions_to(
                &mut builder,
                &mut strings,
                &functions,
                &code_instances,
            )?;
            let records = functions.len();
            free(functions, records);

            if let Some(unwind) = &metadata.unwind {
                crate::image::unwind::add_to(&mut builder, &mut strings, unwind)?;
            }

            crate::image::extensions::add_to(&mut builder, &metadata.extensions)?;
            Ok::<_, SealError>(())
        },
    );

    encoded?;
    builder.absorb(code?);
    let records = code_instances.len();
    free(code_instances, records);

    builder
        .bytes(
            crate::image::TableKind::EmbeddedViews,
            metadata.embedded_views.clone(),
        )
        .bytes(crate::image::TableKind::Strings, strings.into_bytes());

    builder
        .seal(crate::image::Limits::default())
        .map_err(SealError::from)
}

fn encode_without_strings<'a>(
    target: TargetDescription,
    metadata: &'a ModuleMetadata,
    code_instances: &[CodeInstanceInfo],
) -> std::result::Result<crate::image::Builder<'a>, SealError> {
    let _phase = microscope_infra::span!("image.encode_without_strings");
    let mut builder = crate::image::Builder::new(target);
    let mut paths = crate::image::PathsBuilder::default();
    metadata.lines.add_to(&mut builder);
    metadata
        .files
        .add_to(&mut builder, &mut paths)
        .ok_or("a source path holds a NUL, or the paths do not fit")?;
    metadata.locations.add_to(&mut builder)?;
    crate::image::functions::add_code_to(
        &mut builder,
        &crate::image::functions::Code {
            instances: code_instances,
            prologue_ends: &metadata.lines.prologue_ends(),
            instruction_starts: &instruction_starts(metadata, code_instances),
        },
    )?;

    builder.bytes(crate::image::TableKind::Paths, paths.into_bytes());
    Ok(builder)
}

fn encode_strings_before_types<'a>(
    builder: &mut crate::image::Builder<'a>,
    strings: &mut crate::image::StringsBuilder,
    address_range: AddressRange<ImageAddress>,
    metadata: &'a ModuleMetadata,
    variables: crate::image::variables::Variables,
) -> std::result::Result<(), SealError> {
    crate::image::symbols::add_to(
        builder,
        strings,
        &metadata.symbols,
        &metadata.sections,
        &metadata.got_slots,
    )?;
    crate::image::facts::add_to(
        builder,
        strings,
        &crate::image::facts::Facts {
            address_range,
            symbol_sources: &metadata.symbol_sources,
            thread_local_storage: metadata.thread_local_storage,
            thread_locals: &metadata.thread_locals,
            debug_file: metadata.debug_file.as_ref(),
            debug_information: &metadata.debug_information,
            locals_left_out: metadata.locals_left_out.as_deref(),
        },
    )?;
    let phase = microscope_infra::span!("image.encode_variables");
    crate::image::variables::add_to(builder, strings, variables)?;
    drop(phase);
    crate::image::calls::add_to(builder, strings, &metadata.calls)?;
    crate::image::type_facts::add_to(builder, strings, &metadata.type_facts)?;
    crate::image::resumes::add_to(builder, strings, &metadata.resumes)?;
    crate::image::declarations::add_to(builder, strings, &metadata.declarations)
        .map_err(SealError::from)
}

fn type_classes(types: &[TypeNode]) -> std::result::Result<Vec<u32>, SealError> {
    let keys = microscope_core::type_identity::canonical_keys(types.len(), |index| {
        match types.get(index)? {
            TypeNode::Resolved(info) => Some(info),
            TypeNode::Malformed { .. } => None,
        }
    });

    u32::try_from(keys.len()).map_err(|_| crate::image::types::TooMany)?;
    let mut classes = foldhash::HashMap::default();
    let mut next = 0_u32;

    Ok(keys
        .iter()
        .map(|key| {
            *classes.entry(&**key).or_insert_with(|| {
                next += 1;
                next - 1
            })
        })
        .collect())
}

fn validate_dense_ids(metadata: &ModuleMetadata) {
    for (index, function) in metadata.functions.iter().enumerate() {
        assert_eq!(
            function.id.index(),
            index,
            "function IDs are dense and ordered"
        );
    }

    for (index, instance) in metadata.code_instances.iter().enumerate() {
        assert_eq!(
            instance.id.index(),
            index,
            "code instance IDs are dense and ordered"
        );
    }

    for (index, symbol) in metadata.symbols.iter().enumerate() {
        assert_eq!(symbol.id.index(), index, "symbol IDs are dense and ordered");
        if let Some(extent) = symbol.extent {
            assert!(
                (matches!(
                    symbol.kind,
                    SymbolKind::Function | SymbolKind::IndirectFunction
                ) || (symbol.kind == SymbolKind::Unknown
                    && (symbol.binding != microscope_core::SymbolBinding::Local
                        || symbol.role == microscope_core::CodeRole::Outermost)))
                    && extent.range.start == symbol.address
                    && extent.range.start < extent.range.end,
                "symbol extents are non-empty code ranges beginning at the symbol"
            );
        }

        if let Some(storage) = symbol.storage {
            assert!(
                symbol.kind == SymbolKind::Data
                    && symbol.extent.is_none()
                    && storage.start == symbol.address
                    && storage.start <= storage.end,
                "symbol storage is a data range beginning at the symbol"
            );
        }
    }

    for (index, section) in metadata.sections.iter().enumerate() {
        assert_eq!(
            section.id.index(),
            index,
            "section IDs are dense and ordered"
        );
        assert!(
            section.range.start < section.range.end,
            "sections are non-empty"
        );
    }

    for (index, node) in metadata.types.iter().enumerate() {
        assert_eq!(
            node.reference().id.get() as usize,
            index,
            "type IDs are dense and ordered"
        );
    }
}

mod queries;
#[cfg(test)]
mod tests;

use queries::instruction_starts;
pub use queries::{Binding, ModuleImage, SharedCodeAlias};
