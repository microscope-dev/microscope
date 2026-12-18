#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("microscope currently supports only Linux x86-64");

#[cfg(target_os = "linux")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Linux;
#[cfg(target_os = "macos")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Macos;

#[doc(hidden)]
pub mod linux;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use crate::debug_info::DebugInfo;
use crate::protocol::{ControlRequest, DebuggerEvent, InspectRequest, Request};
use crate::{Error, ProcessId, Result};

pub use crate::core_file::{PostMortemSession, fuzz_core_dump, open_core};
pub use crate::group::following::{Capacity, GroupNotice, Joined, Started, program_runtime};
pub use crate::inspect::async_frames::resume_address;
pub use linux::ControllerJoin;
pub use linux::RunningTls;
pub use linux::bpf;
pub use linux::perf;
pub(crate) use linux::reaped;
pub use linux::syscalls as syscall_engines;
pub use linux::trace_on_exec;
pub use linux::{
    Asleep, GroupBackend, ThreadFiles, process_exited, process_start_time, processes_named,
    running_thread_pointers, spawn_controller, spawn_group, target_thread_id, target_thread_ids,
    thread_start_time,
};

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
                        && nix::unistd::access(candidate, nix::unistd::AccessFlags::X_OK).is_ok()
                })
        })
        .map(Into::into)
        .ok_or_else(|| Error::ProgramNotFound(path.to_owned()))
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
    linux::perf::read_memory(pid, address, buffer)
}

pub fn read_process_memory_each(
    pid: u32,
    reads: &mut [(crate::VirtualAddress, &mut [u8])],
) -> Vec<bool> {
    linux::perf::read_memory_each(pid, reads)
}

pub fn write_process_memory(pid: u32, address: u64, bytes: &[u8]) -> std::io::Result<()> {
    linux::perf::write_memory(pid, address, bytes)
}

pub fn live_process_threads(pid: u32) -> Vec<crate::ThreadId> {
    let mut threads: Vec<crate::ThreadId> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .map(crate::ThreadId::new)
        .collect();
    threads.sort_unstable();
    threads
}

pub fn mapped_executable_paths(pid: u32) -> Vec<PathBuf> {
    crate::process_atlas::maps::mapped_executable_paths(pid)
}

pub fn process_mappings(pid: u32) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    linux::perf::mappings(pid)
}

pub fn process_mapping_at(
    pid: u32,
    address: u64,
) -> std::io::Result<Option<crate::target::perf_types::Mapped>> {
    linux::perf::mapping_at(pid, address)
}

pub fn process_mappings_at(
    pid: u32,
    addresses: &[u64],
) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    linux::perf::mappings_at(pid, addresses)
}

pub fn identify_mmap(
    mmap: &crate::target::perf_decode::Mmap<'_>,
) -> Option<(PathBuf, crate::LoadBias)> {
    linux::perf::identify(mmap)
}

pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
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

pub fn copy_of_process_memory<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    linux::perf::copy_of(pid, range, sources)
}

pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<Arc<dyn crate::runtime_model::RuntimeModel>> {
    linux::perf::code_keepers(info)
}

pub fn stored_code_of(
    keepers: &[Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    linux::perf::stored_code_of(keepers, pid, loaded, mapped)
}

pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    range: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    linux::perf::stored_code(pid, info, loaded, range)
}

pub fn monotonic_ns() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
        u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
            + u64::try_from(time.tv_nsec()).unwrap_or(0)
    })
}

pub fn tsc_anchor() -> (u64, u64) {
    linux::perf::tsc_anchor()
}

pub fn tsc_is_the_clock() -> bool {
    linux::perf::tsc_is_the_clock()
}

pub fn is_esrch(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
}

pub fn process_began_by(pid: u32, time: i64) -> bool {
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

pub fn process_cpu() -> std::time::Duration {
    linux::perf::sys::process_cpu()
}

pub fn thread_cpu() -> std::time::Duration {
    linux::perf::sys::thread_cpu()
}

pub fn jit_identify(pid: u32) -> Option<crate::target::perf_types::ProcessIdentity> {
    linux::perf::jit::identify(pid)
}

pub fn jit_fallback_jitdump_paths(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
) -> Vec<String> {
    linux::perf::jit::fallback_jitdump_paths(pid, cached)
}

pub fn jit_read_jitdump(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
    recorded_since: Option<std::time::SystemTime>,
    path: &str,
    from: u64,
    limit: u64,
) -> std::result::Result<Vec<u8>, crate::target::perf_types::MapError> {
    linux::perf::jit::read_jitdump(pid, cached, recorded_since, path, from, limit)
}

pub fn jit_read_map_with_identity(
    pid: u32,
    cached: Option<crate::target::perf_types::ProcessIdentity>,
    recorded_since: Option<std::time::SystemTime>,
    from: u64,
    limit: u64,
) -> std::result::Result<(String, Vec<u8>), crate::target::perf_types::MapError> {
    linux::perf::jit::read_map_with_identity(pid, cached, recorded_since, from, limit)
}

/// Scans sparse file holes via `SEEK_HOLE`/`SEEK_DATA`.
pub fn sparse_file_holes(file: &std::fs::File, len: u64) -> Vec<std::ops::Range<u64>> {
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

/// Opens a sysroot directory handle for safe confined lookups.
pub fn open_sysroot(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_PATH | nix::libc::O_DIRECTORY)
        .open(path)
        .map(Into::into)
}

/// Safely opens `recorded` inside `sysroot_dir` without escaping the sysroot,
/// returning `(opened_file, canonical_path, readable_path)`.
pub fn open_in_sysroot(
    sysroot_dir: &std::os::fd::OwnedFd,
    _sysroot_path: &Path,
    recorded: &Path,
) -> std::io::Result<(std::fs::File, PathBuf, PathBuf)> {
    use std::os::fd::AsRawFd as _;

    use nix::errno::Errno;
    use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};

    const RESOLVE_ATTEMPTS: usize = 16;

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

/// Opens a path without blocking on FIFOs, returning `(opened_file, canonical_path, readable_path)`.
pub fn open_regular_path(path: &Path) -> std::io::Result<(std::fs::File, PathBuf, PathBuf)> {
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

#[must_use]
pub fn page_size() -> usize {
    rustix::param::page_size()
}

#[must_use]
pub fn current_thread_id() -> u32 {
    rustix::thread::gettid()
        .as_raw_nonzero()
        .get()
        .unsigned_abs()
}

pub fn open_nonblock_read(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
}

pub fn open_nonblock_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
}

pub fn mkfifo_0600(path: &Path) -> std::io::Result<()> {
    nix::unistd::mkfifo(
        path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .map_err(std::io::Error::from)
}

pub fn open_fifo_rdwr_nonblock_nofollow(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;

    open(
        path,
        OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)
}

pub fn validate_private_dir(path: &Path) -> std::io::Result<bool> {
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

pub fn process_environ(pid: ProcessId) -> std::io::Result<Vec<u8>> {
    std::fs::read(format!("/proc/{}/environ", pid.get()))
}

pub fn process_cmdline(pid: ProcessId) -> std::io::Result<Vec<u8>> {
    std::fs::read(format!("/proc/{}/cmdline", pid.get()))
}

pub fn loopback_listeners(
    pid: ProcessId,
) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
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

    let table = std::fs::read_to_string(format!("/proc/{}/net/tcp", pid.get())).map_err(problem)?;
    Ok(crate::control::inspector::protocol::listeners(
        &table, &inodes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interpreter_of(head: &[u8]) -> Option<PathBuf> {
        let directory = std::env::temp_dir().join(format!(
            "microscope-interpreter-{}-{}",
            std::process::id(),
            head.len()
        ));
        fs::create_dir_all(&directory).expect("make a directory");
        let script = directory.join("script");
        fs::write(&script, head).expect("write a script");
        let interpreter = interpreter_line(&script).expect("read the script");
        fs::remove_dir_all(&directory).expect("remove the directory");
        interpreter
    }

    #[test]
    fn an_interpreter_is_the_first_word_after_the_marker() {
        for (head, interpreter) in [
            (
                &b"#!/usr/bin/env node\nconsole.log(1)\n"[..],
                Some("/usr/bin/env"),
            ),
            (
                b"#! \t/usr/bin/env -S node --no-warnings\n",
                Some("/usr/bin/env"),
            ),
            (b"#!/bin/sh", Some("/bin/sh")),
            (b"#!\n", None),
            (b"#!  \n/bin/sh\n", None),
            (b"echo hi\n", None),
            (b"\x7fELF\x02\x01\x01", None),
            (b"", None),
        ] {
            assert_eq!(
                interpreter_of(head).as_deref(),
                interpreter.map(Path::new),
                "{}",
                String::from_utf8_lossy(head)
            );
        }
    }

    #[test]
    fn an_interpreter_line_ends_where_the_kernel_stops_reading() {
        let mut head = b"#!/".to_vec();
        head.extend(std::iter::repeat_n(b'a', 400));
        let interpreter = interpreter_of(&head).expect("an interpreter");
        assert_eq!(interpreter.as_os_str().len(), 254);
    }

    #[test]
    fn advance_jump_preempt_and_stop_reads_are_classified() {
        let stop = crate::protocol::StopId::new(1);
        let process_id = crate::ProcessId::new(1);
        let context = crate::ExecutionContext::Thread(crate::ThreadId::new(1));
        let frame = crate::StackFrameId::new(1);
        let spec = crate::BreakpointSpec::Address(crate::VirtualAddress::new(0x1000));

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Control(ControlRequest::Advance {
                process_id,
                stop_id: stop,
                context,
                frame,
                spec: spec.clone(),
                scope: crate::protocol::ResumeScope::Process(process_id),
                exception: crate::ExceptionDisposition::Pass,
                reply,
            }))
            .preempts_inspection()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Control(ControlRequest::Jump {
                process_id,
                stop_id: stop,
                context,
                spec,
                reply,
            }))
            .preempts_inspection()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Inspect(InspectRequest::Tasks {
                stop_id: stop,
                from: None,
                limit: 16,
                program_only: false,
                reply,
            }))
            .reads_one_stop()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Inspect(InspectRequest::StepTargets {
                stop_id: stop,
                context,
                reply,
            }))
            .reads_one_stop()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Control(ControlRequest::ResolveWatchTarget {
                stop_id: stop,
                context,
                frame,
                expression: crate::Expression::parse("x").expect("expr"),
                reply,
            }))
            .reads_one_stop()
        );
    }
}
