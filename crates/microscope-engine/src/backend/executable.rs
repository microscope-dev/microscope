//! OS-neutral executable resolution, `#!` shebang unwrapping, cross-run
//! [`KeptModules`] cache, and controller channel types.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use crate::debug_info::DebugInfo;
use crate::protocol::{ControlRequest, DebuggerEvent, InspectRequest, Request};
use crate::{Error, ProcessId, Result};

#[must_use]
pub fn watchpoint_capabilities() -> crate::protocol::WatchpointCapabilities {
    crate::target::capability::PlatformCapabilities::host().watchpoint_capabilities()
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
    #[must_use]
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

pub fn process_executable_source(process: ProcessId) -> Result<ExecutableSource> {
    let raw = i32::try_from(process.get())
        .ok()
        .filter(|raw| *raw > 0)
        .ok_or(Error::InvalidProcessId(process.get()))?;
    let (proc_exe, display) = super::process_exe_link(raw)?;
    let start_time =
        super::process_start_time(raw).ok_or(Error::ProcessIdentityUnavailable(process.get()))?;

    read_executable_source(&proc_exe, display, Some(start_time))
}

const MAX_INTERPRETERS: usize = 4;

/// Follows `#!` chains up to the kernel's depth limit (`BINPRM_MAX_RECURSION` = 4)
/// so debug info is loaded from the actual binary interpreter while `launch_path` stays the script.
fn script_interpreter(program: &Path) -> Result<PathBuf> {
    let mut current = program.to_owned();

    for _ in 0..=MAX_INTERPRETERS {
        if super::HOST_OS == crate::TargetOs::Macos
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

pub(super) fn interpreter_line(path: &Path) -> Result<Option<PathBuf>> {
    use std::io::Read as _;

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

    Ok(word.map(bytes_to_path))
}

/// Resolves `#!/usr/bin/env [-S] <program> [args...]` scripts directly to the
/// target interpreter on `PATH` so macOS SIP's `/usr/bin/env` does not strip
/// `DYLD_INSERT_LIBRARIES`.
pub fn resolve_shebang_env_command(
    script: &Path,
    user_args: &[std::ffi::OsString],
) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    use std::ffi::OsString;
    use std::io::Read as _;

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
            prog = Some(bytes_to_path(word));
        } else {
            extra_args.push(bytes_to_os_string(word));
        }
    }
    let prog = prog?;
    let resolved = program_file(&prog).ok()?.into_owned();
    let mut args = extra_args;
    args.push(script.as_os_str().to_os_string());
    args.extend(user_args.iter().map(OsString::from));
    Some((resolved, args))
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(unix)]
fn bytes_to_os_string(bytes: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::OsStr::from_bytes(bytes).to_os_string()
}

#[cfg(not(unix))]
fn bytes_to_os_string(bytes: &[u8]) -> std::ffi::OsString {
    std::ffi::OsString::from(String::from_utf8_lossy(bytes).into_owned())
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
                        && super::access_executable(candidate)
                })
        })
        .map(Into::into)
        .ok_or_else(|| Error::ProgramNotFound(path.to_owned()))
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
    /// Run-control commands, wait events, and agent timeouts jump ahead of queued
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

    #[must_use]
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

/// Cross-platform summary of a user-owned live process eligible for interactive
/// debugger/profiler attachment (`microscope web` process picker).
#[derive(Debug, Clone, PartialEq)]
pub struct AttachableProcess {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub threads: u32,
    pub rss_bytes: u64,
    /// Share of one CPU used since the process started, in percent (rounded to 0.1%).
    pub cpu_percent: f64,
}

/// Joins NUL-delimited `argv` bytes into a human-readable command line.
#[must_use]
pub fn command_line_from_nul_bytes(bytes: &[u8]) -> String {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses Linux `/proc/<pid>/net/tcp{,6}` lines for `state == 0A` (`TCP_LISTEN`)
/// matching `inodes`. Pure parser kept in OS-neutral code so unit tests run on every OS.
pub fn parse_proc_net_tcp_listen(
    content: &str,
    inodes: &std::collections::BTreeSet<u64>,
    out_ports: &mut std::collections::BTreeSet<u16>,
) {
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local_addr), Some(state), Some(ino_str)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            continue;
        };
        if !state.eq_ignore_ascii_case("0A") {
            continue;
        }
        let Ok(ino) = ino_str.parse::<u64>() else {
            continue;
        };
        if !inodes.contains(&ino) {
            continue;
        }
        if let Some((_, hex_port)) = local_addr.rsplit_once(':')
            && let Ok(port) = u16::from_str_radix(hex_port, 16)
            && port > 0
        {
            out_ports.insert(port);
        }
    }
}
