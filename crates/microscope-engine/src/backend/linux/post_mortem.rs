use crate::backend::linux::Registers;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use nix::sys::signal::Signal as NixSignal;
use nix::unistd::Pid;
use object::Object as _;

use super::core_dump::{
    AT_ENTRY, AT_PHDR, CoreDump, CoreError, CoreMemory, CoreMemoryError, CoreSignal, CoreThread,
    FileBacking, ImageEvidence, ImageMappings, ImageVerification, SavedHeader, elf_build_id,
    image_mappings, is_elf, recorded_build_id, saved_header, verify_image,
};

use super::core_files::{ModuleFile, ModuleLocator, hex, open_explicit};
use super::session::Session;
use super::tls::{self, ProcessServices, TlsModule};
use super::vdso::{AT_SYSINFO_EHDR, VDSO_NAME, read_memory_image};
use super::{
    Controller, ControllerChannels, ExpectedStop, FileIdentity, FloatingRegisters, Inferior,
    InferiorOrigin, InspectionOps, LinuxError, MemoryAccessError, NativeThreadState, PublicStop,
    Reply, RuntimeModule, SessionLease, TraceThread, allocate_stop_id, backend_error,
    loader_link_maps,
};

use crate::backend::ControllerMessage;
use crate::protocol::{
    CoreDumpInfo, CoreDumpOptions, CoreModule, CoreModuleState, ExceptionInfo, ModuleIdentity,
    ProcessId, Request, StopReason,
};

use crate::{
    Error, ImageAddress, LoadBias, LoadedModule, LoadedModuleRecord, ModuleId, ModuleImage,
    ModuleImageId, Result, VirtualAddress,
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

    fn registers(&self, lwp: Pid) -> Option<Registers> {
        self.thread(lwp).ok().map(|thread| thread.registers)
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
        u32::try_from(pid.as_raw())
            .ok()
            .and_then(|tid| self.memory.core().thread(tid))
            .ok_or_else(|| backend_error(LinuxError::UnknownCoreThread(pid.as_raw())))
    }
}

pub(super) fn read_word(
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

impl InspectionOps for CoreTarget {
    fn target_thread_id(
        &self,
        _process: Pid,
        thread: Pid,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        self.thread(thread).ok()?;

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
        Some(self.memory.core().auxv().to_vec())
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
            .ok_or_else(|| backend_error(LinuxError::CoreFloatingRegistersUnsaved(pid.as_raw())))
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

struct PlacedFile {
    path: PathBuf,
    data: Arc<[u8]>,
    inode: u64,

    image: ImageMappings,
    load_bias: LoadBias,

    read_only: Vec<Range<u64>>,
}

fn dump_executable(file: ImageFile) -> crate::backend::Executable {
    let path = Arc::new(file.path);
    crate::backend::ExecutableSource {
        display_path: Arc::clone(&path),
        launch_path: path,
        identity: FileIdentity { inode: file.inode },
        data: file.data,
        process_start_time: None,
        debug_files: crate::debug_info::DebugFileSearch::default(),
    }
    .described()
}

struct ImageFile {
    path: PathBuf,
    data: Arc<[u8]>,
    inode: u64,
    image: ImageMappings,
    load_bias: LoadBias,
    identity: ModuleIdentity,
    read_only: Vec<Range<u64>>,
}

impl PlacedFile {
    fn with_identity(self, identity: ModuleIdentity) -> ImageFile {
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
enum Rejection<T> {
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
struct Rejected<T> {
    path: PathBuf,
    rejection: Rejection<T>,
}

fn choose_unproven<T>(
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

fn candidates<'a>(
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

struct LibraryImage {
    image: ImageMappings,
    file: ImageFile,
    loaded: LoadedModule,
    debug: crate::debug_info::DebugInfo,
}

struct MemoryModule {
    loaded: LoadedModule,
    debug: crate::debug_info::DebugInfo,
}

struct ResolvedModules {
    main_image: ImageMappings,
    main_file: ImageFile,
    main_debug: crate::debug_info::DebugInfo,
    libraries: Vec<LibraryImage>,
    vdso: Option<MemoryModule>,
    modules: Vec<CoreModule>,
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

fn core_module(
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

fn loaded_state(loaded: LoadedModule, file: &ImageFile) -> CoreModuleState {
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

    let search = crate::debug_info::DebugFileSearch::new(&debug_files);
    let main_debug = crate::debug_info::load_program(&main_file.path, &main_file.data, &search)?;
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
    let vdso = resolve_vdso(core, number)?.and_then(|(module, vdso)| {
        modules.push(module);
        vdso
    });

    Ok(ResolvedModules {
        main_image,
        main_file,
        main_debug,
        libraries,
        vdso,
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
        &crate::debug_info::DebugFileSearch::default(),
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
        Some(MemoryModule { loaded, debug }),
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
        vdso,
        modules,
        ..
    } = resolved;

    let process = core.process.clone();
    let first_thread = core
        .threads
        .first()
        .ok_or_else(|| Error::InvalidCoreDump("the core dump has no threads".to_owned()))?;
    let exception = core_exception(first_thread);
    let info = Arc::new(CoreDumpInfo {
        path: Arc::new(core_path),
        process_id: ProcessId::new(u64::from(process.pid)),
        process_name: process.name.clone(),
        arguments: process.arguments.clone(),
        exception: exception.clone(),
        modules: modules.into(),
    });
    let symbol_modules = std::iter::once(SymbolModule {
        recorded_path: resolved_main_path,
        load_bias: main_file.load_bias,
        image: Arc::clone(&main_debug.image),
    })
    .chain(libraries.iter().map(|library| SymbolModule {
        recorded_path: library.image.path.clone(),
        load_bias: library.loaded.load_bias,
        image: Arc::clone(&library.debug.image),
    }))
    .collect();
    let loaded = libraries
        .into_iter()
        .map(|library| (library.loaded, library.debug))
        .chain(vdso.map(|vdso| (vdso.loaded, vdso.debug)))
        .collect::<Vec<_>>();
    let target = CoreTarget {
        memory: CoreMemory::new(Arc::new(core), backings),
        symbol_modules,
        thread_id_descriptor: OnceLock::new(),
    };

    let image = Arc::clone(&main_debug.image);
    let main_image = Arc::clone(&image);
    let main_loaded = LoadedModule::main(image.id(), main_file.load_bias);
    let executable = dump_executable(main_file);
    let (ready_sender, ready) = std::sync::mpsc::sync_channel(1);
    let controller = thread::Builder::new()
        .name(POST_MORTEM_THREAD_NAME.into())
        .spawn(move || {
            record!("started for {}", executable.display_path.display());
            let mut controller = Controller::new(
                SessionLease::detached(),
                executable,
                main_debug,
                channels,
                tokio::sync::watch::Sender::new(main_image),
                target,
            );

            let initialized = controller.initialize_post_mortem(
                process.pid,
                main_loaded,
                loaded,
                &StopReason::CoreDump { exception },
            );

            #[cfg(debug_assertions)]
            if let Err(error) = &initialized {
                record!("cannot open the core dump: {error}");
            }

            let failed = initialized.is_err();
            let _ = ready_sender.send(initialized);
            if !failed {
                controller.run_post_mortem();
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

impl Controller<CoreTarget> {
    fn initialize_post_mortem(
        &mut self,
        process: u32,
        main: LoadedModule,
        modules: Vec<(LoadedModule, crate::debug_info::DebugInfo)>,
        reason: &StopReason,
    ) -> Result<()> {
        let tgid = Pid::from_raw(
            i32::try_from(process).map_err(|_| Error::InvalidProcessId(u64::from(process)))?,
        );
        let threads = self
            .ptrace
            .memory
            .core()
            .threads
            .iter()
            .map(|thread| {
                i32::try_from(thread.tid).map(Pid::from_raw).map_err(|_| {
                    Error::InvalidCoreDump(format!("thread {} is invalid", thread.tid))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let selected = *threads
            .first()
            .ok_or_else(|| Error::InvalidCoreDump("the core dump has no threads".to_owned()))?;

        let link_maps =
            loader_link_maps(&self.ptrace, selected, &self.main.image, main).unwrap_or_default();

        let main_module = self
            .modules
            .get_mut(&main.id)
            .ok_or_else(|| Error::internal("the main module is registered"))?;
        main_module.loaded = main;

        for (loaded, debug) in modules {
            self.modules.insert(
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

        self.locate_tls_modules(&link_maps);
        self.next_module_id = u32::try_from(self.modules.len())
            .map_err(|_| backend_error(LinuxError::ModuleIdExhausted))?;
        self.next_image_id = self.next_module_id;

        let trace_threads = threads
            .iter()
            .map(|&pid| {
                let mut thread = TraceThread::starting(ExpectedStop::None);
                thread.state = NativeThreadState::Stopped;
                if pid == selected {
                    thread.reason = Some(reason.clone());
                }

                (pid, thread)
            })
            .collect();
        let stop = PublicStop::new(
            allocate_stop_id()?,
            selected,
            reason.clone(),
            BTreeMap::new(),
        );
        let inferior = Inferior::new(
            InferiorOrigin::PostMortem,
            tgid,
            main,
            trace_threads,
            None,
            super::RunPhase::stopped(stop),
        );
        self.session = Session::live(inferior);

        let anonymous: Vec<_> = self
            .ptrace
            .memory
            .core()
            .anonymous_code()
            .into_iter()
            .map(|(range, writable)| super::modules::AnonymousCode { range, writable })
            .collect();
        // Cores usually omit file-backed code, so a copy of a file's code is
        // readable, and so provable, only where a verified file backs it.
        let file_code = self.ptrace.memory.backed_files();
        self.observe_code_copies_with(selected, &anonymous, &file_code, |_, _| Some(()));

        let presentation = self.presentation_for_thread(selected, Some(reason))?;
        self.session
            .inferior_mut()
            .and_then(|inferior| inferior.run.stop_mut())
            .ok_or_else(|| Error::internal("the post-mortem stop exists"))?
            .presentations
            .insert(selected, presentation);

        self.bump_revision();
        Ok(())
    }

    fn run_post_mortem(mut self) {
        while let Some(message) = self.next_message(true) {
            let ControllerMessage::Request(request) = message else {
                continue;
            };

            if !self.handle_post_mortem_request(request) {
                return;
            }
        }
    }
}

impl<P: InspectionOps> Controller<P> {
    fn handle_post_mortem_request(&mut self, request: Request) -> bool {
        record!("request {}", request.describe());
        match request {
            Request::Shutdown { reply } => {
                let _ = reply.send(Ok(()));
                return false;
            }

            Request::AddBreakpoint { reply, .. }
            | Request::RemoveBreakpoint { reply, .. }
            | Request::SetBreakpointEnabled { reply, .. }
            | Request::SetBreakpointHitCondition { reply, .. }
            | Request::SetBreakpointCondition { reply, .. }
            | Request::SetBreakpointLogMessage { reply, .. } => reject(reply),
            Request::RemoveAllBreakpoints { reply } => reject(reply),
            Request::ResolveWatchTarget { reply, .. } => reject(reply),
            Request::AddWatchpoint { reply, .. }
            | Request::RemoveWatchpoint { reply, .. }
            | Request::SetWatchpointEnabled { reply, .. }
            | Request::SetWatchpointHitCondition { reply, .. }
            | Request::SetWatchpointCondition { reply, .. } => reject(reply),
            Request::RemoveAllWatchpoints { reply } => reject(reply),
            Request::AddCatchpoint { reply, .. } | Request::RemoveCatchpoint { reply, .. } => {
                reject(reply);
            }

            Request::Launch { reply, .. }
            | Request::LaunchByExec { reply, .. }
            | Request::Continue { reply, .. }
            | Request::Step { reply, .. }
            | Request::Advance { reply, .. }
            | Request::Jump { reply, .. }
            | Request::Pause { reply, .. } => reject(reply),
            Request::Attach { reply, .. } => reject(reply),
            Request::Kill { reply }
            | Request::Terminate { reply }
            | Request::ReleaseOnShutdown { reply } => reject(reply),
            Request::WriteMemory { reply, .. } => reject(reply),
            Request::SetExceptionStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.exception_stops, stops)));
            }
            Request::SetExecStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.exec_stops, stops)));
            }
            request => self.handle_inspection_request(request),
        }
        true
    }
}

fn reject<T>(reply: Reply<T>) {
    let _ = reply.send(Err(Error::PostMortemTarget));
}

fn core_exception(thread: &CoreThread) -> Option<ExceptionInfo> {
    let signal = thread.signal.unwrap_or_else(|| CoreSignal {
        number: i32::from(thread.current_signal),
        code: 0,
        fault_address: None,
        sender: None,
    });
    let number = u64::try_from(signal.number)
        .ok()
        .filter(|number| *number != 0)?;
    let name = NixSignal::try_from(signal.number).map_or_else(
        |_| format!("signal {}", signal.number),
        |signal| signal.to_string(),
    );

    if thread.signal.is_none() {
        return Some(ExceptionInfo::new(number, name));
    }

    Some(ExceptionInfo::new(
        number,
        super::signals::describe(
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
        let mut harness = crate::backend::linux::tests::watch_harness(1);
        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        assert!(
            harness
                .controller
                .handle_post_mortem_request(Request::LaunchByExec {
                    process_id: crate::ProcessId::new(1),
                    stop_at_entry: false,
                    release: Box::new(|| {}),
                    reply,
                })
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(Err(Error::PostMortemTarget))
        ));
    }
}
