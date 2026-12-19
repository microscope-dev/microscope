use crate::arch::{FloatingRegisters, Registers};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use object::Object as _;
use tokio::sync::mpsc;

use super::elf::{
    AT_ENTRY, AT_PHDR, CoreDump, CoreError, CoreMemory, CoreMemoryError, CoreSignal, CoreThread,
    FileBacking, ImageEvidence, ImageMappings, ImageVerification, SavedHeader, elf_build_id,
    image_mappings, is_elf, recorded_build_id, saved_header, verify_image,
};
use super::files::{ModuleFile, ModuleLocator, hex, open_explicit};
use super::vdso::{AT_SYSINFO_EHDR, VDSO_NAME, read_memory_image};
use crate::backend::{ControllerChannels, ControllerMessage, EventSender, FileIdentity};
use crate::control::code_copies::{self, CopyTables, observe_code_copies_in, stored_code_in};
use crate::control::modules::{loader_link_maps, locate_tls_modules_in};
use crate::control::{BreakpointSite, LinuxError, MainProgram, RuntimeModule, backend_error};
use crate::inspect::holdings::HoldingNumbers;
use crate::inspect::memory::MemoryAccessError;
use crate::inspect::presentation::Views;
use crate::inspect::runtimes::RuntimeCache;
use crate::inspect::{
    NEVER_INTERRUPTED, ProcessView, PublicStop, TargetView, ThreadSet, allocate_stop_id,
    selected_frame,
};
use crate::protocol::{
    ConfigRequest, CoreDumpInfo, CoreDumpOptions, CoreModule, CoreModuleState, DebuggerEvent,
    ExceptionInfo, InferiorState, ModuleIdentity, ProcessId, Request, StateSnapshot, StopReason,
    ThreadSnapshot, ThreadState as ObservableThreadState,
};
use crate::target::signals::{self, Signal, SignalPolicies};
use crate::target::tls::{self, CLibrary, ProcessServices, TlsModule};
use crate::target::traits::{AnonymousCode, TargetRead};
use crate::{
    Error, ImageAddress, LoadBias, LoadedModule, LoadedModuleRecord, ModuleId, ModuleImage,
    ModuleImageId, Result, ThreadId as Pid, VirtualAddress,
};

const POST_MORTEM_THREAD_NAME: &str = "microscope-core";

pub(super) struct CoreTarget {
    memory: CoreMemory,

    symbol_modules: Vec<SymbolModule>,
    thread_id_descriptor: OnceLock<Option<u64>>,
}

struct SymbolModule {
    recorded_path: PathBuf,
    load_bias: LoadBias,
    image: Arc<ModuleImage>,
}

impl ProcessServices for CoreTarget {
    fn read(&self, address: u64, output: &mut [u8]) -> bool {
        self.memory.read(address, output).is_ok()
    }

    fn registers(&self, thread: crate::ThreadId) -> Option<Registers> {
        self.thread(thread).ok().map(|thread| thread.registers)
    }

    fn lookup_symbol(&self, object: Option<&str>, symbol: &str) -> Option<u64> {
        let mut fallback = None;

        for module in &self.symbol_modules {
            let Some(found) = module
                .image
                .symbols()
                .find(|candidate| candidate.name() == symbol)
            else {
                continue;
            };

            let Some(address) = module
                .load_bias
                .load(found.address())
                .map(VirtualAddress::get)
            else {
                continue;
            };

            let preferred = object.is_some_and(|object| {
                module
                    .recorded_path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(object))
            });
            if preferred {
                return Some(address);
            }

            fallback.get_or_insert(address);
        }

        fallback
    }
}

impl CoreTarget {
    fn thread(&self, pid: Pid) -> Result<&CoreThread> {
        self.memory
            .core()
            .thread(pid.get())
            .ok_or_else(|| backend_error(LinuxError::UnknownCoreThread(pid.get())))
    }
}

pub(crate) fn read_word(
    memory: &CoreMemory,
    address: u64,
) -> std::result::Result<u64, MemoryAccessError> {
    let mut bytes = [0; 8];

    match memory.read(address, &mut bytes) {
        Ok(()) => Ok(u64::from_le_bytes(bytes)),
        Err(CoreMemoryError::Unavailable) => {
            let mut readable = 0;
            for byte in &mut bytes {
                let Some(current) = address.checked_add(readable as u64) else {
                    break;
                };

                match memory.read(current, std::slice::from_mut(byte)) {
                    Ok(()) => readable += 1,
                    Err(CoreMemoryError::Unavailable) => break,
                    Err(CoreMemoryError::Io(error)) => {
                        return Err(MemoryAccessError::Fatal(error.into()));
                    }
                }
            }

            for byte in bytes.iter_mut().skip(readable) {
                *byte = 0;
            }

            if readable == 0 {
                Err(MemoryAccessError::Inaccessible)
            } else {
                Err(MemoryAccessError::Partial {
                    word: u64::from_le_bytes(bytes),
                    readable,
                })
            }
        }
        Err(CoreMemoryError::Io(error)) => Err(MemoryAccessError::Fatal(error.into())),
    }
}

impl TargetRead for CoreTarget {
    fn target(&self) -> crate::TargetDescription {
        self.memory.core().target()
    }

    fn target_thread_id(
        &self,
        _process: ProcessId,
        thread: Pid,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        let found = self.thread(thread).ok()?;
        if self.memory.core().is_macho() {
            return crate::runtime_model::TargetThreadId::new(found.tid);
        }

        let descriptor = self.thread_id_descriptor.get_or_init(|| {
            let mut descriptors = self
                .symbol_modules
                .iter()
                .flat_map(|module| {
                    module.image.symbols().filter_map(|symbol| {
                        (symbol.name() == "_thread_db_pthread_tid")
                            .then(|| module.load_bias.load(symbol.address()))
                            .flatten()
                            .map(VirtualAddress::get)
                    })
                })
                .collect::<BTreeSet<_>>();

            (descriptors.len() == 1)
                .then(|| descriptors.pop_first())
                .flatten()
        });

        tls::target_thread_id(self, thread, (*descriptor)?)
    }

    fn read_word(&self, pid: Pid, address: u64) -> Result<u64> {
        self.read_memory_word(pid, address)
            .map_err(|error| match error {
                MemoryAccessError::Fatal(error) => error,
                MemoryAccessError::Inaccessible | MemoryAccessError::Partial { .. } => {
                    backend_error(LinuxError::MemoryInaccessible {
                        address: VirtualAddress::new(address),
                    })
                }
            })
    }

    fn memory_written(&self, address: u64) -> bool {
        self.memory.core().written(address)
    }

    fn auxv(&self, _pid: Pid) -> Option<Vec<(u64, u64)>> {
        (!self.memory.core().is_macho()).then(|| self.memory.core().auxv().to_vec())
    }

    fn read_block(&self, _pid: Pid, address: u64, size: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; size];
        self.memory
            .read(address, &mut bytes)
            .is_ok()
            .then_some(bytes)
    }

    fn read_memory_word(
        &self,
        _pid: Pid,
        address: u64,
    ) -> std::result::Result<u64, MemoryAccessError> {
        read_word(&self.memory, address)
    }

    fn registers(&self, pid: Pid) -> Result<Registers> {
        Ok(self.thread(pid)?.registers)
    }

    fn floating_registers(&self, pid: Pid) -> Result<FloatingRegisters> {
        let thread = self.thread(pid)?;
        thread
            .xstate
            .clone()
            .or_else(|| thread.fxsave.as_deref().map(FloatingRegisters::from_fxsave))
            .ok_or_else(|| backend_error(LinuxError::CoreFloatingRegistersUnsaved(pid.get())))
    }

    fn tls_address(
        &self,
        thread: Pid,
        module: TlsModule,
        offset: u64,
    ) -> std::result::Result<VirtualAddress, Arc<str>> {
        tls::tls_address(self, thread, module, offset)
    }
}

pub struct PostMortemSession {
    pub image: Arc<ModuleImage>,
    pub info: Arc<CoreDumpInfo>,
    pub controller: JoinHandle<()>,
}

impl From<CoreError> for Error {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::Io(error) => Self::Io(error),
            CoreError::Invalid(message) => Self::InvalidCoreDump(message),
        }
    }
}

pub(super) struct PlacedFile {
    pub(super) path: PathBuf,
    pub(super) data: Arc<[u8]>,
    pub(super) inode: u64,

    pub(super) image: ImageMappings,
    pub(super) load_bias: LoadBias,

    pub(super) read_only: Vec<Range<u64>>,
}

pub(super) struct ImageFile {
    pub(super) path: PathBuf,
    pub(super) data: Arc<[u8]>,
    pub(super) inode: u64,
    pub(super) image: ImageMappings,
    pub(super) load_bias: LoadBias,
    pub(super) identity: ModuleIdentity,
    pub(super) read_only: Vec<Range<u64>>,
}

impl PlacedFile {
    pub(super) fn with_identity(self, identity: ModuleIdentity) -> ImageFile {
        ImageFile {
            path: self.path,
            data: self.data,
            inode: self.inode,
            image: self.image,
            load_bias: self.load_bias,
            identity,
            read_only: self.read_only,
        }
    }
}

#[derive(Debug)]
pub(super) enum Rejection<T> {
    Unplaced(String),

    Mismatch(T, String),

    Unverifiable(T),
}

impl<T> Rejection<T> {
    const fn usability(&self) -> u8 {
        match self {
            Self::Unplaced(_) => 0,
            Self::Mismatch(..) => 1,
            Self::Unverifiable(_) => 2,
        }
    }
}

#[derive(Debug)]
pub(super) struct Rejected<T> {
    pub(super) path: PathBuf,
    pub(super) rejection: Rejection<T>,
}

pub(super) fn choose_unproven<T>(
    rejected: Vec<Rejected<T>>,
    allow: bool,
) -> Result<Option<(T, ModuleIdentity)>> {
    let Some(best) = rejected
        .into_iter()
        .rev()
        .max_by_key(|candidate| candidate.rejection.usability())
    else {
        return Ok(None);
    };

    let path = best.path;

    match (best.rejection, allow) {
        (Rejection::Unverifiable(file), true) => Ok(Some((file, ModuleIdentity::Unverified))),
        (Rejection::Mismatch(file, detail), true) => Ok(Some((
            file,
            ModuleIdentity::Mismatched {
                detail: detail.into(),
            },
        ))),
        (Rejection::Unverifiable(_), false) => Err(Error::CoreModuleUnverified { path }),
        (Rejection::Mismatch(_, detail) | Rejection::Unplaced(detail), false) => {
            Err(Error::CoreModuleMismatch { path, detail })
        }

        (Rejection::Unplaced(detail), true) => Err(Error::CoreModuleUnplaceable { path, detail }),
    }
}

enum Examined {
    Proven(ImageFile),
    Rejected(Rejected<PlacedFile>),
}

fn examine(
    core: &CoreDump,
    image: &ImageMappings,
    file: ModuleFile,
    entry: Option<u64>,
) -> Result<Examined> {
    let ModuleFile {
        path, data, inode, ..
    } = file;
    let data: Arc<[u8]> = data.into();
    let (image, load_bias, mut evidence, read_only) = match verify_image(core, image, &data)? {
        ImageVerification::Placed {
            image,
            load_bias,
            evidence,
            read_only,
        } => (image, load_bias, evidence, read_only),
        ImageVerification::Unplaced(detail) => {
            return Ok(Examined::Rejected(Rejected {
                path,
                rejection: Rejection::Unplaced(detail),
            }));
        }
    };

    if let Some(recorded) = entry
        && !matches!(evidence, ImageEvidence::Mismatch(_))
    {
        let declared = object::File::parse(data.as_ref()).map_or(0, |object| object.entry());
        if load_bias
            .load(ImageAddress::new(declared))
            .map(VirtualAddress::get)
            != Some(recorded)
        {
            evidence = ImageEvidence::Mismatch(format!(
                "the recorded entry point {recorded:#x} differs from the file's"
            ));
        }
    }

    let placed = PlacedFile {
        path: path.clone(),
        data,
        inode,
        image,
        load_bias,
        read_only,
    };

    let rejected = |rejection| Ok(Examined::Rejected(Rejected { path, rejection }));

    match evidence {
        ImageEvidence::BuildId => Ok(Examined::Proven(
            placed.with_identity(ModuleIdentity::BuildId),
        )),
        ImageEvidence::SavedContent { compared } => Ok(Examined::Proven(placed.with_identity(
            ModuleIdentity::SavedContent {
                compared_bytes: compared,
            },
        ))),
        ImageEvidence::Mismatch(detail) => rejected(Rejection::Mismatch(placed, detail)),
        ImageEvidence::Unverifiable => rejected(Rejection::Unverifiable(placed)),
    }
}

fn resolve_image(
    core: &CoreDump,
    image: &ImageMappings,
    candidates: impl Iterator<Item = Result<ModuleFile>>,
    elf_only: bool,
    entry: Option<u64>,
    allow: bool,
) -> Result<Option<ImageFile>> {
    let mut examined = BTreeSet::new();
    let mut rejected = Vec::new();

    for candidate in candidates {
        let candidate = candidate?;

        if (elf_only && !is_elf(&candidate.data)) || !examined.insert(candidate.path.clone()) {
            continue;
        }

        let searched = candidate.searched;
        match examine(core, image, candidate, entry)? {
            Examined::Proven(file) => return Ok(Some(file)),
            Examined::Rejected(candidate) if allow || !searched => rejected.push(candidate),
            Examined::Rejected(_) => {}
        }
    }

    Ok(choose_unproven(rejected, allow)?.map(|(file, identity)| file.with_identity(identity)))
}

pub(super) fn candidates<'a>(
    locator: &'a ModuleLocator,
    recorded: &'a Path,
    build_id: Option<&'a [u8]>,
) -> impl Iterator<Item = Result<ModuleFile>> + 'a {
    locator.named(recorded).chain(
        build_id
            .into_iter()
            .flat_map(|build_id| locator.with_build_id(build_id)),
    )
}

pub(super) struct LibraryImage {
    pub(super) image: ImageMappings,
    pub(super) file: ImageFile,
    pub(super) loaded: LoadedModule,
    pub(super) debug: crate::debug_info::DebugInfo,
}

pub(super) struct MemoryModule {
    pub(super) recorded_path: PathBuf,
    pub(super) loaded: LoadedModule,
    pub(super) debug: crate::debug_info::DebugInfo,
}

pub(super) struct ResolvedModules {
    pub(super) main_image: ImageMappings,
    pub(super) main_file: ImageFile,
    pub(super) main_debug: crate::debug_info::DebugInfo,
    pub(super) libraries: Vec<LibraryImage>,
    pub(super) memory_modules: Vec<MemoryModule>,
    pub(super) modules: Vec<CoreModule>,
}

impl ResolvedModules {
    fn backings(&self) -> Vec<FileBacking> {
        let mut backings = Vec::new();
        if self.main_file.identity.is_verified() {
            backings.extend(FileBacking::for_image(
                &self.main_image,
                &self.main_file.data,
                &self.main_file.read_only,
            ));
        }

        for library in self
            .libraries
            .iter()
            .filter(|library| library.file.identity.is_verified())
        {
            backings.extend(FileBacking::for_image(
                &library.image,
                &library.file.data,
                &library.file.read_only,
            ));
        }

        backings
    }
}

pub(super) fn core_module(
    image: &ImageMappings,
    build_id: Option<Vec<u8>>,
    state: CoreModuleState,
) -> CoreModule {
    CoreModule {
        recorded_path: Arc::new(image.path.clone()),
        start: VirtualAddress::new(image.start()),
        build_id: build_id.map(Into::into),
        state,
    }
}

pub(super) fn loaded_state(loaded: LoadedModule, file: &ImageFile) -> CoreModuleState {
    CoreModuleState::Loaded {
        module: LoadedModuleRecord {
            module: loaded,
            path: Arc::new(file.path.clone()),
        },
        identity: file.identity.clone(),
    }
}

struct MainImage {
    image: ImageMappings,
    build_id: Option<Vec<u8>>,
    file: ImageFile,
}

fn resolve_executable(
    core: &CoreDump,
    images: &[ImageMappings],
    locator: &ModuleLocator,
    options: &CoreDumpOptions,
) -> Result<MainImage> {
    let program_headers = core.auxv_value(AT_PHDR).ok_or_else(|| {
        Error::CoreExecutableUnavailable(
            "the dump records no program-header address in its auxiliary vector".to_owned(),
        )
    })?;
    let image = images
        .iter()
        .find(|image| image.contains(program_headers))
        .ok_or_else(|| {
            Error::CoreExecutableUnavailable(
                "no recorded file mapping contains the program headers".to_owned(),
            )
        })?
        .clone();

    let build_id = recorded_build_id(core, &image)?;
    let entry = core.auxv_value(AT_ENTRY);
    let allow = options.allow_module_mismatch;

    let file = match &options.executable {
        Some(path) => resolve_image(
            core,
            &image,
            std::iter::once(open_explicit(path)),
            false,
            entry,
            allow,
        )?,
        None => resolve_image(
            core,
            &image,
            candidates(locator, &image.path, build_id.as_deref()),
            false,
            entry,
            allow,
        )?,
    }
    .ok_or_else(|| {
        let recorded = build_id
            .as_deref()
            .map(|build_id| format!(" (build-id {})", hex(build_id)))
            .unwrap_or_default();
        Error::CoreExecutableUnavailable(format!(
            "{}{recorded} {}; supply the executable explicitly",
            image.path.display(),
            locator.absence()
        ))
    })?;

    Ok(MainImage {
        image: file.image.clone(),
        build_id,
        file,
    })
}

fn resolve_modules(core: &CoreDump, options: &CoreDumpOptions) -> Result<ResolvedModules> {
    if core.is_macho() {
        return super::macho::resolve_macho_modules(core, options);
    }

    let locator = ModuleLocator::new(options.sysroot.as_deref(), &options.module_paths)?;
    let images = image_mappings(&core.files);
    let MainImage {
        image: main_image,
        build_id: main_build_id,
        file: main_file,
    } = resolve_executable(core, &images, &locator, options)?;

    let mut debug_files = options.debug_files.clone();
    if let Some(sysroot) = &options.sysroot {
        debug_files.directories.push(sysroot.join("usr/lib/debug"));
    }

    let search = crate::runtime_extensions::with_default_extensions(
        crate::debug_info::DebugFileSearch::new(&debug_files),
    );
    let main_debug =
        crate::debug_info::load_program_static(&main_file.path, &main_file.data, &search)?;
    crate::debug_info::check_architecture_for(
        main_debug.image.target(),
        core.target().architecture,
    )?;
    let main_loaded = LoadedModule::main(main_debug.image.id(), main_file.load_bias);

    let mut modules = vec![core_module(
        &main_image,
        main_build_id,
        loaded_state(main_loaded, &main_file),
    )];
    let mut libraries = Vec::new();

    for image in &images {
        let placed = std::iter::once(&main_image)
            .chain(
                libraries
                    .iter()
                    .map(|library: &LibraryImage| &library.image),
            )
            .any(|whole| whole.path == image.path && whole.contains(image.start()));
        if placed {
            continue;
        }

        let elf_only = match saved_header(core, image)? {
            SavedHeader::Elf => false,
            SavedHeader::Data => continue,
            SavedHeader::Unsaved => true,
        };

        let build_id = recorded_build_id(core, image)?;
        let found = resolve_image(
            core,
            image,
            candidates(&locator, &image.path, build_id.as_deref()),
            elf_only,
            None,
            options.allow_module_mismatch,
        )?;
        let Some(file) = found else {
            if !elf_only {
                modules.push(core_module(image, build_id, CoreModuleState::Missing));
            }

            continue;
        };

        let number = u32::try_from(libraries.len() + 1)
            .map_err(|_| backend_error(LinuxError::ModuleIdExhausted))?;
        let image_id = ModuleImageId::new(number);
        let debug =
            crate::debug_info::load_module_bytes(&file.path, &file.data, image_id, &search)?;
        let loaded = LoadedModule {
            id: ModuleId::new(number),
            image: image_id,
            load_bias: file.load_bias,
            window: None,
        };

        modules.push(core_module(image, build_id, loaded_state(loaded, &file)));
        libraries.push(LibraryImage {
            image: file.image.clone(),
            file,
            loaded,
            debug,
        });
    }

    let number = u32::try_from(libraries.len() + 1)
        .map_err(|_| backend_error(LinuxError::ModuleIdExhausted))?;
    let memory_modules = resolve_vdso(core, number)?
        .and_then(|(module, vdso)| {
            modules.push(module);
            vdso
        })
        .into_iter()
        .collect();

    Ok(ResolvedModules {
        main_image,
        main_file,
        main_debug,
        libraries,
        memory_modules,
        modules,
    })
}

fn resolve_vdso(
    core: &CoreDump,
    number: u32,
) -> Result<Option<(CoreModule, Option<MemoryModule>)>> {
    let Some(start) = core.auxv_value(AT_SYSINFO_EHDR).filter(|&start| start != 0) else {
        return Ok(None);
    };

    let mut failure = None;
    let read = read_memory_image(start, u64::MAX, |address, buffer| {
        match core.read_saved(address, buffer) {
            Ok(()) => true,
            Err(CoreMemoryError::Unavailable) => false,
            Err(CoreMemoryError::Io(error)) => {
                failure = Some(error);
                false
            }
        }
    });

    if let Some(error) = failure {
        return Err(error.into());
    }

    let path = Arc::new(PathBuf::from(VDSO_NAME));
    let recorded = |build_id: Option<&[u8]>, state| CoreModule {
        recorded_path: Arc::clone(&path),
        start: VirtualAddress::new(start),
        build_id: build_id.map(Into::into),
        state,
    };

    #[cfg(debug_assertions)]
    if let Err(error) = &read {
        record!("the dumped vDSO at {start:#x} is unusable: {error}");
    }

    let Ok(image) = read else {
        return Ok(Some((recorded(None, CoreModuleState::Missing), None)));
    };

    let build_id = elf_build_id(image.data.as_slice());
    let image_id = ModuleImageId::new(number);
    let Ok(debug) = crate::debug_info::load_module_bytes(
        Path::new(VDSO_NAME),
        &image.data,
        image_id,
        &crate::runtime_extensions::default_debug_file_search(),
    ) else {
        return Ok(Some((recorded(build_id, CoreModuleState::Missing), None)));
    };

    let loaded = LoadedModule {
        id: ModuleId::new(number),
        image: image_id,
        load_bias: image.load_bias,
        window: None,
    };

    let state = CoreModuleState::Loaded {
        module: LoadedModuleRecord {
            module: loaded,
            path: Arc::clone(&path),
        },
        identity: ModuleIdentity::DumpedMemory,
    };

    Ok(Some((
        recorded(build_id, state),
        Some(MemoryModule {
            recorded_path: PathBuf::from(VDSO_NAME),
            loaded,
            debug,
        }),
    )))
}

pub fn open_core(
    options: &CoreDumpOptions,
    channels: ControllerChannels,
) -> Result<PostMortemSession> {
    let phase = crate::span!("core open");
    let core = CoreDump::open(&options.core)?;
    let core_path = options.core.canonicalize()?;
    let resolved = resolve_modules(&core, options)?;
    drop(phase);
    let backings = resolved.backings();
    let resolved_main_path = resolved.main_image.path.clone();
    let ResolvedModules {
        main_file,
        main_debug,
        libraries,
        memory_modules,
        modules,
        ..
    } = resolved;

    let process = core.process.clone();
    let first_thread = core
        .threads
        .first()
        .ok_or_else(|| Error::InvalidCoreDump("the core dump has no threads".to_owned()))?;
    let exception = core_exception(first_thread, core.target().os);
    let info = Arc::new(CoreDumpInfo {
        path: Arc::new(core_path),
        process_id: ProcessId::new(u64::from(process.pid)),
        process_name: process.name.clone(),
        arguments: process.arguments.clone(),
        exception: exception.clone(),
        modules: modules.into(),
    });
    let symbol_modules = build_symbol_modules(
        resolved_main_path,
        main_file.load_bias,
        &main_debug.image,
        &libraries,
        &memory_modules,
    );
    let loaded = libraries
        .into_iter()
        .map(|library| (library.loaded, library.debug))
        .chain(
            memory_modules
                .into_iter()
                .map(|module| (module.loaded, module.debug)),
        )
        .collect::<Vec<_>>();
    let target = CoreTarget {
        memory: CoreMemory::new(Arc::new(core), backings),
        symbol_modules,
        thread_id_descriptor: OnceLock::new(),
    };

    let image = Arc::clone(&main_debug.image);
    let main_loaded = LoadedModule::main(image.id(), main_file.load_bias);
    let main_program = build_main_program(main_loaded.id, main_file, &main_debug);
    let (ready_sender, ready) = std::sync::mpsc::sync_channel(1);
    let controller = thread::Builder::new()
        .name(POST_MORTEM_THREAD_NAME.into())
        .spawn(move || {
            record!("started for {}", main_program.executable.display());
            let driver = PostMortemDriver::open(
                target,
                process.pid,
                main_program,
                main_loaded,
                loaded,
                &StopReason::CoreDump { exception },
                channels,
            );
            match driver {
                Ok(driver) => {
                    let _ = ready_sender.send(Ok(()));
                    driver.run();
                }
                Err(error) => {
                    #[cfg(debug_assertions)]
                    record!("cannot open the core dump: {error}");
                    let _ = ready_sender.send(Err(error));
                }
            }
            record!("exited");
        })?;

    match ready.recv() {
        Ok(Ok(())) => Ok(PostMortemSession {
            image,
            info,
            controller,
        }),
        Ok(Err(error)) => {
            let _ = controller.join();
            Err(error)
        }
        Err(_) => {
            let _ = controller.join();
            Err(Error::BackendThreadPanicked)
        }
    }
}

fn build_symbol_modules(
    resolved_main_path: PathBuf,
    main_load_bias: LoadBias,
    main_image: &Arc<ModuleImage>,
    libraries: &[LibraryImage],
    memory_modules: &[MemoryModule],
) -> Vec<SymbolModule> {
    std::iter::once(SymbolModule {
        recorded_path: resolved_main_path,
        load_bias: main_load_bias,
        image: Arc::clone(main_image),
    })
    .chain(libraries.iter().map(|library| SymbolModule {
        recorded_path: library.image.path.clone(),
        load_bias: library.loaded.load_bias,
        image: Arc::clone(&library.debug.image),
    }))
    .chain(memory_modules.iter().map(|module| SymbolModule {
        recorded_path: module.recorded_path.clone(),
        load_bias: module.loaded.load_bias,
        image: Arc::clone(&module.debug.image),
    }))
    .collect()
}

fn build_main_program(
    id: ModuleId,
    main_file: ImageFile,
    main_debug: &crate::debug_info::DebugInfo,
) -> MainProgram {
    MainProgram {
        id,
        variables: Arc::clone(&main_debug.variables),
        executable: Arc::new(main_file.path),
        identity: FileIdentity {
            inode: main_file.inode,
        },
        c_library: CLibrary::of_executable(&main_file.data),
        image: Arc::clone(&main_debug.image),
        unwind: Arc::clone(&main_debug.unwind),
    }
}

static EMPTY_BREAKPOINTS: BTreeMap<VirtualAddress, BreakpointSite> = BTreeMap::new();

struct CoreThreadState {
    reason: Option<StopReason>,
}

impl ThreadSet for BTreeMap<Pid, CoreThreadState> {
    fn contains(&self, pid: Pid) -> bool {
        self.contains_key(&pid)
    }

    fn is_stopped(&self, pid: Pid) -> bool {
        self.contains_key(&pid)
    }

    fn reason(&self, pid: Pid) -> Option<&StopReason> {
        self.get(&pid).and_then(|thread| thread.reason.as_ref())
    }

    fn stack_start(&self, _pid: Pid) -> Option<u64> {
        None
    }

    fn pids(&self) -> Vec<Pid> {
        self.keys().copied().collect()
    }

    fn live_pids(&self) -> BTreeSet<Pid> {
        self.keys().copied().collect()
    }

    fn stopped_pids(&self) -> Vec<Pid> {
        self.keys().copied().collect()
    }
}

/// Standalone post-mortem session driver backed directly by [`TargetView`] over
/// [`CoreTarget`], without any live `Controller`, `Inferior`, `Session`, or trap state.
struct PostMortemDriver {
    target: CoreTarget,
    tgid: ProcessId,
    main_thread: Pid,
    main: MainProgram,
    loaded_module: LoadedModule,
    modules: BTreeMap<ModuleId, RuntimeModule>,
    code_copies: BTreeMap<(u64, u64), code_copies::Copy>,
    next_module_id: u32,
    next_image_id: u32,
    threads: BTreeMap<Pid, CoreThreadState>,
    stop: PublicStop,
    holdings: RefCell<HoldingNumbers>,
    views: Views,
    runtime_models: RuntimeCache,
    signals: SignalPolicies,
    exception_stops: crate::ExceptionStops,
    exec_stops: bool,
    step_into_runtime: bool,
    step_skips: crate::StepSkips,
    revision: u64,
    messages: mpsc::Receiver<ControllerMessage>,
    events: EventSender,
}

impl PostMortemDriver {
    fn open(
        target: CoreTarget,
        process: u32,
        main: MainProgram,
        main_loaded: LoadedModule,
        extra_modules: Vec<(LoadedModule, crate::debug_info::DebugInfo)>,
        reason: &StopReason,
        channels: ControllerChannels,
    ) -> Result<Self> {
        let tgid = ProcessId::new(u64::from(process));
        let thread_pids = target
            .memory
            .core()
            .threads
            .iter()
            .map(|thread| Ok(Pid::new(thread.tid)))
            .collect::<Result<Vec<_>>>()?;
        let selected = *thread_pids
            .first()
            .ok_or_else(|| Error::InvalidCoreDump("the core dump has no threads".to_owned()))?;

        let link_maps = if target.memory.core().is_macho() {
            Vec::new()
        } else {
            loader_link_maps(&target, selected, &main.image, main_loaded).unwrap_or_default()
        };

        let mut modules = BTreeMap::from([(
            main_loaded.id,
            RuntimeModule {
                loaded: main_loaded,
                image: Arc::clone(&main.image),
                unwind: Arc::clone(&main.unwind),
                variables: Arc::clone(&main.variables),
                tls: None,
            },
        )]);

        for (loaded, debug) in extra_modules {
            modules.insert(
                loaded.id,
                RuntimeModule {
                    loaded,
                    image: debug.image,
                    unwind: debug.unwind,
                    variables: debug.variables,
                    tls: None,
                },
            );
        }

        locate_tls_modules_in(main.c_library, main.id, &mut modules, &link_maps);
        let next_module_id = u32::try_from(modules.len())
            .map_err(|_| backend_error(LinuxError::ModuleIdExhausted))?;
        let next_image_id = next_module_id;

        let threads = thread_pids
            .into_iter()
            .map(|pid| {
                (
                    pid,
                    CoreThreadState {
                        reason: (pid == selected).then(|| reason.clone()),
                    },
                )
            })
            .collect();
        let stop = PublicStop::new(
            allocate_stop_id()?,
            selected,
            reason.clone(),
            BTreeMap::new(),
        );

        let target_os = main.image.target().os;
        let mut driver = Self {
            target,
            tgid,
            main_thread: selected,
            main,
            loaded_module: main_loaded,
            modules,
            code_copies: BTreeMap::new(),
            next_module_id,
            next_image_id,
            threads,
            stop,
            holdings: RefCell::default(),
            views: Views::default(),
            runtime_models: RefCell::default(),
            signals: SignalPolicies::for_os(target_os),
            exception_stops: crate::ExceptionStops::default(),
            exec_stops: false,
            step_into_runtime: false,
            step_skips: crate::StepSkips::default(),
            revision: 0,
            messages: channels.receiver,
            events: channels.events,
        };

        driver.observe_code_copies(selected);
        let presentation = crate::inspect::frames::presentation_for_thread(
            &driver.target_view(),
            selected,
            Some(reason),
        )?;
        driver.stop.presentations.insert(selected, presentation);
        driver.bump_revision();
        Ok(driver)
    }

    fn observe_code_copies(&mut self, selected: Pid) {
        let anonymous: Vec<_> = self
            .target
            .memory
            .core()
            .anonymous_code()
            .into_iter()
            .map(|(range, writable)| AnonymousCode { range, writable })
            .collect();
        // Cores usually omit file-backed code, so a copy of a file's code is
        // readable, and so provable, only where a verified file backs it.
        let file_code = self.target.memory.backed_files();
        let stored = {
            let view = self.target_view();
            let process = self.process_view();
            stored_code_in(&view, &process, selected)
        };
        let (added, _) = observe_code_copies_in(
            &self.target,
            selected,
            &EMPTY_BREAKPOINTS,
            &mut CopyTables {
                modules: &mut self.modules,
                code_copies: &mut self.code_copies,
                next_module_id: &mut self.next_module_id,
                next_image_id: &mut self.next_image_id,
            },
            &stored,
            &anonymous,
            &file_code,
            |_| Some(()),
        );
        for module in added {
            self.modules.insert(module.loaded.id, module);
        }
    }

    fn process_view(&self) -> ProcessView<'_> {
        ProcessView {
            tgid: self.tgid,
            main_thread: self.main_thread,
            loaded_module: self.loaded_module,
            unfollowed_exec: None,
            stop: Some(&self.stop),
            threads: &self.threads,
            breakpoints: &EMPTY_BREAKPOINTS,
            user_breakpoints: &[],
            holdings: &self.holdings,
            inspectors: None,
            entered_new_task: false,
        }
    }

    fn target_view(&self) -> TargetView<'_, CoreTarget> {
        TargetView {
            ptrace: &self.target,
            main: &self.main,
            modules: &self.modules,
            code_copies: &self.code_copies,
            views: &self.views,
            runtime_models: &self.runtime_models,
            signals: &self.signals,
            revision: self.revision,
            process: Some(self.process_view()),
            interrupt: &NEVER_INTERRUPTED,
        }
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        let _ = self.events.send(DebuggerEvent::StateChanged {
            revision: self.revision,
        });
    }

    fn snapshot(&self) -> StateSnapshot {
        let view = self.target_view();
        let process = self.process_view();
        let threads = self
            .threads
            .iter()
            .map(|(&pid, thread)| ThreadSnapshot {
                id: pid,
                name: self.target.thread(pid).ok().and_then(|t| t.name.clone()),
                activity: crate::inspect::runtimes::thread_activity(&view, &process, pid),
                labels: crate::inspect::runtimes::thread_labels(&view, &process, pid),
                state: ObservableThreadState::Stopped {
                    reason: thread.reason.clone(),
                },
            })
            .collect::<Vec<_>>()
            .into();

        StateSnapshot {
            revision: self.revision,
            inferior: InferiorState::Stopped {
                process_id: self.tgid,
                stop_id: self.stop.id,
                thread_id: self.stop.triggering_thread,
                reason: self.stop.reason.clone(),
            },
            stop_id: Some(self.stop.id),
            selected: Some(self.stop.selected),
            selected_frame: Some(selected_frame(&self.stop)),
            threads,
            presentation: self
                .stop
                .selected_thread
                .and_then(|pid| self.stop.presentations.get(&pid))
                .cloned(),
            breakpoints: Arc::from([]),
            watchpoints: Arc::from([]),
            catchpoints: Arc::from([]),
        }
    }

    fn handle_config(&mut self, config: ConfigRequest) {
        match config {
            ConfigRequest::SetViews { views, reply } => {
                self.views.replace(views);
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::EnableViews { enabled, reply } => {
                self.views.enabled = enabled;
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::SetStepIntoRuntime { enter, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.step_into_runtime, enter)));
            }
            ConfigRequest::SetStepSkips { skips, reply } => {
                self.step_skips = skips;
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::SelectContext {
                stop_id,
                context,
                reply,
            } => {
                let result = crate::inspect::frames::resolve_select_context(
                    &self.target_view(),
                    stop_id,
                    context,
                );
                let result = result.map(|(thread, presentation)| {
                    if let (Some(pid), Some(presentation)) = (thread, presentation) {
                        self.stop.presentations.insert(pid, presentation);
                    }
                    self.stop.selected = context;
                    self.stop.selected_thread = thread;
                    self.bump_revision();
                });
                let _ = reply.send(result);
            }
            ConfigRequest::SelectFrame {
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = crate::inspect::frames::resolve_select_frame(
                    &self.target_view(),
                    stop_id,
                    context,
                    frame,
                );
                let result = result.inspect(|_| {
                    self.stop.selected_frames.insert(context, frame);
                    self.bump_revision();
                });
                let _ = reply.send(result);
            }
            ConfigRequest::SetSignalPolicy {
                signal,
                policy,
                reply,
            } => {
                let _ = reply.send(match Signal::from_code_for(self.signals.os(), signal) {
                    Some(signal) => Ok(self.signals.set(signal, policy)),
                    None => Err(Error::UnknownSignal(signal)),
                });
            }
            ConfigRequest::SetExceptionStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.exception_stops, stops)));
            }
            ConfigRequest::SetExecStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.exec_stops, stops)));
            }
        }
    }

    fn handle_request(&mut self, request: Request) -> bool {
        record!("request {}", request.describe());
        match request {
            Request::Shutdown { reply } => {
                let _ = reply.send(Ok(()));
                return false;
            }
            Request::Control(control) => control.reject_post_mortem(),
            Request::Snapshot { reply } => {
                let _ = reply.send(Ok(self.snapshot()));
            }
            Request::SessionConfig(config) => self.handle_config(config),
            Request::Inspect(inspect) => {
                let _ = self.target_view().handle_inspect_request(inspect);
            }
        }
        true
    }

    fn run(mut self) {
        while let Some(message) = self.messages.blocking_recv() {
            let ControllerMessage::Request(request) = message else {
                continue;
            };

            if !self.handle_request(request) {
                return;
            }
        }
    }
}

fn core_exception(thread: &CoreThread, os: crate::TargetOs) -> Option<ExceptionInfo> {
    let signal = thread.signal.unwrap_or_else(|| CoreSignal {
        number: i32::from(thread.current_signal),
        code: 0,
        fault_address: None,
        sender: None,
    });
    let number = u64::try_from(signal.number)
        .ok()
        .filter(|number| *number != 0)?;
    let name = Signal::new_for(os, signal.number).map_or_else(
        || format!("signal {}", signal.number),
        |signal| signal.name_for(os),
    );

    if thread.signal.is_none() {
        return Some(ExceptionInfo::new(number, name));
    }

    Some(ExceptionInfo::new(
        number,
        signals::describe_for(
            os,
            &name,
            signal.number,
            signal.code,
            signal.fault_address,
            signal.sender,
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unproven_candidates_follow_the_identity_policy_in_order_of_usability() {
        let candidate = |path: &str, rejection| Rejected {
            path: PathBuf::from(path),
            rejection,
        };

        let unplaced = || Rejection::Unplaced("unplaced".to_owned());
        let mismatch = |file| Rejection::Mismatch(file, format!("{file} differs"));
        let mixed = || {
            vec![
                candidate("/a", unplaced()),
                candidate("/b", mismatch("b")),
                candidate("/c", Rejection::Unverifiable("c")),
                candidate("/d", Rejection::Unverifiable("d")),
            ]
        };

        let mismatched = || {
            vec![
                candidate("/a", unplaced()),
                candidate("/b", mismatch("b")),
                candidate("/c", mismatch("c")),
            ]
        };

        let only_unplaced = || vec![candidate("/a", unplaced())];

        assert!(matches!(choose_unproven::<()>(Vec::new(), false), Ok(None)));
        assert!(matches!(choose_unproven::<()>(Vec::new(), true), Ok(None)));

        assert!(matches!(
            choose_unproven(mixed(), true),
            Ok(Some(("c", ModuleIdentity::Unverified)))
        ));
        assert!(matches!(
            choose_unproven(mismatched(), true),
            Ok(Some(("b", ModuleIdentity::Mismatched { detail }))) if &*detail == "b differs"
        ));
        assert!(matches!(
            choose_unproven(only_unplaced(), true),
            Err(Error::CoreModuleUnplaceable { path, .. }) if path == Path::new("/a")
        ));

        assert!(matches!(
            choose_unproven(mixed(), false),
            Err(Error::CoreModuleUnverified { path }) if path == Path::new("/c")
        ));
        assert!(matches!(
            choose_unproven(mismatched(), false),
            Err(Error::CoreModuleMismatch { path, detail })
                if path == Path::new("/b") && detail == "b differs"
        ));
        assert!(matches!(
            choose_unproven(only_unplaced(), false),
            Err(Error::CoreModuleMismatch { path, detail })
                if path == Path::new("/a") && detail == "unplaced"
        ));
    }

    #[test]
    fn post_mortem_rejects_launch_by_exec() {
        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        crate::protocol::ControlRequest::LaunchByExec {
            process_id: crate::ProcessId::new(1),
            stop_at_entry: false,
            release: Box::new(|| {}),
            reply,
        }
        .reject_post_mortem();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Err(Error::PostMortemTarget))
        ));
    }

    #[test]
    fn elf_core_architecture_check_is_independent_of_host_arch() {
        assert!(
            crate::debug_info::check_architecture_for(
                crate::TargetDescription::X86_64,
                crate::Architecture::X86_64,
            )
            .is_ok()
        );
        assert!(
            crate::debug_info::check_architecture_for(
                crate::TargetDescription::AARCH64_MACOS,
                crate::Architecture::X86_64,
            )
            .is_err()
        );
    }
}
