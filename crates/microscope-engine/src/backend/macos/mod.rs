//! macOS arm64 backend.
//!
//! Host OS queries live here via [`sys`]; live Mach debugging (Phase 4),
//! Mach sampling (Phase 5), and Mach syscall stub breakpoints (Phase 8) plug
//! into this module cleanly without introducing `unsafe` outside [`sys`].

mod agent_files;
pub mod bpf;
mod debug;
mod debug_handler;
pub(crate) mod debug_modules;
#[cfg(test)]
mod debug_tests;
pub(crate) mod dyld;
pub(crate) mod exceptions;
mod group;
pub mod perf;
pub(crate) mod posix;
#[cfg(test)]
mod runtime_tests;
pub(crate) mod sampler;
#[cfg(test)]
mod sampler_tests;
pub(crate) mod sys;
#[cfg(test)]
mod sys_tests;
pub mod syscalls;
pub(crate) mod task;
#[cfg(test)]
mod task_tests;
pub(crate) mod threads;
pub(crate) mod tid_map;
pub mod types;
pub mod wire;

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::watch;

use crate::backend::{ControllerChannels, Executable};
use crate::debug_info::DebugInfo;
use crate::group::following as group_following;
use crate::{Error, ModuleImage, NameMatch, NamedProcess, ProcessId, Result};

pub use sys::{
    ProcessSummary, ProcessTaskStats, hostname, list_listening_loopback_sockets,
    list_listening_tcp_ports, os_product_version, process_task_stats,
};

#[must_use]
pub fn list_user_processes() -> Vec<ProcessSummary> {
    let uid = sys::effective_uid();
    sys::list_all_pids()
        .into_iter()
        .filter_map(sys::proc_bsd_summary)
        .filter(|p| p.uid == uid)
        .collect()
}

pub const LIVE_DEBUG_UNAVAILABLE: &str =
    "live macOS debugging is not yet enabled in this build (lands in Phase 4)";
pub const LIVE_PROFILE_UNAVAILABLE: &str =
    "live macOS profiling is not yet enabled in this build (lands in Phase 5)";

pub enum ControllerJoin {
    Thread(JoinHandle<()>),
}

impl ControllerJoin {
    pub fn join(self) -> std::result::Result<(), ()> {
        match self {
            Self::Thread(thread) => thread.join().map_err(|_| ()),
        }
    }
}

pub struct GroupBackend {
    pub notices: tokio::sync::mpsc::UnboundedReceiver<group_following::GroupNotice>,
}

impl GroupBackend {
    pub fn join(self) -> std::result::Result<(), ()> {
        Ok(())
    }
}

pub fn spawn_controller(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
) -> Result<(watch::Receiver<Arc<ModuleImage>>, ControllerJoin)> {
    let backend = debug::MacosDebugBackend::open();
    let program = watch::Sender::new(Arc::clone(&debug_info.image));
    let current = program.subscribe();
    let handle = std::thread::Builder::new()
        .name("microscope-macos".into())
        .spawn(move || {
            let mut controller = crate::control::Controller::new(
                crate::control::SessionLease::detached(),
                executable,
                debug_info,
                channels,
                program,
                backend,
            );
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while let Some(message) = controller.next_message(true) {
                    if !controller.handle_message(message) {
                        break;
                    }
                }
            }));
            if run.is_err() {
                controller.release_after_panic();
            }
        })
        .map_err(|error| Error::internal(format!("failed to spawn controller thread: {error}")))?;
    Ok((current, ControllerJoin::Thread(handle)))
}

pub fn spawn_group(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
    policy: crate::FollowPolicy,
    capacity: group_following::Capacity,
) -> Result<(
    watch::Receiver<Arc<ModuleImage>>,
    ControllerJoin,
    GroupBackend,
)> {
    let program = watch::Sender::new(Arc::clone(&debug_info.image));
    let current = program.subscribe();
    let follows = policy.mode != crate::FollowMode::None;
    let following = Arc::new(group_following::Following::new(group_following::Policy {
        policy,
        launched: Some(executable.identity.inode),
    }));
    let (tx, notices) = tokio::sync::mpsc::unbounded_channel();
    let hub = if follows {
        Some(group::MacosGroupHub::new(
            Arc::clone(&following),
            tx,
            capacity,
            executable.debug_files.clone(),
        )?)
    } else {
        None
    };
    let backend = debug::MacosDebugBackend::open_with_group(hub);
    let handle = std::thread::Builder::new()
        .name("microscope-macos-group".into())
        .spawn(move || {
            let mut controller = crate::control::Controller::new(
                crate::control::SessionLease::detached(),
                executable,
                debug_info,
                channels,
                program,
                backend,
            );
            if follows {
                group_following::join_group(
                    &mut controller,
                    group_following::Membership {
                        following,
                        root: true,
                        parent: None,
                        settings_taken: 0,
                    },
                );
            }
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while let Some(message) = controller.next_message(true) {
                    if !controller.handle_message(message) {
                        break;
                    }
                }
            }));
            if run.is_err() {
                controller.release_after_panic();
            }
        })
        .map_err(|error| Error::internal(format!("failed to spawn group thread: {error}")))?;
    Ok((
        current,
        ControllerJoin::Thread(handle),
        GroupBackend { notices },
    ))
}

pub fn trace_on_exec(_command: &mut std::process::Command) {}

#[must_use]
pub fn process_path(pid: u32) -> Option<PathBuf> {
    sys::process_path(pid)
}

#[must_use]
pub fn process_start_time(pid: i32) -> Option<u64> {
    sys::process_start_time(pid)
}

#[must_use]
pub fn process_exited(process: crate::model::Pid) -> bool {
    sys::process_exited(process.get())
}

#[must_use]
pub fn thread_start_time(process: crate::model::Pid, _thread: crate::model::Tid) -> Option<u64> {
    i32::try_from(process.get())
        .ok()
        .and_then(sys::process_start_time)
}

pub fn processes_named(name: &str) -> Result<Vec<NamedProcess>> {
    let own = std::process::id();
    let mut found = Vec::new();
    for proc in list_user_processes() {
        if proc.pid == own {
            continue;
        }
        let cmdline = sys::process_args_and_env(proc.pid)
            .map(|(args, _)| args)
            .unwrap_or_default();
        let arguments: Vec<String> = cmdline
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        if let Some(matched) = match_process_name(name, &proc.name, &arguments) {
            found.push(NamedProcess {
                process_id: ProcessId::new(u64::from(proc.pid)),
                command_line: arguments.join(" ").into(),
                matched,
            });
        }
    }
    found.sort_unstable_by_key(|process| process.process_id.get());
    Ok(found)
}

fn match_process_name(name: &str, command: &str, arguments: &[String]) -> Option<NameMatch> {
    if name.is_empty() {
        return None;
    }
    if command == name {
        return Some(NameMatch::Command);
    }
    let (first, rest) = arguments.split_first()?;
    if first.contains(char::is_whitespace) {
        let first_word = first.split_whitespace().next().map(file_name);
        return (first == name || first_word.as_deref() == Some(name)).then_some(NameMatch::Title);
    }
    if file_name(first) == name {
        return Some(NameMatch::Program);
    }
    rest.iter()
        .filter(|arg| !arg.starts_with('-'))
        .any(|arg| file_name(arg) == name)
        .then_some(NameMatch::Script)
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub fn running_thread_pointers(pid: u32) -> std::result::Result<Vec<(u64, u64)>, String> {
    let task = if let Some(live) = task::lookup_live_task(pid) {
        live
    } else {
        Arc::new(task::MacosTask::attach_pid(pid).map_err(|_| task::classify_pid_refusal(pid))?)
    };
    let listed = threads::list_threads(&task).map_err(|e| e.to_string())?;
    Ok(listed
        .into_iter()
        .map(|t| (t.thread_id, t.tsd_base))
        .collect())
}

#[must_use]
pub fn target_thread_ids(
    _process: u32,
    threads: &[crate::ThreadId],
) -> Vec<(crate::ThreadId, crate::runtime_model::TargetThreadId)> {
    threads
        .iter()
        .filter_map(|&tid| Some((tid, crate::runtime_model::TargetThreadId::new(tid.get())?)))
        .collect()
}

#[must_use]
pub fn target_thread_id(
    _process: u32,
    thread: u64,
) -> Option<crate::runtime_model::TargetThreadId> {
    crate::runtime_model::TargetThreadId::new(thread)
}

#[must_use]
pub fn capture_thread_id(process: u32, thread: crate::ThreadId) -> Option<u32> {
    if let Some(map) = tid_map::lookup_tid_map(process)
        && let Some(tid) = map.get(thread.get())
    {
        return Some(tid.get());
    }
    u32::try_from(thread.get()).ok()
}

pub fn mapped_kernel_thread_id(host: crate::ThreadId) -> std::result::Result<u32, String> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "matches Darwin secondary capture TID derivation"
    )]
    Ok(capture_thread_id(0, host).unwrap_or((host.get() as u32) | 0x8000_0000))
}

#[must_use]
pub const fn live_memory_pid(process: u32, _thread: u64) -> u32 {
    process
}

pub fn with_system_cached_object<T>(
    path: &str,
    f: impl FnOnce(&object::File<'_>) -> T,
) -> Option<T> {
    debug_modules::system_shared_cache()?.with_image_object(path, f)
}

#[must_use]
pub fn live_process_threads(pid: u32) -> Vec<crate::ThreadId> {
    sys::process_threads(pid)
        .into_iter()
        .map(crate::ThreadId::new)
        .collect()
}

/// Returns `(process_name, [(capture_tid, thread_name)])` for an attached live
/// Darwin process so `Recorder::attached` populates process and thread names
/// without relying on Linux `/proc/{pid}/comm`.
#[must_use]
pub fn attached_process_threads(
    pid: u32,
) -> (Option<String>, Vec<(crate::model::Tid, Option<String>)>) {
    let proc_name = sys::proc_bsd_summary(pid)
        .map(|s| s.name)
        .filter(|n| !n.is_empty())
        .or_else(|| {
            process_path(pid)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .filter(|n| !n.is_empty())
        });

    let ports = if pid == std::process::id() {
        sys::task_threads(&sys::self_task_send_right()).ok()
    } else {
        task::lookup_live_task(pid)
            .or_else(|| task::MacosTask::attach_pid(pid).ok().map(Arc::new))
            .and_then(|t| {
                t.with_port(sys::task_threads)
                    .ok()
                    .and_then(std::result::Result::ok)
            })
    };

    let tid_map =
        tid_map::lookup_tid_map(pid).unwrap_or_else(|| Arc::new(tid_map::DarwinTidMap::new()));
    let mut threads = Vec::new();
    if let Some(ports) = ports {
        for (idx, port) in ports.iter().enumerate() {
            let Ok((darwin_tid, _)) = sys::thread_identifier_info(port) else {
                continue;
            };
            let tid = tid_map.map(pid, darwin_tid, idx == 0);
            let name = sys::thread_extended_name(port).filter(|n| !n.is_empty());
            threads.push((tid, name));
        }
    }
    (proc_name, threads)
}

pub fn process_environ(pid: ProcessId) -> io::Result<Vec<u8>> {
    let raw = u32::try_from(pid.get())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    sys::process_args_and_env(raw).map(|(_, env)| env)
}

pub fn process_cmdline(pid: ProcessId) -> io::Result<Vec<u8>> {
    let raw = u32::try_from(pid.get())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    sys::process_args_and_env(raw).map(|(cmd, _)| cmd)
}

pub fn open_sysroot(path: &Path) -> io::Result<OwnedFd> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_DIRECTORY | sys::O_CLOEXEC)
        .open(path)
        .map(Into::into)
}

/// Safely resolves `recorded` confined within `sysroot_path` on Darwin,
/// interpreting symlinks (including absolute symlinks like `/lib/foo.dylib`)
/// relative to `sysroot_path` and clamping `..` at the sysroot boundary so no
/// component can escape to the host filesystem.
pub fn open_in_sysroot(
    _sysroot_dir: &OwnedFd,
    sysroot_path: &Path,
    recorded: &Path,
) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    use std::path::Component;

    let root = fs::canonicalize(sysroot_path)?;
    let mut current = root.clone();
    let mut queue: std::collections::VecDeque<PathBuf> =
        std::collections::VecDeque::from([recorded.to_path_buf()]);
    let mut symlink_hops = 0_usize;

    while let Some(segment_path) = queue.pop_front() {
        let mut comps = segment_path.components().peekable();
        while let Some(comp) = comps.next() {
            match comp {
                Component::RootDir | Component::Prefix(_) => {
                    current.clone_from(&root);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if current != root && current.starts_with(&root) {
                        let _ = current.pop();
                        if !current.starts_with(&root) {
                            current.clone_from(&root);
                        }
                    }
                }
                Component::Normal(name) => {
                    let next = current.join(name);
                    let meta = fs::symlink_metadata(&next)?;
                    if meta.file_type().is_symlink() {
                        symlink_hops += 1;
                        if symlink_hops > 40 {
                            return Err(io::Error::from_raw_os_error(62)); // ELOOP
                        }
                        let target = fs::read_link(&next)?;
                        let rest: PathBuf = comps.collect();
                        if !rest.as_os_str().is_empty() {
                            queue.push_front(rest);
                        }
                        queue.push_front(target);
                        break;
                    }
                    current = next;
                }
            }
        }
    }

    if !current.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path escapes sysroot",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NOFOLLOW | sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(&current)?;
    Ok((file, current.clone(), current))
}

pub fn open_regular_path(path: &Path) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(path)?;
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok((file, canonical.clone(), canonical))
}

pub fn open_nonblock_read(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(path)
}

pub fn open_nonblock_no_follow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NOFOLLOW | sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(path)
}

pub fn open_fifo_rdwr_nonblock_nofollow(path: &Path) -> io::Result<OwnedFd> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(sys::O_NONBLOCK | sys::O_NOFOLLOW | sys::O_CLOEXEC)
        .open(path)
        .map(Into::into)
}

pub fn validate_private_dir(path: &Path) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_DIRECTORY | sys::O_NOFOLLOW | sys::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    Ok(meta.uid() == sys::effective_uid() && meta.mode() & 0o777 == 0o700)
}

/// Self-pipe wakeup primitive mirroring Linux `eventfd` for the CDP transport.
pub struct WakeSignal {
    reader: io::PipeReader,
    writer: io::PipeWriter,
}

impl WakeSignal {
    pub fn new() -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        sys::set_nonblocking(reader.as_fd())?;
        sys::set_nonblocking(writer.as_fd())?;
        Ok(Self { reader, writer })
    }

    pub fn signal(&self) {
        let mut writer = &self.writer;
        let _ = writer.write(&[1_u8]);
    }

    pub fn drain(&self) {
        let mut reader = &self.reader;
        let mut buf = [0_u8; 64];
        while reader.read(&mut buf).is_ok_and(|n| n > 0) {}
    }

    #[must_use]
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.reader.as_fd()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asleep {
    pub number: u32,
    pub args: [u64; 6],
    pub stack_pointer: u64,
    pub instruction: u64,
    record: Vec<u8>,
}

#[cfg(test)]
impl Asleep {
    pub fn from_record(record: &[u8]) -> Option<Self> {
        let fields: Vec<&[u8]> = record.trim_ascii().split(|byte| *byte == b' ').collect();
        let [number, arguments @ .., stack_pointer, instruction] = fields.as_slice() else {
            return None;
        };
        let decimal = |bytes: &[u8]| -> Option<u64> {
            if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(bytes).ok()?.parse().ok()
        };
        let hex = |field: &[u8]| -> Option<u64> {
            let digits = field.strip_prefix(b"0x")?;
            (!digits.is_empty() && digits.iter().all(u8::is_ascii_hexdigit))
                .then(|| u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok())
                .flatten()
        };
        let number = u32::try_from(decimal(number)?).ok()?;
        if arguments.len() != 6 {
            return None;
        }
        let mut args = [0_u64; 6];
        for (slot, field) in args.iter_mut().zip(arguments) {
            *slot = hex(field)?;
        }
        Some(Self {
            number,
            args,
            stack_pointer: hex(stack_pointer)?,
            instruction: hex(instruction)?,
            record: record.to_vec(),
        })
    }
}

#[derive(Debug)]
pub struct ThreadFiles {
    start: u64,
}

impl ThreadFiles {
    pub fn open(_pid: u32, _tid: u32) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            LIVE_PROFILE_UNAVAILABLE,
        ))
    }

    #[must_use]
    pub const fn start(&self) -> u64 {
        self.start
    }

    #[must_use]
    pub fn live(&self) -> bool {
        false
    }

    pub fn asleep(&self) -> io::Result<Option<Asleep>> {
        Ok(None)
    }

    pub fn switches(&self) -> io::Result<(u64, u64)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            LIVE_PROFILE_UNAVAILABLE,
        ))
    }
}

pub struct RunningTls;

impl RunningTls {
    #[must_use]
    pub const fn new(_pid: u32) -> Self {
        Self
    }

    pub fn address(
        &self,
        _thread_pointer: u64,
        _bias: crate::LoadBias,
        _offset: u64,
    ) -> std::result::Result<u64, String> {
        Err(
            "ELF DTV dynamic TLS offsets do not exist on Mach-O targets (Mach-O uses ThreadLocal::MachOTlv)"
                .to_owned(),
        )
    }
}

#[must_use]
pub fn process_cpu() -> Duration {
    sys::process_cpu()
}

#[must_use]
pub fn thread_cpu() -> Duration {
    sys::thread_cpu()
}

/// Checks whether the current `microscope` process holds the
/// `com.apple.security.cs.debugger` entitlement via `csops(CS_OPS_ENTITLEMENTS_BLOB)`.
///
/// Returns `None` when the entitlement is present, or an actionable remediation
/// message when missing.
#[must_use]
pub fn debugger_entitlement_remediation() -> Option<String> {
    let entitled = sys::csops_entitlements(std::process::id()).is_some_and(|xml| {
        types::plist_has_true_entitlement(&xml, "com.apple.security.cs.debugger")
    });
    if entitled {
        return None;
    }
    let exe = std::env::current_exe().map_or_else(
        |_| "microscope".to_owned(),
        |path| path.display().to_string(),
    );
    Some(format!(
        "this microscope binary is missing the `com.apple.security.cs.debugger` entitlement; \
         PID attach (`task_for_pid`) and Mach debugging may be refused by macOS.\n\
         re-sign it locally with:\n  \
         ./scripts/sign.sh --debugger '{exe}'\n\
         or with Apple's codesign:\n  \
         /usr/bin/codesign --force --sign - --entitlements entitlements.plist '{exe}'"
    ))
}
