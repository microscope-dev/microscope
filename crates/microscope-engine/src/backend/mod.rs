#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("microscope currently supports only Linux x86-64");

#[doc(hidden)]
pub mod linux;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use crate::debug_info::DebugInfo;
use crate::protocol::{CoreDumpOptions, DebuggerEvent, Request};
use crate::{Error, ProcessId, Result};

pub use linux::ControllerJoin;
pub use linux::PostMortemSession;
pub use linux::RunningTls;
pub use linux::bpf;
pub use linux::perf;
pub use linux::program_runtime;
pub(crate) use linux::reaped;
pub use linux::resume_address;
pub use linux::syscalls as syscall_engines;
pub use linux::trace_on_exec;
pub use linux::{Asleep, ThreadFiles};
pub use linux::{Capacity, GroupBackend, GroupNotice, Joined, Started, spawn_group};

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
            c_library: linux::CLibrary::of_executable(&self.data),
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

    c_library: linux::CLibrary,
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
        debug_files: crate::debug_info::DebugFileSearch::default(),
    })
}

pub fn thread_start_time(process: crate::model::Pid, thread: crate::model::Tid) -> Option<u64> {
    linux::thread_start_time(process, thread)
}

pub fn process_exited(process: crate::model::Pid) -> bool {
    linux::process_exited(process)
}

pub fn process_start_time(process: i32) -> Option<u64> {
    linux::process_start_time(process)
}

pub enum ControllerMessage {
    Request(Request),
    Wait(linux::WaitEvent),
    AgentTimeout,

    Inspector(linux::InspectorMessage),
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
                    Request::Continue { .. }
                        | Request::Step { .. }
                        | Request::Advance { .. }
                        | Request::Jump { .. }
                        | Request::Pause { .. }
                        | Request::Kill { .. }
                        | Request::Terminate { .. }
                        | Request::Shutdown { .. }
                )
        )
    }

    pub(crate) const fn reads_one_stop(&self) -> bool {
        matches!(
            self,
            Self::Request(
                Request::Variables { .. }
                    | Request::Evaluate {
                        mode: crate::EvaluationMode::Read,
                        ..
                    }
                    | Request::ExpressionType { .. }
                    | Request::ExplainView { .. }
                    | Request::RecordKernels { .. }
                    | Request::Dereference { .. }
                    | Request::ValueChildren { .. }
                    | Request::VisualizerInputs { .. }
                    | Request::Numbers { .. }
                    | Request::Backtrace { .. }
                    | Request::Registers { .. }
                    | Request::ReadMemory { .. }
                    | Request::Disassemble { .. }
                    | Request::DescribeAddress { .. }
                    | Request::StoppedLocation { .. }
                    | Request::Tasks { .. }
                    | Request::StepTargets { .. }
                    | Request::ResolveWatchTarget { .. }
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

pub fn spawn_controller(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
) -> Result<(
    tokio::sync::watch::Receiver<Arc<crate::ModuleImage>>,
    ControllerJoin,
)> {
    linux::spawn_controller(executable, debug_info, channels)
}

pub fn open_core(
    options: &CoreDumpOptions,
    channels: ControllerChannels,
) -> Result<PostMortemSession> {
    linux::open_core(options, channels)
}

pub fn processes_named(name: &str) -> Result<Vec<crate::NamedProcess>> {
    linux::processes_named(name)
}

pub fn signal_named(name: &str) -> Option<u64> {
    linux::Signal::named(name).map(linux::Signal::code)
}

pub fn signal_name(code: u64) -> Option<String> {
    linux::Signal::from_code(code).map(linux::Signal::name)
}

pub fn signal_codes() -> impl Iterator<Item = u64> {
    linux::Signal::all().map(linux::Signal::code)
}

pub fn running_thread_pointers(pid: u32) -> std::result::Result<Vec<(u32, u64)>, String> {
    linux::running_thread_pointers(pid)
}

pub fn target_thread_ids(
    process: u32,
    threads: &[u32],
) -> Vec<(u32, crate::runtime_model::TargetThreadId)> {
    linux::target_thread_ids(process, threads)
}

pub fn target_thread_id(process: u32, thread: u32) -> Option<crate::runtime_model::TargetThreadId> {
    linux::target_thread_id(process, thread)
}

pub fn watchpoint_capabilities() -> crate::WatchpointCapabilities {
    linux::watchpoint_capabilities()
}

#[doc(hidden)]
pub fn fuzz_core_dump(data: &[u8]) {
    linux::fuzz_core_dump(data);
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
            ControllerMessage::Request(Request::Advance {
                process_id,
                stop_id: stop,
                context,
                frame,
                spec: spec.clone(),
                scope: crate::protocol::ResumeScope::Process(process_id),
                exception: crate::ExceptionDisposition::Pass,
                reply,
            })
            .preempts_inspection()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Jump {
                process_id,
                stop_id: stop,
                context,
                spec,
                reply,
            })
            .preempts_inspection()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::Tasks {
                stop_id: stop,
                from: None,
                limit: 16,
                program_only: false,
                reply,
            })
            .reads_one_stop()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::StepTargets {
                stop_id: stop,
                context,
                reply,
            })
            .reads_one_stop()
        );

        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            ControllerMessage::Request(Request::ResolveWatchTarget {
                stop_id: stop,
                context,
                frame,
                expression: crate::Expression::parse("x").expect("expr"),
                reply,
            })
            .reads_one_stop()
        );
    }
}
