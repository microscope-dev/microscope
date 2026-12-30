#![allow(dead_code, reason = "each test crate uses a subset of the harness")]

pub mod flight_recordings;
pub mod held;
mod memory_cap;
pub mod node;
pub mod profile;
pub mod python;
pub mod released;
pub mod truth;

use std::collections::BTreeSet;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{
    Child, ChildStdin, ChildStdout, Command, ExitStatus as ProcessExitStatus, Stdio,
};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use microscope::{
    Backtrace, Breakpoint, BreakpointId, BreakpointSpec, CoreDumpOptions, Debugger, DebuggerEvent,
    DebuggerHandle, ExceptionDisposition, ExecutionId, ExitStatus, LaunchOptions, LineNumber,
    LoadedModuleSnapshot, ProcessId, Program, RegisterRole, RegisterSnapshot, Result, ResumeScope,
    StackFrameId, StateSnapshot, StepKind, StopReason, ThreadId, VirtualAddress, WatchpointId,
};
#[cfg(target_os = "linux")]
use nix::sys::personality::{self, Persona};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub const DEADLINE: Duration = Duration::from_mins(1);

const STOP_CHECK_TIMEOUT: Duration = Duration::from_secs(20);

pub type StopCheck =
    fn(DebuggerHandle) -> Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send>>;

pub fn manifest_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
}

pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "microscope-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));

        std::fs::create_dir_all(&path).expect("create scratch directory");
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

pub fn process_alive(pid: i64) -> bool {
    let Ok(unsigned_pid) = u32::try_from(pid) else {
        return false;
    };
    let Ok(signed_pid) = i32::try_from(pid) else {
        return false;
    };
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(signed_pid), None).is_ok()
        && !microscope::backend::process_exited(microscope::model::Pid::new(unsigned_pid))
}

pub fn corrupt_section(from: &Path, to: &Path, section: &str) {
    use object::{Object as _, ObjectSection as _};
    std::fs::copy(from, to).expect("copy the file");
    let mut data = std::fs::read(to).expect("read the copy");
    let object = object::File::parse(data.as_slice()).expect("an ELF file");

    let (offset, size) = object
        .section_by_name(section)
        .and_then(|section| section.compressed_file_range().ok())
        .map_or_else(
            || panic!("{} has no {section}", from.display()),
            |range| (range.offset, range.compressed_size),
        );

    let start = usize::try_from(offset).expect("an offset");
    let end = start + usize::try_from(size.min(64)).expect("a size");

    data[start..end].fill(0xff);

    std::fs::write(to, data).expect("write the corrupted copy");
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Reaped(pub Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct ExternalProcess {
    child: Option<Child>,
    ready: String,
}

impl ExternalProcess {
    pub fn spawn(path: &Path) -> Self {
        Self::handshake(&mut Command::new(path))
    }

    pub fn spawn_args(path: &Path, args: &[&str]) -> Self {
        Self::handshake(Command::new(path).args(args))
    }

    pub fn exec_gate(program: &Path, arguments: &[&str]) -> Self {
        Self::handshake(
            Command::new("sh")
                .args(["-c", r#"echo READY; read -r line; exec "$@""#, "sh"])
                .arg(program)
                .args(arguments),
        )
    }

    pub fn spawn_command(command: &mut Command) -> Self {
        Self::handshake(command)
    }

    fn handshake(command: &mut Command) -> Self {
        Self::spawn_within(command, DEADLINE)
    }

    pub fn spawn_within(command: &mut Command, timeout: Duration) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {command:?}: {error}"));
        let mut stdout = child.stdout.take().expect("fixture stdout");

        let mut process = Self {
            child: Some(child),
            ready: String::new(),
        };

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            let mut byte = [0];
            let read = loop {
                match std::io::Read::read(&mut stdout, &mut byte) {
                    Ok(0) => break Ok(()),
                    Ok(_) if byte[0] == b'\n' => break Ok(()),
                    Ok(_) => line.push(byte[0]),
                    Err(error) => break Err(error),
                }
            };
            let _ = sender.send(read.map(|()| (line, stdout)));
        });

        let program = command.get_program().to_string_lossy();
        let (line, stdout) = match receiver.recv_timeout(timeout) {
            Ok(read) => read.unwrap_or_else(|error| panic!("read {program}'s readiness: {error}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("{program} printed no readiness line within {timeout:?}")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("reading {program}'s readiness panicked")
            }
        };
        let ready = String::from_utf8_lossy(&line).into_owned();
        assert!(
            ready.starts_with("READY"),
            "{program} printed {ready:?}, not its readiness line"
        );

        process
            .child
            .as_mut()
            .expect("the fixture")
            .stdout
            .replace(stdout);
        process.ready = ready;
        process
    }

    pub fn spawn_running(path: &Path) -> Self {
        Self::spawn_running_args(path, &[])
    }

    pub fn spawn_running_args(path: &Path, args: &[&str]) -> Self {
        let child = Command::new(path)
            .args(args)
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {}: {error}", path.display()));

        let process = Self {
            child: Some(child),
            ready: String::new(),
        };

        let image = std::fs::canonicalize(path).expect("canonical fixture path");
        let pid = process.process_id().get();
        let deadline = Instant::now() + DEADLINE;

        #[cfg(target_os = "linux")]
        while std::fs::read_link(format!("/proc/{pid}/exe")).ok().as_ref() != Some(&image)
            || !std::fs::read_to_string(format!("/proc/{pid}/maps"))
                .is_ok_and(|maps| maps.contains("/libc.so"))
        {
            assert!(
                Instant::now() < deadline,
                "{} did not start",
                path.display()
            );
            std::thread::yield_now();
        }
        #[cfg(not(target_os = "linux"))]
        while u32::try_from(pid)
            .ok()
            .and_then(microscope::backend::process_path)
            .and_then(|p| std::fs::canonicalize(p).ok())
            .as_ref()
            != Some(&image)
        {
            assert!(
                Instant::now() < deadline,
                "{} did not start",
                path.display()
            );
            std::thread::yield_now();
        }

        process
    }

    pub fn ready_line(&self) -> &str {
        &self.ready
    }

    pub fn process_id(&self) -> ProcessId {
        ProcessId::new(u64::from(self.child.as_ref().expect("live child").id()))
    }

    pub async fn attach(&self) -> Debugger {
        timeout(DEADLINE, Debugger::attach(self.process_id()))
            .await
            .expect("attach timed out")
            .expect("attach debugger")
    }

    pub fn release(&mut self) {
        self.child
            .as_mut()
            .expect("live child")
            .stdin
            .as_mut()
            .expect("fixture stdin")
            .write_all(b"x")
            .expect("release fixture");
    }

    pub fn take_stdin(&mut self) -> ChildStdin {
        self.child
            .as_mut()
            .and_then(|child| child.stdin.take())
            .expect("fixture stdin")
    }

    pub fn take_stdout(&mut self) -> ChildStdout {
        self.child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .expect("fixture stdout")
    }

    pub fn reaped(mut self) {
        drop(self.child.take());
    }

    pub fn wait(mut self) -> ProcessExitStatus {
        self.child
            .take()
            .expect("live child")
            .wait()
            .expect("reap fixture")
    }
}

impl Drop for ExternalProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

const LOADED_FIXTURES: usize = 2;

fn loaded_fixture(path: &Path) -> Program {
    static LOADED: Mutex<Vec<(PathBuf, Program)>> = Mutex::new(Vec::new());
    assert!(
        path.exists(),
        "missing test fixture {}; run `just build-test-programs`",
        path.display()
    );

    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(index) = loaded.iter().position(|(loaded, _)| loaded == path) {
        let entry = loaded.remove(index);
        let program = entry.1.clone();
        loaded.push(entry);
        return program;
    }

    let program = Program::load(path, &microscope::DebugFileOptions::default())
        .unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()));

    if loaded.len() == LOADED_FIXTURES {
        loaded.remove(0);
    }

    loaded.push((path.to_owned(), program.clone()));
    program
}

/// Attaches `microscope debug` to `process`, continues it if `running`, and
/// kills the debugger with `SIGKILL`.
#[cfg(target_os = "linux")]
pub fn attach_and_kill_debugger(process: ProcessId, running: bool) {
    let mut debugger = Reaped(
        Command::new(microscope_bin())
            .args(["debug", "--no-config", "-p", &process.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the debugger"),
    );

    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(
        debugger.0.stdout.take().expect("the debugger's output"),
    ));
    assert!(
        lines.any(|line| line.is_ok_and(|line| line.contains("attached to"))),
        "the debugger did not attach"
    );

    if running {
        let mut stdin = debugger.0.stdin.as_ref().expect("the debugger's input");
        writeln!(stdin, "continue").expect("continue");
        wait_until("the attached process runs", || !stopped_by_tracer(process));
    }

    debugger.0.kill().expect("kill the debugger");
    debugger.0.wait().expect("reap the debugger");
}

#[cfg(target_os = "linux")]
fn stopped_by_tracer(process: ProcessId) -> bool {
    std::fs::read_to_string(format!("/proc/{process}/stat"))
        .expect("the process is alive")
        .rsplit_once(") ")
        .is_some_and(|(_, state)| state.starts_with('t'))
}

/// Where `process`'s code in memory differs from the files it was mapped from.
#[cfg(target_os = "linux")]
pub fn patched_code(process: ProcessId) -> Vec<String> {
    use std::os::unix::fs::FileExt as _;

    let memory = std::fs::File::open(format!("/proc/{process}/mem")).expect("open its memory");
    let maps = std::fs::read_to_string(format!("/proc/{process}/maps")).expect("read its maps");
    let mut patched = Vec::new();

    for line in maps.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [range, permissions, offset, _, _, path] = fields[..] else {
            continue;
        };
        if !permissions.contains('x') || !path.starts_with('/') {
            continue;
        }

        let hex = |text| u64::from_str_radix(text, 16).expect("a hexadecimal number");
        let (start, end) = range.split_once('-').expect("a range");
        let (start, end, offset) = (hex(start), hex(end), hex(offset));

        let mut file = std::fs::read(path).expect("read a mapped file");
        file.drain(..usize::try_from(offset).expect("an offset").min(file.len()));
        file.truncate(usize::try_from(end - start).expect("a size"));
        let mut mapped = vec![0; file.len()];
        memory
            .read_exact_at(&mut mapped, start)
            .expect("read mapped code");

        let differs = |at: &usize| file[*at] != mapped[*at];
        patched.extend(
            (0..file.len())
                .filter(differs)
                .map(|at| format!("{path}+{:#x}", offset + at as u64)),
        );
    }

    patched
}

pub struct Scenario {
    name: String,
    debugger: Option<Debugger>,
    handle: DebuggerHandle,
    events: broadcast::Receiver<DebuggerEvent>,
    transcript: Vec<String>,

    process_ids: Vec<ProcessId>,
    last_revision: u64,
    last_exit: Option<ExitStatus>,
    stop_check: Option<StopCheck>,
    default_args: Vec<std::ffi::OsString>,
}

impl Scenario {
    pub fn new(name: impl Into<String>, fixture: impl AsRef<Path>) -> Self {
        Self::with_debug_files(name, fixture, &microscope::DebugFileOptions::default())
    }

    pub fn with_debug_files(
        name: impl Into<String>,
        fixture: impl AsRef<Path>,
        debug_files: &microscope::DebugFileOptions,
    ) -> Self {
        let name = name.into();
        let fixture = fixture.as_ref();
        assert!(
            fixture.exists(),
            "missing test fixture {}; run `just build-test-programs`",
            fixture.display()
        );

        let debugger =
            Debugger::new_with(fixture, debug_files).expect("initialize debugger scenario");

        Self::from_debugger(name, debugger)
    }

    pub fn launch(fixture: &str) -> Self {
        Self::for_fixture(fixture, Self::fixture(fixture))
    }

    pub fn launch_mode(fixture: &str, mode: &str) -> Self {
        Self::for_fixture(format!("{fixture}:{mode}"), Self::fixture(fixture)).with_args(&[mode])
    }

    #[must_use]
    pub fn with_args(mut self, args: &[&str]) -> Self {
        self.default_args = args.iter().map(std::ffi::OsString::from).collect();
        self
    }

    pub fn for_fixture(name: impl Into<String>, fixture: impl AsRef<Path>) -> Self {
        let debugger = Debugger::for_program(loaded_fixture(fixture.as_ref()))
            .expect("initialize debugger scenario");
        Self::from_debugger(name.into(), debugger)
    }

    pub fn open_core(name: impl Into<String>, options: &CoreDumpOptions) -> Self {
        let name = name.into();
        assert!(
            options.core.exists(),
            "missing core fixture {}; run `just build-test-programs`",
            options.core.display()
        );

        let debugger = Debugger::open_core(options).unwrap_or_else(|error| {
            panic!(
                "scenario '{name}' could not open {}: {error}",
                options.core.display()
            )
        });

        Self::from_debugger(name, debugger)
    }

    pub fn attached(name: impl Into<String>, debugger: Debugger) -> Self {
        Self::from_debugger(name.into(), debugger)
    }

    fn from_debugger(name: String, debugger: Debugger) -> Self {
        let handle = debugger.handle();
        let events = handle.subscribe();
        flight_recordings::watch_scenarios();

        Self {
            name,
            debugger: Some(debugger),
            handle,
            events,
            transcript: Vec::new(),
            process_ids: Vec::new(),
            last_revision: 0,
            last_exit: None,
            stop_check: None,
            default_args: Vec::new(),
        }
    }

    #[must_use]
    pub fn checking_stops(mut self, check: StopCheck) -> Self {
        self.stop_check = Some(check);
        self
    }

    pub fn fixture(name: &str) -> PathBuf {
        manifest_dir().join("build/test-programs").join(name)
    }

    pub const fn handle(&self) -> &DebuggerHandle {
        &self.handle
    }

    pub const fn last_revision(&self) -> u64 {
        self.last_revision
    }

    pub async fn add_breakpoint(&mut self, name: &str) -> Breakpoint {
        self.add_breakpoint_spec(BreakpointSpec::Function(name.to_owned()))
            .await
    }

    pub async fn bp(&mut self, name: &str) -> Breakpoint {
        self.add_breakpoint(name).await
    }

    pub async fn run_to(&mut self, name: &str) -> StopReason {
        let bp = self.add_breakpoint(name).await;
        let reason = self.run_to_stop().await;
        assert!(
            matches!(&reason, StopReason::Breakpoint { hits, .. } if hits.iter().any(|h| h.breakpoint == bp.id)),
            "scenario '{}': expected stop at breakpoint {name} ({}), got {reason:?}",
            self.name,
            bp.id
        );
        reason
    }

    pub async fn run_to_line(&mut self, path: &str, line: u64) -> StopReason {
        let bp = self.add_source_breakpoint(path, line).await;
        let reason = self.run_to_stop().await;
        assert!(
            matches!(&reason, StopReason::Breakpoint { hits, .. } if hits.iter().any(|h| h.breakpoint == bp.id)),
            "scenario '{}': expected stop at {path}:{line} ({}), got {reason:?}",
            self.name,
            bp.id
        );
        reason
    }

    pub async fn vars(&self) -> Vec<microscope::Variable> {
        self.operation("variables", self.handle.variables())
            .await
            .variables
            .to_vec()
    }

    pub async fn eval(&self, text: &str) -> microscope::Evaluation {
        let expression =
            microscope::Expression::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"));
        self.operation(text, self.handle.evaluate(&expression))
            .await
    }

    pub async fn eval_val(&self, text: &str) -> EvaluatedValue {
        evaluate_value(self, text).await
    }

    pub async fn eval_i64(&self, text: &str) -> i64 {
        let v = evaluate_value(self, text).await.signed();
        i64::try_from(v).unwrap_or_else(|_| panic!("`{text}` value {v} does not fit i64"))
    }

    pub async fn eval_i128(&self, text: &str) -> i128 {
        evaluate_value(self, text).await.signed()
    }

    pub async fn bt(&self) -> Backtrace {
        self.operation("backtrace", self.handle.backtrace()).await
    }

    pub async fn step(&mut self, kind: StepKind) -> StopReason {
        let reason = self.step_to_stop(kind).await;
        assert_eq!(
            reason,
            StopReason::Step { kind },
            "scenario '{}': expected {kind:?} step stop",
            self.name
        );
        reason
    }

    pub async fn add_source_breakpoint(&mut self, path: &str, line: u64) -> Breakpoint {
        self.add_breakpoint_spec(BreakpointSpec::Source {
            path: PathBuf::from(path),
            line: LineNumber::new(line).expect("scenario source line is one-based"),
        })
        .await
    }

    pub async fn add_file_function_breakpoint(&mut self, path: &str, function: &str) -> Breakpoint {
        self.add_breakpoint_spec(BreakpointSpec::FileFunction {
            path: PathBuf::from(path),
            function: function.to_owned(),
        })
        .await
    }

    pub async fn add_breakpoint_spec(&mut self, spec: BreakpointSpec) -> Breakpoint {
        let description = format!("{spec:?}");
        self.transcript
            .push(format!("request: break {description}"));

        let result = self
            .operation("add breakpoint", self.handle.add_breakpoint(spec))
            .await;

        self.transcript.push(format!("reply: {result:?}"));
        self.drain_events();

        result
    }

    pub async fn remove_breakpoint(&mut self, id: BreakpointId) -> Breakpoint {
        self.transcript.push(format!("request: delete {id}"));

        let result = self
            .operation("remove breakpoint", self.handle.remove_breakpoint(id))
            .await;

        self.transcript.push(format!("reply: {result:?}"));
        self.drain_events();

        result
    }

    pub async fn remove_all_breakpoints(&mut self) -> Vec<Breakpoint> {
        self.transcript.push("request: delete all".to_owned());
        let result = self
            .operation(
                "remove all breakpoints",
                self.handle.remove_all_breakpoints(),
            )
            .await;

        self.transcript.push(format!("reply: {result:?}"));
        self.drain_events();

        result.to_vec()
    }

    pub async fn run_to_stop(&mut self) -> StopReason {
        self.run_request(true).await
    }

    pub async fn run_with_to_stop(&mut self, mut options: LaunchOptions) -> StopReason {
        if !self.default_args.is_empty() {
            let mut arguments = self.default_args.clone();
            arguments.extend(options.arguments);
            options.arguments = arguments;
        }
        let task = self.spawn_request(&format!("run {options:?}"), |handle| async move {
            handle.run_with(options).await
        });

        self.wait_for_request(task, "run").await
    }

    pub async fn resume_to_stop(&mut self) -> StopReason {
        self.run_request(false).await
    }

    pub async fn resume_or_run(&mut self) -> StopReason {
        self.run_request(self.process_ids.is_empty()).await
    }

    pub async fn resume_with_exception(&mut self, disposition: ExceptionDisposition) -> StopReason {
        let task = self.spawn_request(
            &format!("continue {disposition:?}"),
            move |handle| async move { handle.resume_with_exception(disposition).await },
        );

        self.wait_for_request(task, "continue").await
    }

    pub async fn step_to_stop(&mut self, kind: StepKind) -> StopReason {
        let task = self.spawn_request(&format!("step {kind:?}"), move |handle| async move {
            handle.step(kind).await
        });

        self.wait_for_request(task, "step").await
    }

    /// Steps from the line marked `STEP: begin` until the program ends. Every
    /// stop is in `source`, and each line marked `INTO: ` has one, except those
    /// that the compiler `folded` away.
    pub async fn steps_stop_only_in(mut self, source: &str, folded: &[&str]) {
        let text = std::fs::read_to_string(manifest_dir().join(source)).expect("read the program");
        let wanted = (1..)
            .zip(text.lines())
            .filter(|(_, line)| {
                line.split_once(" INTO: ")
                    .is_some_and(|(_, into)| !folded.contains(&into))
            })
            .map(|(number, _)| number)
            .collect::<BTreeSet<u64>>();
        // Go's `-trimpath` keeps only a file and its folder.
        let named = Path::new(source)
            .components()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<PathBuf>();
        let begin = source_line(source, "STEP: begin");
        let breakpoint = self
            .add_source_breakpoint(named.to_str().expect("a UTF-8 path"), begin)
            .await;
        let reason = self
            .run_with_to_stop(LaunchOptions {
                stdout: Some(std::process::Stdio::null()),
                ..LaunchOptions::default()
            })
            .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{reason:?}"
        );
        self.remove_breakpoint(breakpoint.id).await;

        let mut lines = Vec::new();
        let kind = StepKind::IntoSource;
        loop {
            let started = Instant::now();
            let reason = self.step_to_stop(kind).await;
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{}: a slow step after {lines:?}",
                self.name
            );
            if reason == StopReason::Exited(ExitStatus::Code(0)) {
                break;
            }

            let after = format!("{}: after {lines:?}", self.name);
            assert_eq!(reason, StopReason::Step { kind }, "{after}");
            let location = self
                .operation("location", self.handle().current_location())
                .await;
            let at = location.image.source.expect("a line");
            let image = self.handle().module_image();
            let file = image.source_file(at.file).expect("its file");
            assert!(
                file.path.ends_with(&named),
                "{after}: {}:{}",
                file.path.display(),
                at.line
            );
            lines.push(at.line.get());
            assert!(lines.len() < 150, "{after}");
        }

        let missed = wanted
            .iter()
            .filter(|line| !lines.contains(line))
            .collect::<Vec<_>>();
        assert!(
            missed.is_empty(),
            "{}: no stop at {missed:?} in {lines:?}",
            self.name
        );
    }

    pub async fn advance_to_stop(&mut self, spec: BreakpointSpec) -> StopReason {
        let task = self.spawn_request(&format!("advance {spec:?}"), move |handle| async move {
            handle.advance(spec).await
        });

        self.wait_for_request(task, "advance").await
    }

    pub async fn step_into_to_stop(&mut self, call: microscope::VirtualAddress) -> StopReason {
        let task = self.spawn_request(&format!("step into {call}"), move |handle| async move {
            handle.step_into(call).await
        });

        self.wait_for_request(task, "step into").await
    }

    pub async fn jump_to_stop(&mut self, spec: BreakpointSpec) -> StopReason {
        let task = self.spawn_request(&format!("jump {spec:?}"), move |handle| async move {
            handle.jump(spec).await
        });

        self.wait_for_request(task, "jump").await
    }

    pub async fn step_alone_to_stop(&mut self, kind: StepKind) -> StopReason {
        let task = self.spawn_request(&format!("step {kind:?} alone"), move |handle| async move {
            let snapshot = handle.snapshot().await?;
            let (Some(stop), Some(thread), Some(frame)) = (
                snapshot.stop_id,
                snapshot
                    .selected
                    .and_then(microscope::ExecutionContext::as_thread),
                snapshot.selected_frame,
            ) else {
                return Err(microscope::Error::NotStopped);
            };

            let frame = if kind == StepKind::Out {
                frame
            } else {
                StackFrameId::INNERMOST
            };

            let mut events = handle.subscribe();
            let execution = handle
                .start_step(
                    stop,
                    thread,
                    frame,
                    kind,
                    ResumeScope::Thread(thread),
                    ExceptionDisposition::Pass,
                )
                .await?;

            Ok(execution_end(&mut events, execution).await)
        });

        self.wait_for_request(task, "step").await
    }

    pub async fn continue_alone_to_stop(&mut self, thread: ThreadId) -> StopReason {
        let task = self.spawn_request(
            &format!("continue thread {thread} alone"),
            move |handle| async move {
                let stop = handle
                    .snapshot()
                    .await?
                    .stop_id
                    .ok_or(microscope::Error::NotStopped)?;

                let mut events = handle.subscribe();
                let execution = handle
                    .continue_execution(
                        stop,
                        ResumeScope::Thread(thread),
                        ExceptionDisposition::Pass,
                    )
                    .await?;

                Ok(execution_end(&mut events, execution).await)
            },
        );

        self.wait_for_request(task, "continue").await
    }

    pub async fn launch_by_exec_to_stop(
        &mut self,
        process: ProcessId,
        stop_at_entry: bool,
        release: impl FnOnce() + Send + 'static,
    ) -> StopReason {
        let task = self.spawn_request(
            &format!("launch by exec of {process}, stop at entry {stop_at_entry}"),
            move |handle| async move {
                let mut events = handle.subscribe();
                let execution = handle
                    .launch_by_exec(process, stop_at_entry, release)
                    .await?;

                Ok(execution_end(&mut events, execution).await)
            },
        );

        self.wait_for_request(task, "launch by exec").await
    }

    pub async fn start_running(&mut self) -> JoinHandle<Result<StopReason>> {
        let task = self.run_task(true);

        self.wait_for(|event| matches!(event, DebuggerEvent::InferiorContinued { .. }))
            .await;

        task
    }

    pub async fn start_running_with(
        &mut self,
        mut options: LaunchOptions,
    ) -> JoinHandle<Result<StopReason>> {
        if !self.default_args.is_empty() {
            let mut arguments = self.default_args.clone();
            arguments.extend(options.arguments);
            options.arguments = arguments;
        }
        let task = self.spawn_request(&format!("run {options:?}"), |handle| async move {
            handle.run_with(options).await
        });

        self.wait_for(|event| matches!(event, DebuggerEvent::InferiorContinued { .. }))
            .await;

        task
    }

    pub async fn start_launching(&mut self) -> JoinHandle<Result<StopReason>> {
        let task = self.run_task(true);

        self.wait_for(|event| matches!(event, DebuggerEvent::InferiorLaunched { .. }))
            .await;

        task
    }

    pub async fn start_stepping(&mut self, kind: StepKind) -> JoinHandle<Result<StopReason>> {
        let mut task = self.spawn_request(&format!("step {kind:?}"), move |handle| async move {
            handle.step(kind).await
        });

        let refused = tokio::select! {
            _ = self.wait_for(|event| matches!(event, DebuggerEvent::InferiorContinued { .. })) => None,
            ended = &mut task => Some(ended),
        };

        if let Some(ended) = refused {
            self.fail(&format!("step {kind:?} ended unstarted: {ended:?}"));
        }

        task
    }

    pub async fn start_resuming(&mut self) -> JoinHandle<Result<StopReason>> {
        let task = self.run_task(false);

        self.wait_for(|event| matches!(event, DebuggerEvent::InferiorContinued { .. }))
            .await;

        task
    }

    async fn run_request(&mut self, launch: bool) -> StopReason {
        let task = self.run_task(launch);
        self.wait_for_request(task, if launch { "run" } else { "continue" })
            .await
    }

    fn run_task(&mut self, launch: bool) -> JoinHandle<Result<StopReason>> {
        let description = if launch { "run" } else { "continue" };
        let default_args = if launch {
            self.default_args.clone()
        } else {
            Vec::new()
        };
        self.spawn_request(description, move |handle| async move {
            if launch {
                if default_args.is_empty() {
                    handle.run().await
                } else {
                    handle
                        .run_with(LaunchOptions {
                            arguments: default_args,
                            ..LaunchOptions::default()
                        })
                        .await
                }
            } else {
                handle.resume().await
            }
        })
    }

    fn spawn_request<F>(
        &mut self,
        description: &str,
        request: impl FnOnce(DebuggerHandle) -> F,
    ) -> JoinHandle<Result<StopReason>>
    where
        F: Future<Output = Result<StopReason>> + Send + 'static,
    {
        self.drain_events();
        self.transcript.push(format!("request: {description}"));
        tokio::spawn(request(self.handle.clone()))
    }

    async fn wait_for_request(
        &mut self,
        mut task: JoinHandle<Result<StopReason>>,
        operation: &str,
    ) -> StopReason {
        let is_terminal = |event: &DebuggerEvent| {
            matches!(
                event,
                DebuggerEvent::InferiorStopped { .. } | DebuggerEvent::InferiorExited { .. }
            )
        };

        let (event, reply) = tokio::select! {
            event = self.wait_for(is_terminal) => (event, join_request(task).await),
            joined = &mut task => {
                let reply = joined.expect("debugger task panicked");
                if let Err(error) = &reply {
                    self.fail(&format!("{operation} request failed: {error}"));
                }

                (self.wait_for(is_terminal).await, reply)
            }
        };

        let reply = reply
            .unwrap_or_else(|error| self.fail(&format!("{operation} request failed: {error}")));
        self.transcript.push(format!("reply: {reply:?}"));
        self.assert_terminal_event(&event, &reply);

        if let Some(check) = self.stop_check
            && matches!(event, DebuggerEvent::InferiorStopped { .. })
        {
            let checked = timeout(STOP_CHECK_TIMEOUT, check(self.handle.clone()))
                .await
                .unwrap_or_else(|_| {
                    self.fail(&format!("checking the {operation}'s stop timed out"))
                });
            if let Err(problem) = checked {
                self.fail(&format!("after {operation}: {problem}"));
            }
        }

        reply
    }

    pub async fn snapshot(&mut self) -> StateSnapshot {
        let snapshot = self.operation("snapshot", self.handle.snapshot()).await;
        self.transcript.push(format!("snapshot: {snapshot:?}"));
        snapshot
    }

    pub fn drain_pending_events(&mut self) {
        self.drain_events();
    }

    pub async fn operation<T>(&self, name: &str, future: impl Future<Output = Result<T>>) -> T {
        self.attempt(name, future)
            .await
            .unwrap_or_else(|error| self.fail(&format!("{name} failed: {error}")))
    }

    pub async fn attempt<T>(
        &self,
        name: &str,
        future: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        timeout(REQUEST_TIMEOUT, future)
            .await
            .unwrap_or_else(|_| self.fail(&format!("{name} timed out")))
    }

    pub async fn snapshot_until<T: std::fmt::Debug + Send>(
        &self,
        what: &str,
        observe: impl Fn(&StateSnapshot) -> T + Sync,
        done: impl Fn(&T) -> bool + Sync,
    ) {
        let deadline = Instant::now() + DEADLINE;

        loop {
            let snapshot = self.operation("snapshot", self.handle().snapshot()).await;
            let seen = observe(&snapshot);
            if done(&seen) {
                return;
            }

            if Instant::now() >= deadline {
                self.fail(&format!(
                    "timed out waiting until {what}; last saw {seen:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(1)).await; // sleep-ok: poll
        }
    }

    pub async fn wait_for_breakpoint_hits(&self, id: BreakpointId, count: u64) {
        self.snapshot_until(
            &format!("breakpoint {id} has {count} hits"),
            |snapshot| {
                snapshot
                    .breakpoints
                    .iter()
                    .find(|breakpoint| breakpoint.id == id)
                    .expect("breakpoint exists")
                    .hit_count
            },
            |&hits| hits >= count,
        )
        .await;
    }

    pub async fn wait_for_watchpoint_hits(&self, id: WatchpointId, count: u64) {
        self.snapshot_until(
            &format!("watchpoint {id} has {count} hits"),
            |snapshot| {
                snapshot
                    .watchpoints
                    .iter()
                    .find(|watchpoint| watchpoint.id == id)
                    .expect("watchpoint exists")
                    .hit_count
            },
            |&hits| hits >= count,
        )
        .await;
    }

    pub async fn shutdown(mut self) -> Option<ExitStatus> {
        let debugger = self.debugger.take().expect("scenario owns debugger");
        self.operation("shutdown", debugger.shutdown()).await;
        self.drain_events();
        self.assert_reaped();
        self.last_exit
    }

    async fn wait_for(&mut self, predicate: impl Fn(&DebuggerEvent) -> bool) -> DebuggerEvent {
        loop {
            let event = timeout(DEADLINE, self.events.recv())
                .await
                .unwrap_or_else(|_| self.fail("event timeout"))
                .unwrap_or_else(|error| self.fail(&format!("event stream failed: {error}")));
            self.record_event(&event);

            if predicate(&event) {
                return event;
            }
        }
    }

    fn drain_events(&mut self) {
        loop {
            match self.events.try_recv() {
                Ok(event) => self.record_event(&event),
                Err(broadcast::error::TryRecvError::Lagged(count)) => {
                    self.transcript
                        .push(format!("transcript skipped {count} lagged events"));
                }
                Err(_) => return,
            }
        }
    }

    fn record_event(&mut self, event: &DebuggerEvent) {
        self.transcript.push(format!("event: {event:?}"));

        let revision = event.revision();
        if revision < self.last_revision {
            self.fail(&format!(
                "event revision moved backward from {} to {revision}",
                self.last_revision
            ));
        }

        self.last_revision = revision;
        if let DebuggerEvent::InferiorLaunched { process_id, .. } = event {
            self.process_ids.push(*process_id);
        }

        if let DebuggerEvent::InferiorExited { status, .. } = event {
            self.last_exit = Some(status.clone());
        }
    }

    fn assert_terminal_event(&self, event: &DebuggerEvent, reply: &StopReason) {
        let matches = match (event, reply) {
            (DebuggerEvent::InferiorStopped { reason, .. }, reply) => reason == reply,
            (DebuggerEvent::InferiorExited { status, .. }, StopReason::Exited(reply_status)) => {
                status == reply_status
            }
            _ => false,
        };

        if !matches {
            self.fail(&format!("event {event:?} did not match reply {reply:?}"));
        }
    }

    fn assert_reaped(&self) {
        for process_id in &self.process_ids {
            if let Ok(raw) = u32::try_from(process_id.get())
                && !microscope::backend::process_exited(microscope::model::Pid::new(raw))
            {
                self.fail(&format!("inferior {process_id} was not reaped"));
            }
        }
    }

    fn fail(&self, message: &str) -> ! {
        panic!(
            "scenario '{}' failed: {message}\ntranscript:\n{}",
            self.name,
            self.transcript.join("\n")
        )
    }
}

pub fn assert_probes_read(profile: &microscope::profiler::Profile) {
    let unread = profile.probe_counts().unread;
    assert!(
        unread == 0,
        "{unread} modules' instrumentation went unread: {:?}",
        profile.probe_problems()
    );
}

pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;

    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
    }
}

#[cfg(target_os = "linux")]
pub fn wait_for_system_call(process: ProcessId, number: u64) {
    let path = format!("/proc/{process}/syscall");

    wait_until(&format!("{process} is in system call {number}"), || {
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path}: {error}"));
        text.split_whitespace().next() == Some(&number.to_string())
    });
}

#[cfg(target_os = "linux")]
pub fn signal_thread(process: ProcessId, thread: microscope::ThreadId, signal: nix::libc::c_int) {
    let (Ok(process), Ok(thread)) = (
        nix::libc::pid_t::try_from(process.get()),
        nix::libc::pid_t::try_from(thread.get()),
    ) else {
        panic!("{process} or {thread} is no Linux process id");
    };

    #[allow(unsafe_code, reason = "the C library has no wrapper for tgkill")]
    // SAFETY: tgkill takes three integers, passed as the `long`s the
    // variadic call reads, and touches no memory of ours.
    let sent = unsafe {
        nix::libc::syscall(
            nix::libc::SYS_tgkill,
            nix::libc::c_long::from(process),
            nix::libc::c_long::from(thread),
            nix::libc::c_long::from(signal),
        )
    };

    assert_eq!(
        sent,
        0,
        "tgkill {process} {thread}: {}",
        std::io::Error::last_os_error()
    );
}

pub fn breakpoint_address(reason: &StopReason) -> VirtualAddress {
    match reason {
        StopReason::Breakpoint {
            address: Some(address),
            ..
        } => *address,
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }
}

pub fn register_u64(registers: &RegisterSnapshot, role: RegisterRole) -> u64 {
    let value = registers
        .registers
        .iter()
        .find(|value| value.register.role == Some(role))
        .unwrap_or_else(|| panic!("missing {role:?} register"));

    let bytes = value
        .bytes
        .as_deref()
        .unwrap_or_else(|| panic!("{} was not saved", value.register.name));

    u64::from_le_bytes(
        bytes
            .try_into()
            .unwrap_or_else(|_| panic!("{} was not 64 bits", value.register.name)),
    )
}

pub fn frame_modules(
    trace: &Backtrace,
    modules: &LoadedModuleSnapshot,
) -> Vec<(String, Option<String>)> {
    trace
        .frames
        .iter()
        .map(|frame| {
            let module = frame.module.map_or_else(
                || "?".to_owned(),
                |id| {
                    modules
                        .modules
                        .iter()
                        .find(|record| record.module.id == id)
                        .and_then(|record| record.path.file_name())
                        .map_or_else(
                            || panic!("frame names unknown module {id:?}"),
                            |name| name.to_string_lossy().into_owned(),
                        )
                },
            );

            let function = frame
                .function
                .as_ref()
                .map(|function| function.name.to_string());
            (module, function)
        })
        .collect()
}

pub fn position_of(frames: &[(String, Option<String>)], module: &str, function: &str) -> usize {
    frames
        .iter()
        .position(|(frame_module, name)| {
            frame_module == module && name.as_deref() == Some(function)
        })
        .unwrap_or_else(|| panic!("no {module}:{function} frame in {frames:#?}"))
}

pub fn source_line(path: &str, marker: &str) -> u64 {
    let text = std::fs::read_to_string(manifest_dir().join(path))
        .unwrap_or_else(|error| panic!("read {path}: {error}"));

    let index = text
        .lines()
        .position(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("{path} has no line containing {marker:?}"));

    u64::try_from(index + 1).expect("line fits u64")
}

pub fn line_number(path: &Path, marker: &str) -> LineNumber {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let index = text
        .lines()
        .position(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("{} has no line containing {marker:?}", path.display()));
    LineNumber::new(u64::try_from(index + 1).expect("line fits u64")).expect("one-based line")
}

pub fn line_u32(path: &Path, marker: &str) -> u32 {
    u32::try_from(line_number(path, marker).get()).expect("line fits u32")
}

/// Declares one `#[test]` or `#[tokio::test]` function per version/variant so
/// `cargo nextest` runs each matrix entry as an independent parallel test case.
#[allow(unused_macros, reason = "used by test binaries that include support")]
macro_rules! matrix_test {
    (sync $body:ident => [ $( $suffix:ident => $arg:expr ),* $(,)? ]) => {
        $(
            #[test]
            fn $suffix() {
                $body($arg);
            }
        )*
    };
    (async $body:ident => [ $( $suffix:ident => $arg:expr ),* $(,)? ]) => {
        $(
            #[tokio::test]
            async fn $suffix() {
                $body($arg).await;
            }
        )*
    };
}
#[allow(unused_imports, reason = "re-exported for integration test modules")]
pub(crate) use matrix_test;

#[cfg_attr(not(target_os = "linux"), allow(clippy::missing_const_for_fn))]
pub fn randomize_addresses() {
    #[cfg(target_os = "linux")]
    {
        let persona = personality::get().expect("read this thread's personality");
        personality::set(persona - Persona::ADDR_NO_RANDOMIZE).expect("randomize addresses");
    }
}

async fn join_request(task: JoinHandle<Result<StopReason>>) -> Result<StopReason> {
    timeout(REQUEST_TIMEOUT, task)
        .await
        .expect("debugger task timed out")
        .expect("debugger task panicked")
}

async fn execution_end(
    events: &mut broadcast::Receiver<DebuggerEvent>,
    execution: ExecutionId,
) -> StopReason {
    loop {
        match events.recv().await {
            Ok(DebuggerEvent::InferiorStopped {
                execution_id: Some(id),
                reason,
                ..
            }) if id == execution => return reason,
            Ok(DebuggerEvent::InferiorExited {
                execution_id: Some(id),
                status,
                ..
            }) if id == execution => return StopReason::Exited(status),
            Ok(_) => {}
            Err(error) => panic!("event stream failed: {error}"),
        }
    }
}

pub fn microscope_bin() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_microscope").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_microscope")),
        PathBuf::from,
    )
}

pub fn microscope_tools_bin() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_microscope-tools").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_microscope-tools")),
        PathBuf::from,
    )
}

pub const VDSO: &str = "[vdso]";

#[cfg(target_os = "linux")]
pub fn vdso_mapping(process: ProcessId) -> std::ops::Range<u64> {
    let maps = std::fs::read_to_string(format!("/proc/{process}/maps")).expect("read maps");
    let (start, end) = maps
        .lines()
        .find(|line| line.ends_with(VDSO))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|range| range.split_once('-'))
        .unwrap_or_else(|| panic!("process {process} maps no vDSO:\n{maps}"));

    u64::from_str_radix(start, 16).expect("vDSO start")
        ..u64::from_str_radix(end, 16).expect("vDSO end")
}

/// Returns every `.dynsym` function symbol in the running kernel's `[vdso]`
/// covering `offset`, paired with the byte offset from that symbol's start.
#[cfg(target_os = "linux")]
pub fn vdso_symbols_at(offset: u64) -> Vec<(String, u64)> {
    use object::{Object as _, ObjectSymbol as _, SymbolKind};
    use std::os::unix::fs::FileExt as _;

    let mapping = vdso_mapping(ProcessId::new(u64::from(std::process::id())));
    let len = usize::try_from(mapping.end - mapping.start).expect("vDSO size");
    let mut image = vec![0u8; len];
    let mem = std::fs::File::open("/proc/self/mem").expect("open /proc/self/mem");
    mem.read_exact_at(&mut image, mapping.start)
        .expect("read [vdso] image");

    let elf = object::File::parse(image.as_slice()).expect("parse [vdso] ELF");
    elf.dynamic_symbols()
        .filter(|symbol| symbol.kind() == SymbolKind::Text && symbol.size() > 0)
        .filter_map(|symbol| {
            let start = symbol.address();
            let end = start.checked_add(symbol.size())?;
            if !(start..end).contains(&offset) {
                return None;
            }
            let name = symbol.name().ok()?;
            Some((name.to_owned(), offset - start))
        })
        .collect()
}

pub fn vdso_module(modules: &LoadedModuleSnapshot) -> microscope::LoadedModuleRecord {
    let mut found = modules
        .modules
        .iter()
        .filter(|record| record.path.as_os_str() == VDSO);

    let vdso = found
        .next()
        .unwrap_or_else(|| panic!("no vDSO module in {modules:#?}"))
        .clone();

    assert!(found.next().is_none(), "two vDSO modules in {modules:#?}");

    vdso
}

pub async fn assert_tls_modules(
    scenario: &mut Scenario,
    fixture: &str,
    plugin: bool,
    threads: i128,
) {
    let mut variables = vec![
        ("main_tls", "main", 100),
        ("main_zero_tls", "zero", 200),
        ("library_tls", "library", 300),
    ];

    if plugin {
        variables.push(("plugin_tls", "plugin", 400));
    }

    let snapshot = scenario.snapshot().await;

    let mut indices = Vec::new();
    for thread in snapshot.threads.iter() {
        scenario
            .operation("select thread", scenario.handle().select_context(thread.id))
            .await;

        let index = evaluate_value(scenario, "main_tls").await.signed() - 100;

        for &(name, field, initial) in &variables {
            let context = format!("{fixture}: {name} of thread {index}");
            assert_eq!(
                evaluate_value(scenario, name).await.signed(),
                initial + index,
                "{context}"
            );

            assert_eq!(
                evaluate_value(scenario, &format!("&{name}"))
                    .await
                    .address(),
                evaluate_value(scenario, &format!("tls_addresses[{index}].{field}"))
                    .await
                    .address(),
                "{context}"
            );
        }

        indices.push(index);
    }

    indices.sort_unstable();
    assert_eq!(indices, (0..threads).collect::<Vec<_>>(), "{fixture}");
}

pub async fn evaluate_value(scenario: &Scenario, text: &str) -> EvaluatedValue {
    let expression =
        microscope::Expression::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"));

    match scenario
        .operation(text, scenario.handle().evaluate(&expression))
        .await
    {
        microscope::Evaluation::Value { value, .. } => match value.state {
            microscope::VariableState::Available { value, .. } => {
                EvaluatedValue(text.into(), value)
            }
            state => panic!("`{text}` is unavailable: {state:?}"),
        },
        other => panic!("`{text}` is not a value: {other:?}"),
    }
}

pub struct EvaluatedValue(String, microscope::VariableValue);

impl EvaluatedValue {
    pub fn signed(&self) -> i128 {
        match &self.1 {
            microscope::VariableValue::Scalar(microscope::ScalarValue::Signed(value)) => *value,
            value => panic!("`{}` is not a signed integer: {value:?}", self.0),
        }
    }

    pub fn integer(&self) -> i128 {
        match &self.1 {
            microscope::VariableValue::Scalar(microscope::ScalarValue::Signed(value)) => *value,
            microscope::VariableValue::Scalar(microscope::ScalarValue::Unsigned(value)) => {
                i128::try_from(*value).expect("unsigned integer fits in i128")
            }
            value => panic!("`{}` is not an integer: {value:?}", self.0),
        }
    }

    pub fn address(&self) -> u64 {
        match &self.1 {
            microscope::VariableValue::Address(address) => address.address.get(),
            value => panic!("`{}` is not an address: {value:?}", self.0),
        }
    }
}
