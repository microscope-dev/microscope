#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
compile_error!("microscope currently supports Linux x86-64 and macOS arm64");

#[cfg(target_os = "linux")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Linux;
#[cfg(target_os = "macos")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Macos;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const HOST_TARGET: crate::TargetDescription = crate::TargetDescription::X86_64;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const HOST_TARGET: crate::TargetDescription = crate::TargetDescription::AARCH64_MACOS;

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod linux;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod macos;

#[cfg(not(target_os = "macos"))]
#[doc(hidden)]
#[path = "macos/wire.rs"]
pub mod macos_wire;

#[cfg(not(target_os = "macos"))]
#[doc(hidden)]
#[path = "macos/syscalls/stubs.rs"]
pub mod macos_syscall_stubs;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod reaped;

use std::fs;
use std::net::SocketAddr;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc};

use crate::debug_info::DebugInfo;
use crate::protocol::{ControlRequest, DebuggerEvent, InspectRequest, Request};
use crate::{Error, ProcessId, Result};

#[cfg(target_os = "macos")]
pub use macos::syscalls::stubs::fuzz_darwin_syscall_stubs;
#[cfg(target_os = "macos")]
pub use macos::wire::fuzz_mach_exception;
#[cfg(not(target_os = "macos"))]
pub use macos_syscall_stubs::fuzz_darwin_syscall_stubs;
#[cfg(not(target_os = "macos"))]
pub use macos_wire::fuzz_mach_exception;

pub use crate::core_file::{PostMortemSession, fuzz_core_dump, open_core};
pub use crate::group::following::{Capacity, GroupNotice, Joined, Started, program_runtime};
pub use crate::inspect::async_frames::resume_address;

#[cfg(target_os = "linux")]
pub use linux::{
    Asleep, ControllerJoin, GroupBackend, RunningTls, ThreadFiles, attached_process_threads, bpf,
    capture_thread_id, live_memory_pid, mapped_kernel_thread_id, perf, process_exited,
    process_start_time, processes_named, running_thread_pointers, spawn_controller, spawn_group,
    syscalls as syscall_engines, target_thread_id, target_thread_ids, thread_start_time,
    trace_on_exec, with_system_cached_object,
};

#[cfg(target_os = "macos")]
pub use macos::{
    Asleep, ControllerJoin, GroupBackend, ProcessSummary, ProcessTaskStats, RunningTls,
    ThreadFiles, WakeSignal, attached_process_threads, bpf, capture_thread_id,
    list_listening_tcp_ports, list_user_processes, live_memory_pid, mapped_kernel_thread_id, perf,
    process_exited, process_start_time, process_task_stats, processes_named,
    running_thread_pointers, spawn_controller, spawn_group, syscalls as syscall_engines,
    target_thread_id, target_thread_ids, thread_start_time, trace_on_exec,
    with_system_cached_object,
};

pub fn hostname() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        macos::hostname()
    }
}

pub fn os_product_version() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        None
    }
    #[cfg(target_os = "macos")]
    {
        macos::os_product_version()
    }
}

/// Returns an actionable remediation message if the current binary lacks OS
/// debugging entitlements needed for live commands (macOS `cs.debugger`), or
/// `None` when properly entitled or on platforms that do not require one.
#[must_use]
pub fn debugger_entitlement_remediation() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        macos::debugger_entitlement_remediation()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[must_use]
pub fn load_system_cached_module(
    path: &Path,
    id: crate::ModuleImageId,
) -> Option<crate::debug_info::DebugInfo> {
    #[cfg(target_os = "linux")]
    {
        let _ = (path, id);
        None
    }
    #[cfg(target_os = "macos")]
    {
        let cache = macos::debug_modules::system_shared_cache()?;
        let path_str = path.to_str()?;
        cache.load_image(path_str, id).ok()
    }
}

#[must_use]
pub fn watchpoint_capabilities() -> crate::protocol::WatchpointCapabilities {
    crate::target::capability::PlatformCapabilities::host().watchpoint_capabilities()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub inode: u64,
}

pub struct ExecutableSource {
    pub display_path: Arc<PathBuf>,

    pub launch_path: Arc<PathBuf>,
    pub data: Arc<[u8]>,
    pub identity: FileIdentity,

    pub process_start_time: Option<u64>,

    pub debug_files: crate::debug_info::DebugFileSearch,
}

impl ExecutableSource {
    pub fn described(self) -> Executable {
        Executable {
            c_library: crate::target::tls::CLibrary::of_executable(&self.data),
            display_path: self.display_path,
            launch_path: self.launch_path,
            identity: self.identity,
            process_start_time: self.process_start_time,
            debug_files: self.debug_files,
            kept: None,
        }
    }
}

#[derive(Clone)]
pub struct Executable {
    pub display_path: Arc<PathBuf>,
    pub launch_path: Arc<PathBuf>,
    pub identity: FileIdentity,
    pub process_start_time: Option<u64>,
    pub debug_files: crate::debug_info::DebugFileSearch,

    pub kept: Option<KeptModules>,

    pub(crate) c_library: crate::target::tls::CLibrary,
}

/// Cross-run cache of parsed `DebugInfo` keyed by path and `FileStamp` so restarts and
/// multi-process groups avoid reparsing unchanged binaries and shared libraries.
#[derive(Clone, Default)]
pub struct KeptModules(Arc<std::sync::Mutex<std::collections::BTreeMap<PathBuf, KeptModule>>>);

#[derive(Clone)]
struct KeptModule {
    stamp: crate::image::backing::FileStamp,
    image: crate::ModuleImageId,
    debug: DebugInfo,
}

impl KeptModules {
    fn held(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<PathBuf, KeptModule>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn stamp(path: &Path) -> Option<crate::image::backing::FileStamp> {
        fs::metadata(path)
            .ok()
            .map(|metadata| crate::image::backing::FileStamp::of(&metadata))
    }

    pub(crate) fn image(&self, path: &Path) -> Option<crate::ModuleImageId> {
        let stamp = Self::stamp(path)?;
        self.held()
            .get(path)
            .filter(|kept| kept.stamp == stamp)
            .map(|kept| kept.image)
    }

    pub(crate) fn debug(&self, path: &Path, image: crate::ModuleImageId) -> Option<DebugInfo> {
        self.held()
            .get(path)
            .filter(|kept| kept.image == image)
            .map(|kept| kept.debug.clone())
    }

    pub(crate) fn keep(
        &self,
        path: &Path,
        stamp: crate::image::backing::FileStamp,
        image: crate::ModuleImageId,
        debug: &DebugInfo,
    ) {
        let kept = KeptModule {
            stamp,
            image,
            debug: debug.clone(),
        };
        self.held().insert(path.to_owned(), kept);
    }

    pub(crate) fn next_image(&self) -> u32 {
        self.held()
            .values()
            .map(|kept| kept.image.get().saturating_add(1))
            .max()
            .unwrap_or(0)
    }
}

pub fn executable_source(path: &Path) -> Result<ExecutableSource> {
    let named = std::path::absolute(program_file(path)?)?;
    let path = script_interpreter(&named)?.canonicalize()?;
    let mut source = read_executable_source(&path, path.clone(), None)?;
    source.launch_path = Arc::new(named);
    Ok(source)
}

const MAX_INTERPRETERS: usize = 4;

/// Follows `#!` chains up to the Linux kernel's depth limit (`BINPRM_MAX_RECURSION` = 4)
/// so debug info is loaded from the actual ELF interpreter while `launch_path` stays the script.
fn script_interpreter(program: &Path) -> Result<PathBuf> {
    let mut current = program.to_owned();

    for _ in 0..=MAX_INTERPRETERS {
        if HOST_OS == crate::TargetOs::Macos
            && let Some((resolved, _)) = resolve_shebang_env_command(&current, &[])
        {
            current = resolved;
            continue;
        }
        let Some(interpreter) = interpreter_line(&current)? else {
            return Ok(current);
        };

        if !interpreter.is_file() {
            return Err(Error::UnsupportedFile(
                format!(
                    "{} names the interpreter {}, which does not exist",
                    current.display(),
                    interpreter.display()
                )
                .into(),
            ));
        }

        current = interpreter;
    }

    Err(Error::UnsupportedFile(
        format!(
            "its interpreters lead through more than {MAX_INTERPRETERS} scripts, which the \
             kernel does not run"
        )
        .into(),
    ))
}

fn interpreter_line(path: &Path) -> Result<Option<PathBuf>> {
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;

    if !fs::metadata(path)?.is_file() {
        return Ok(None);
    }

    let mut head = Vec::with_capacity(256);
    fs::File::open(path)?.take(256).read_to_end(&mut head)?;
    let Some(line) = head.strip_prefix(b"#!") else {
        return Ok(None);
    };

    let line = line.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let word = line
        .split(|byte| matches!(byte, b' ' | b'\t'))
        .find(|word| !word.is_empty());

    Ok(word.map(|word| PathBuf::from(std::ffi::OsStr::from_bytes(word))))
}

/// Resolves `#!/usr/bin/env [-S] <program> [args...]` scripts directly to the
/// target interpreter on `PATH` so macOS SIP's `/usr/bin/env` does not strip
/// `DYLD_INSERT_LIBRARIES`.
pub(crate) fn resolve_shebang_env_command(
    script: &Path,
    user_args: &[std::ffi::OsString],
) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    use std::ffi::OsString;
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;

    if !fs::metadata(script).ok()?.is_file() {
        return None;
    }
    let mut head = Vec::with_capacity(256);
    fs::File::open(script)
        .ok()?
        .take(256)
        .read_to_end(&mut head)
        .ok()?;
    let line = head.strip_prefix(b"#!")?;
    let line = line.split(|&b| b == b'\n').next().unwrap_or_default();
    let mut words = line
        .split(|&b| matches!(b, b' ' | b'\t' | b'\r'))
        .filter(|w| !w.is_empty());
    let first = words.next()?;
    if first != b"/usr/bin/env" {
        return None;
    }

    let mut prog: Option<PathBuf> = None;
    let mut extra_args: Vec<OsString> = Vec::new();
    for word in words {
        if prog.is_none() {
            if word == b"-S" || word == b"--split-string" || word == b"-i" || word == b"-" {
                continue;
            }
            if word.starts_with(b"-") || word.contains(&b'=') {
                continue;
            }
            prog = Some(PathBuf::from(std::ffi::OsStr::from_bytes(word)));
        } else {
            extra_args.push(std::ffi::OsStr::from_bytes(word).to_os_string());
        }
    }
    let prog = prog?;
    let resolved = program_file(&prog).ok()?.into_owned();
    let mut args = extra_args;
    args.push(script.as_os_str().to_os_string());
    args.extend(user_args.iter().map(OsString::from));
    Some((resolved, args))
}

fn program_file(path: &Path) -> Result<std::borrow::Cow<'_, Path>> {
    let alone = matches!(
        path.components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    );
    if !alone || fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(path.into());
    }

    std::env::var_os("PATH")
        .and_then(|directories| {
            std::env::split_paths(&directories)
                .map(|directory| directory.join(path))
                .find(|candidate| {
                    fs::metadata(candidate).is_ok_and(|metadata| metadata.is_file())
                        && access_executable(candidate)
                })
        })
        .map(Into::into)
        .ok_or_else(|| Error::ProgramNotFound(path.to_owned()))
}

fn access_executable(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::access_executable(path)
    }
}

pub fn process_executable_source(process: ProcessId) -> Result<ExecutableSource> {
    let raw = i32::try_from(process.get())
        .ok()
        .filter(|raw| *raw > 0)
        .ok_or(Error::InvalidProcessId(process.get()))?;
    let (proc_exe, display) = process_exe_link(raw)?;
    let start_time =
        process_start_time(raw).ok_or(Error::ProcessIdentityUnavailable(process.get()))?;

    read_executable_source(&proc_exe, display, Some(start_time))
}

fn process_exe_link(process: i32) -> std::io::Result<(PathBuf, PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        let leader = PathBuf::from(format!("/proc/{process}/exe"));
        let error = match fs::read_link(&leader) {
            Ok(display) => return Ok((leader, display)),
            Err(error) => error,
        };

        let Ok(mut threads) = fs::read_dir(format!("/proc/{process}/task")) else {
            return Err(error);
        };

        threads
            .find_map(|thread| {
                let link = thread.ok()?.path().join("exe");
                let display = fs::read_link(&link).ok()?;
                Some((link, display))
            })
            .ok_or(error)
    }
    #[cfg(target_os = "macos")]
    {
        let pid = u32::try_from(process)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid pid"))?;
        let path = macos::process_path(pid).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not resolve executable path for process",
            )
        })?;
        Ok((path.clone(), path))
    }
}

fn read_executable_source(
    read_path: &Path,
    display_path: PathBuf,
    process_start_time: Option<u64>,
) -> Result<ExecutableSource> {
    let (data, stamp) = crate::image::backing::read_input(read_path)?;
    let display_path = Arc::new(display_path);

    Ok(ExecutableSource {
        launch_path: Arc::clone(&display_path),
        display_path,
        data: data.into(),
        identity: FileIdentity { inode: stamp.inode },
        process_start_time,
        debug_files: crate::runtime_extensions::default_debug_file_search(),
    })
}

pub enum ControllerMessage {
    Request(Request),
    Wait(crate::target::events::WaitEvent),
    AgentTimeout,

    Inspector(crate::control::InspectorMessage),
}

impl ControllerMessage {
    /// Run-control commands, `waitpid` events, and agent timeouts jump ahead of queued
    /// read-only inspection requests so a busy UI cannot stall stop handling or shutdown.
    pub(crate) const fn preempts_inspection(&self) -> bool {
        matches!(
            self,
            Self::AgentTimeout
                | Self::Wait(_)
                | Self::Request(
                    Request::Control(
                        ControlRequest::Continue { .. }
                            | ControlRequest::Step { .. }
                            | ControlRequest::Advance { .. }
                            | ControlRequest::Jump { .. }
                            | ControlRequest::Pause { .. }
                            | ControlRequest::Kill { .. }
                            | ControlRequest::Terminate { .. }
                    ) | Request::Shutdown { .. }
                )
        )
    }

    pub(crate) const fn reads_one_stop(&self) -> bool {
        matches!(
            self,
            Self::Request(
                Request::Inspect(
                    InspectRequest::Variables { .. }
                        | InspectRequest::Evaluate {
                            mode: crate::EvaluationMode::Read,
                            ..
                        }
                        | InspectRequest::ExpressionType { .. }
                        | InspectRequest::ExplainView { .. }
                        | InspectRequest::RecordKernels { .. }
                        | InspectRequest::Dereference { .. }
                        | InspectRequest::ValueChildren { .. }
                        | InspectRequest::VisualizerInputs { .. }
                        | InspectRequest::Numbers { .. }
                        | InspectRequest::Backtrace { .. }
                        | InspectRequest::Registers { .. }
                        | InspectRequest::ReadMemory { .. }
                        | InspectRequest::Disassemble { .. }
                        | InspectRequest::DescribeAddress { .. }
                        | InspectRequest::StoppedLocation { .. }
                        | InspectRequest::Tasks { .. }
                        | InspectRequest::StepTargets { .. }
                ) | Request::Control(ControlRequest::ResolveWatchTarget { .. })
            )
        )
    }
}

pub struct ControllerChannels {
    pub sender: mpsc::Sender<ControllerMessage>,
    pub receiver: mpsc::Receiver<ControllerMessage>,
    pub events: EventSender,
}

pub struct EventSender {
    sender: broadcast::Sender<DebuggerEvent>,

    tap: Option<mpsc::UnboundedSender<DebuggerEvent>>,
}

impl EventSender {
    pub fn send(
        &self,
        event: DebuggerEvent,
    ) -> std::result::Result<usize, broadcast::error::SendError<DebuggerEvent>> {
        record!("event {event:?}");

        if let Some(tap) = &self.tap {
            let _ = tap.send(event.clone());
        }

        self.sender.send(event)
    }

    pub const fn tapped(
        sender: broadcast::Sender<DebuggerEvent>,
        tap: mpsc::UnboundedSender<DebuggerEvent>,
    ) -> Self {
        Self {
            sender,
            tap: Some(tap),
        }
    }
}

impl From<broadcast::Sender<DebuggerEvent>> for EventSender {
    fn from(sender: broadcast::Sender<DebuggerEvent>) -> Self {
        Self { sender, tap: None }
    }
}

pub fn signal_named(name: &str) -> Option<u64> {
    crate::target::signals::Signal::named(name).map(crate::target::signals::Signal::code)
}

pub fn signal_name(code: u64) -> Option<String> {
    crate::target::signals::Signal::from_code(code).map(crate::target::signals::Signal::name)
}

pub fn signal_codes() -> impl Iterator<Item = u64> {
    crate::target::signals::Signal::all().map(crate::target::signals::Signal::code)
}

pub fn read_process_memory(pid: u32, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    perf::read_memory(pid, address, buffer)
}

pub fn read_process_memory_each(
    pid: u32,
    reads: &mut [(crate::VirtualAddress, &mut [u8])],
) -> Vec<bool> {
    perf::read_memory_each(pid, reads)
}

pub fn write_process_memory(pid: u32, address: u64, bytes: &[u8]) -> std::io::Result<()> {
    perf::write_memory(pid, address, bytes)
}

pub fn live_process_threads(pid: u32) -> Vec<crate::ThreadId> {
    #[cfg(target_os = "linux")]
    {
        let mut threads: Vec<crate::ThreadId> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .map(crate::ThreadId::new)
            .collect();
        threads.sort_unstable();
        threads
    }
    #[cfg(target_os = "macos")]
    {
        macos::live_process_threads(pid)
    }
}

pub fn mapped_executable_paths(pid: u32) -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        linux::mapped_executable_paths(pid)
    }
    #[cfg(target_os = "macos")]
    {
        let mut seen = std::collections::BTreeSet::new();
        if let Some(main) = macos::process_path(pid).and_then(|p| std::fs::canonicalize(p).ok()) {
            seen.insert(main);
        }
        let task = macos::task::lookup_live_task(pid)
            .or_else(|| macos::task::MacosTask::attach_pid(pid).ok().map(Arc::new));
        if let Some(task) = task
            && let Ok(snap) = macos::dyld::read_dyld_snapshot(&task, false)
        {
            for img in snap.images {
                if img.path.is_file()
                    && let Ok(canon) = std::fs::canonicalize(&img.path)
                {
                    seen.insert(canon);
                }
            }
        }
        seen.into_iter().collect()
    }
}

pub fn process_mappings(pid: u32) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    perf::mappings(pid)
}

pub fn process_mapping_at(
    pid: u32,
    address: u64,
) -> std::io::Result<Option<crate::target::perf_types::Mapped>> {
    perf::mapping_at(pid, address)
}

pub fn process_mappings_at(
    pid: u32,
    addresses: &[u64],
) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    perf::mappings_at(pid, addresses)
}

pub fn identify_mmap(
    mmap: &crate::target::perf_decode::Mmap<'_>,
) -> Option<(PathBuf, crate::LoadBias)> {
    perf::identify(mmap)
}

pub fn pid_namespace_id(pid: u32) -> std::result::Result<(u64, u64), String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let namespace = std::fs::metadata(format!("/proc/{pid}/ns/pid"))
            .map_err(|error| format!("its pid namespace cannot be read: {error}"))?;
        Ok((namespace.dev(), namespace.ino()))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = pid;
        Ok((0, 0))
    }
}

pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
        let range = crate::process_atlas::maps::vdso_mapping(&maps)?;
        let memory = std::fs::File::open("/proc/self/mem").ok()?;
        let image =
            crate::core_file::vdso::read_memory_image(range.start, range.end, |address, buffer| {
                std::os::unix::fs::FileExt::read_exact_at(&memory, buffer, address).is_ok()
            })
            .ok()?;
        let link = image
            .load_bias
            .wrapping_unload(crate::VirtualAddress::new(range.start));
        Some((image.data, link.get()))
    }
    #[cfg(target_os = "macos")]
    {
        None
    }
}

pub fn copy_of_process_memory<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::copy_of(pid, range, sources)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (pid, range, sources);
        None
    }
}

pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<Arc<dyn crate::runtime_model::RuntimeModel>> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::code_keepers(info)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = info;
        Vec::new()
    }
}

pub fn stored_code_of(
    keepers: &[Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::stored_code_of(keepers, pid, loaded, mapped)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (keepers, pid, loaded, mapped);
        Vec::new()
    }
}

pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    range: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::stored_code(pid, info, loaded, range)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (pid, info, loaded, range);
        Vec::new()
    }
}

pub fn monotonic_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
            u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
                + u64::try_from(time.tv_nsec()).unwrap_or(0)
        })
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::monotonic_ns()
    }
}

pub fn tsc_anchor() -> (u64, u64) {
    perf::tsc_anchor()
}

pub fn tsc_is_the_clock() -> bool {
    perf::tsc_is_the_clock()
}

pub fn is_esrch(error: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
    }
    #[cfg(target_os = "macos")]
    {
        error.raw_os_error() == Some(macos::sys::ESRCH)
    }
}

#[must_use]
pub fn esrch_error() -> std::io::Error {
    #[cfg(target_os = "linux")]
    {
        std::io::Error::from_raw_os_error(nix::libc::ESRCH)
    }
    #[cfg(target_os = "macos")]
    {
        std::io::Error::from_raw_os_error(macos::sys::ESRCH)
    }
}

#[must_use]
pub fn hardware_cycles_error_detail(error: &std::io::Error) -> String {
    #[cfg(target_os = "linux")]
    {
        match error.raw_os_error() {
            Some(nix::libc::EACCES | nix::libc::EPERM) => {
                let paranoid = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                    .map_or_else(|_| "unknown".to_owned(), |t| t.trim().to_owned());
                format!("{error}; perf_event_paranoid is {paranoid}")
            }
            _ => error.to_string(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        error.to_string()
    }
}

pub fn process_began_by(pid: u32, time: i64) -> bool {
    #[cfg(target_os = "linux")]
    {
        use nix::time::{ClockId, clock_gettime};

        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let ticks = stat
            .rfind(')')
            .and_then(|end| stat.get(end + 1..))
            .and_then(|rest| rest.split_whitespace().nth(19))
            .and_then(|ticks| ticks.parse::<i128>().ok());
        let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .map(i128::from)
            .filter(|ticks| *ticks > 0);
        let nanoseconds = |clock| {
            clock_gettime(clock)
                .ok()
                .map(|time| i128::from(time.tv_sec()) * 1_000_000_000 + i128::from(time.tv_nsec()))
        };
        let (Some(ticks), Some(per_second), Some(boot), Some(monotonic)) = (
            ticks,
            per_second,
            nanoseconds(ClockId::CLOCK_BOOTTIME),
            nanoseconds(ClockId::CLOCK_MONOTONIC),
        ) else {
            return false;
        };

        let began = ticks * 1_000_000_000 / per_second - (boot - monotonic);
        began <= i128::from(time)
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(raw_pid) = i32::try_from(pid) else {
            return false;
        };
        let Some(start_epoch_us) = macos::process_start_time(raw_pid) else {
            return false;
        };
        let Ok(now_epoch) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        else {
            return false;
        };
        let now_epoch_ns = i128::try_from(now_epoch.as_nanos()).unwrap_or(i128::MAX);
        let start_epoch_ns = i128::from(start_epoch_us).saturating_mul(1_000);
        let age_ns = now_epoch_ns.saturating_sub(start_epoch_ns);
        let now_mono_ns = i128::from(macos::sys::monotonic_ns());
        let began_mono_ns = now_mono_ns.saturating_sub(age_ns);
        began_mono_ns <= i128::from(time)
    }
}

pub fn process_path(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_path(pid)
    }
}

/// Returns an openable path to `pid`'s main executable image.
///
/// On Linux this stays `/proc/{pid}/exe` rather than resolving the symlink so
/// deleted binaries and binaries in another mount namespace remain openable.
#[must_use]
pub fn process_executable_path(pid: u32) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/proc/{pid}/exe"))
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_path(pid).unwrap_or_else(|| PathBuf::from(format!("pid-{pid}")))
    }
}

pub fn process_cpu() -> Duration {
    #[cfg(target_os = "linux")]
    {
        linux::perf::sys::process_cpu()
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_cpu()
    }
}

pub fn thread_cpu() -> Duration {
    #[cfg(target_os = "linux")]
    {
        linux::perf::sys::thread_cpu()
    }
    #[cfg(target_os = "macos")]
    {
        macos::thread_cpu()
    }
}

pub fn jit_identify(pid: u32) -> Option<crate::target::perf_types::ProcessIdentity> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::jit::identify(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::perf::jit::identify(pid)
    }
}

pub fn jit_fallback_jitdump_paths(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::jit::fallback_jitdump_paths(pid, cached)
    }
    #[cfg(target_os = "macos")]
    {
        macos::perf::jit::fallback_jitdump_paths(pid, cached)
    }
}

pub fn jit_read_jitdump(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
    recorded_since: Option<std::time::SystemTime>,
    path: &str,
    from: u64,
    limit: u64,
) -> std::result::Result<Vec<u8>, crate::target::perf_types::MapError> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::jit::read_jitdump(pid, cached, recorded_since, path, from, limit)
    }
    #[cfg(target_os = "macos")]
    {
        macos::perf::jit::read_jitdump(pid, cached, recorded_since, path, from, limit)
    }
}

pub fn jit_read_map_with_identity(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
    recorded_since: Option<std::time::SystemTime>,
    from: u64,
    limit: u64,
) -> std::result::Result<(String, Vec<u8>), crate::target::perf_types::MapError> {
    #[cfg(target_os = "linux")]
    {
        linux::perf::jit::read_map_with_identity(pid, cached, recorded_since, from, limit)
    }
    #[cfg(target_os = "macos")]
    {
        macos::perf::jit::read_map_with_identity(pid, cached, recorded_since, from, limit)
    }
}

#[doc(hidden)]
pub mod unsafe_parts {
    #[cfg(target_os = "linux")]
    pub use super::linux::perf::sys::{DATA_HEAD, DATA_TAIL, HEAP_DATA, RingMemory};
}

/// Scans sparse file holes via `SEEK_HOLE`/`SEEK_DATA`.
pub fn sparse_file_holes(file: &std::fs::File, len: u64) -> Vec<std::ops::Range<u64>> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd as _;

        use nix::unistd::{Whence, lseek};

        let seek = |offset: u64, whence| {
            let offset = i64::try_from(offset).ok()?;
            lseek(file.as_fd(), offset, whence)
                .ok()
                .and_then(|found| u64::try_from(found).ok())
        };
        let mut holes = Vec::new();
        let mut offset = 0;
        while offset < len {
            let Some(hole) = seek(offset, Whence::SeekHole).filter(|hole| *hole < len) else {
                break;
            };
            let data = seek(hole, Whence::SeekData).unwrap_or(len).min(len);
            if data <= hole {
                break;
            }
            holes.push(hole..data);
            offset = data;
        }
        holes
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::sparse_file_holes(file, len)
    }
}

/// Opens a sysroot directory handle for safe confined lookups.
pub fn open_sysroot(path: &Path) -> std::io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_DIRECTORY)
            .open(path)
            .map(Into::into)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_sysroot(path)
    }
}

/// Safely opens `recorded` inside `sysroot_dir` without escaping the sysroot,
/// returning `(opened_file, canonical_path, readable_path)`.
pub fn open_in_sysroot(
    sysroot_dir: &OwnedFd,
    sysroot_path: &Path,
    recorded: &Path,
) -> std::io::Result<(std::fs::File, PathBuf, PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;

        use nix::errno::Errno;
        use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};

        const RESOLVE_ATTEMPTS: usize = 16;

        let _ = sysroot_path;

        let how = OpenHow::new()
            .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_IN_ROOT | ResolveFlag::RESOLVE_NO_MAGICLINKS);
        let mut attempts = 0;
        let file = loop {
            attempts += 1;
            match openat2(sysroot_dir, recorded, how) {
                Err(Errno::EAGAIN) if attempts < RESOLVE_ATTEMPTS => {}
                result => {
                    break result
                        .map(std::fs::File::from)
                        .map_err(std::io::Error::from)?;
                }
            }
        };
        let read_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let canonical = fs::read_link(&read_path)?;
        Ok((file, canonical, read_path))
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_in_sysroot(sysroot_dir, sysroot_path, recorded)
    }
}

/// Opens a path without blocking on FIFOs, returning `(opened_file, canonical_path, readable_path)`.
pub fn open_regular_path(path: &Path) -> std::io::Result<(std::fs::File, PathBuf, PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH)
            .open(path)?;
        let read_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let canonical = fs::read_link(&read_path)?;
        Ok((file, canonical, read_path))
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_regular_path(path)
    }
}

#[must_use]
pub fn page_size() -> usize {
    #[cfg(target_os = "linux")]
    {
        rustix::param::page_size()
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::page_size()
    }
}

#[must_use]
pub fn current_thread_id() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::thread::gettid()
            .as_raw_nonzero()
            .get()
            .unsigned_abs()
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::current_thread_id()
    }
}

pub fn open_nonblock_read(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_nonblock_read(path)
    }
}

pub fn open_nonblock_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_nonblock_no_follow(path)
    }
}

pub fn mkfifo_0600(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::mkfifo(
            path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::mkfifo_0600(path)
    }
}

pub fn open_fifo_rdwr_nonblock_nofollow(path: &Path) -> std::io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::Mode;

        open(
            path,
            OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_fifo_rdwr_nonblock_nofollow(path)
    }
}

pub fn validate_private_dir(path: &Path) -> std::io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, fstat};

        let fd = open(
            path,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let stat = fstat(&fd).map_err(std::io::Error::from)?;
        Ok(stat.st_uid == rustix::process::geteuid().as_raw() && stat.st_mode & 0o777 == 0o700)
    }
    #[cfg(target_os = "macos")]
    {
        macos::validate_private_dir(path)
    }
}

pub fn process_environ(pid: ProcessId) -> std::io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read(format!("/proc/{}/environ", pid.get()))
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_environ(pid)
    }
}

pub fn process_cmdline(pid: ProcessId) -> std::io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read(format!("/proc/{}/cmdline", pid.get()))
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_cmdline(pid)
    }
}

pub fn loopback_listeners(pid: ProcessId) -> std::result::Result<Vec<SocketAddr>, Arc<str>> {
    #[cfg(target_os = "linux")]
    {
        use std::collections::BTreeSet;

        let problem = |error: std::io::Error| -> Arc<str> {
            format!("cannot read the process's sockets: {error}").into()
        };
        let mut inodes = BTreeSet::new();
        for entry in std::fs::read_dir(format!("/proc/{}/fd", pid.get())).map_err(problem)? {
            let Ok(target) = std::fs::read_link(entry.map_err(problem)?.path()) else {
                continue;
            };
            if let Some(inode) = target
                .to_str()
                .and_then(|target| target.strip_prefix("socket:["))
                .and_then(|target| target.strip_suffix(']'))
                .and_then(|inode| inode.parse::<u64>().ok())
            {
                inodes.insert(inode);
            }
        }

        let table =
            std::fs::read_to_string(format!("/proc/{}/net/tcp", pid.get())).map_err(problem)?;
        Ok(crate::control::inspector::protocol::listeners(
            &table, &inodes,
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let raw = u32::try_from(pid.get())
            .map_err(|_| Arc::<str>::from("cannot read the process's sockets: invalid pid"))?;
        Ok(macos::list_listening_loopback_sockets(raw))
    }
}

#[cfg(target_os = "linux")]
pub struct WakeSignal(OwnedFd);

#[cfg(target_os = "linux")]
impl WakeSignal {
    pub fn new() -> std::io::Result<Self> {
        use rustix::event::EventfdFlags;
        Ok(Self(rustix::event::eventfd(
            0,
            EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK,
        )?))
    }

    pub fn signal(&self) {
        let _ = rustix::io::write(&self.0, &1_u64.to_ne_bytes());
    }

    pub fn drain(&self) {
        let mut count = [0; 8];
        let _ = rustix::io::read(&self.0, &mut count);
    }
}

pub fn set_tcp_quickack(stream: &std::net::TcpStream) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        rustix::net::sockopt::set_tcp_quickack(stream, true)?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = stream;
        Ok(())
    }
}

pub fn poll_socket(
    fd: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    timeout: Duration,
) -> std::io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use rustix::event::{PollFd, PollFlags, Timespec};
        use rustix::io::Errno;

        let mut flags = PollFlags::empty();
        if readable {
            flags |= PollFlags::IN;
        }
        if writable {
            flags |= PollFlags::OUT;
        }
        let Ok(ts) = Timespec::try_from(timeout) else {
            return Ok(false);
        };
        let mut fds = [PollFd::from_borrowed_fd(fd, flags)];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(_) | Err(Errno::INTR) => Ok(!fds[0].revents().is_empty()),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::poll_single(fd, readable, writable, timeout)
    }
}

pub fn poll_socket_and_wake(
    socket: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    wake: &WakeSignal,
) -> std::io::Result<(bool, bool)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::event::{PollFd, PollFlags};
        use rustix::io::Errno;

        let mut flags = PollFlags::empty();
        if readable {
            flags |= PollFlags::IN;
        }
        if writable {
            flags |= PollFlags::OUT;
        }
        let mut fds = [
            PollFd::from_borrowed_fd(socket, flags),
            PollFd::new(&wake.0, PollFlags::IN),
        ];
        loop {
            match rustix::event::poll(&mut fds, None) {
                Ok(_) => return Ok((!fds[0].revents().is_empty(), !fds[1].revents().is_empty())),
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::poll_two(socket, readable, writable, wake.as_fd())
    }
}

pub fn connect_nonblocking_socket(address: SocketAddr) -> std::io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        use rustix::net::{AddressFamily, SocketFlags, SocketType};

        let family = if address.is_ipv4() {
            AddressFamily::INET
        } else {
            AddressFamily::INET6
        };
        let socket = rustix::net::socket_with(
            family,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        match rustix::net::connect(&socket, &address) {
            Ok(()) | Err(Errno::INPROGRESS) => Ok(socket),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::connect_nonblocking_socket(address)
    }
}

pub fn socket_error(fd: BorrowedFd<'_>) -> std::io::Result<Option<std::io::Error>> {
    #[cfg(target_os = "linux")]
    {
        match rustix::net::sockopt::socket_error(fd)? {
            Ok(()) => Ok(None),
            Err(err) => Ok(Some(err.into())),
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::sys::socket_error(fd)
    }
}

#[cfg(test)]
pub fn bind_unlistening_tcp_socket() -> std::io::Result<(OwnedFd, SocketAddr)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::net::{AddressFamily, SocketType};

        let socket = rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None)?;
        rustix::net::bind(&socket, &SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let address = rustix::net::getsockname(&socket)?
            .try_into()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-IPv4"))?;
        Ok((socket, address))
    }
    #[cfg(target_os = "macos")]
    {
        // On Darwin XNU, connecting to a bound-but-unlistening TCP socket drops
        // SYN silently instead of sending RST. Accepting a local connection and
        // closing the listener + peer leaves the accepted fd in `CLOSE_WAIT`,
        // holding the port against re-binding (`EADDRINUSE`) while immediately
        // refusing new connections (`ECONNREFUSED`).
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let peer = std::net::TcpStream::connect(address)?;
        let (accepted, _) = listener.accept()?;
        drop(listener);
        drop(peer);
        Ok((OwnedFd::from(accepted), address))
    }
}

#[cfg(test)]
pub fn has_thread_named(name: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/task")
            .expect("tasks")
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .any(|comm| comm.trim() == name)
    }
    #[cfg(target_os = "macos")]
    {
        macos::threads::self_has_thread_named(name)
    }
}

#[cfg(test)]
mod tests;
