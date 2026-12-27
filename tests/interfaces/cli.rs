use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::support;

pub const BASIC: &str = "build/test-programs/basic";
pub const SEGV_CORE: &str = "build/test-programs/crash-gcc-o0-segv.core";

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

pub fn microscope_command() -> Command {
    let mut command = Command::new(support::microscope_bin());
    command.env(
        "MICROSCOPE_CONFIG",
        fixture("tests/support/settings/ascii.toml"),
    );
    command.env_remove(support::python::SYSCONFIGDATA_NAME);
    command
}

pub fn microscope(arguments: &[&str]) -> Output {
    microscope_command()
        .args(arguments)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope")
}

pub fn batch_output(arguments: &[&str], commands: &[&str]) -> Output {
    let mut all = vec!["debug", "--batch"];
    for command in commands {
        all.extend(["--eval", command]);
    }

    all.extend_from_slice(arguments);
    microscope(&all)
}

pub fn batch(arguments: &[&str], commands: &[&str]) -> String {
    assert_success(batch_output(arguments, commands))
}

pub fn batch_with_settings(settings: &str, arguments: &[&str], commands: &[&str]) -> String {
    let directory = support::ScratchDir::new("cli-settings");
    let path = directory.path().join("config.toml");

    let settings = match settings.split_once("[stop]\n") {
        Some((before, after)) => format!("{before}[stop]\nelapsed = false\n{after}"),
        None => format!("{settings}\n[stop]\nelapsed = false\n"),
    };

    std::fs::write(&path, settings).expect("write the settings");
    let mut all = vec!["debug", "--batch"];
    for command in commands {
        all.extend(["--eval", command]);
    }

    all.extend_from_slice(arguments);
    assert_success(
        microscope_command()
            .env("MICROSCOPE_CONFIG", &path)
            .args(all)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope"),
    )
}

pub fn piped(arguments: &[&str], commands: &[&str]) -> (String, String) {
    let output = piped_output(arguments, commands);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    (assert_success(output), stderr)
}

fn piped_output(arguments: &[&str], commands: &[&str]) -> Output {
    let mut child = microscope_command()
        .arg("debug")
        .args(arguments)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start microscope");
    let mut stdin = child.stdin.take().expect("microscope's stdin");
    for command in commands {
        writeln!(stdin, "{command}").expect("write a command");
    }

    drop(stdin);
    child.wait_with_output().expect("wait for microscope")
}

pub fn assert_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "microscope failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

fn assert_failure(output: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains(expected),
        "expected failure containing {expected:?}:\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
}

pub fn assert_no_sgr(output: &str) {
    assert!(
        !output.contains("\x1b["),
        "unexpected terminal styling in {output:?}"
    );
}

pub fn assert_in_order(output: &str, expected: &[&str]) {
    let mut rest = output;
    for text in expected {
        let found = rest
            .find(text)
            .unwrap_or_else(|| panic!("{text:?} does not follow in:\n{output}"));
        rest = &rest[found + text.len()..];
    }
}

fn process_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;

    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

const DEADLINE: Duration = Duration::from_secs(30);

struct Microscope {
    child: Child,
    stdout: mpsc::Receiver<String>,
    transcript: String,
    stderr: Option<thread::JoinHandle<String>>,
}

impl Microscope {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run microscope");
        let stdout = child.stdout.take().expect("stdout pipe");
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });

        Self {
            child,
            stdout: receiver,
            transcript: String::new(),
            stderr: Some(stderr),
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, text: &str) {
        self.child
            .stdin
            .as_mut()
            .expect("microscope stdin")
            .write_all(text.as_bytes())
            .expect("write to microscope");
    }

    fn close_stdin(&mut self) {
        drop(self.child.stdin.take());
    }

    fn line(&mut self, what: &str, predicate: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let line = self
                .stdout
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "microscope never printed {what} ({error}):\n{}",
                        self.transcript
                    )
                });
            self.transcript.push_str(&line);
            self.transcript.push('\n');
            if predicate(&line) {
                return line;
            }
        }
    }

    fn finish(mut self) -> std::process::Output {
        let mut status = None;
        support::wait_until("microscope exits", || {
            status = self.child.try_wait().expect("poll microscope");
            status.is_some()
        });
        let deadline = Instant::now() + DEADLINE;
        loop {
            match self
                .stdout
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => {
                    self.transcript.push_str(&line);
                    self.transcript.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("microscope's output never closed:\n{}", self.transcript)
                }
            }
        }

        let stderr = self
            .stderr
            .take()
            .expect("stderr reader")
            .join()
            .expect("read microscope stderr");

        std::process::Output {
            status: status.expect("exit status"),
            stdout: std::mem::take(&mut self.transcript).into_bytes(),
            stderr: stderr.into_bytes(),
        }
    }
}

impl Drop for Microscope {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn tools_load_reports_failure_in_both_json_and_exit_status() {
    let scratch = support::ScratchDir::new("tools-load-failure");
    let input = scratch.path().join("not-an-elf");
    fs::write(&input, b"not an ELF file").unwrap();
    let output = Command::new(support::microscope_tools_bin())
        .args(["--jobs=1", "load"])
        .arg(input)
        .output()
        .unwrap();
    let measured: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(measured["outcome"]["Err"].as_str().is_some());
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn bench_smoke_checks_the_nix_corpus_without_host_worker_or_cache_settings() {
    let scratch = support::ScratchDir::new("bench-smoke");
    let report = scratch.path().join("measurements.json");
    let corpus = std::env::var_os("MICROSCOPE_BENCH_CORPUS").expect("Nix benchmark corpus");
    let output = Command::new(support::microscope_tools_bin())
        .env("MICROSCOPE_JOBS", "8")
        .env("MICROSCOPE_CACHE_DIR", scratch.path().join("cache"))
        .arg("bench-smoke")
        .arg("--corpus")
        .arg(corpus)
        .arg("--budgets")
        .arg(fixture("bench/smoke.json"))
        .arg("--out")
        .arg(&report)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let measured: serde_json::Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    let workloads = measured["workloads"].as_object().unwrap();
    assert_eq!(
        workloads.keys().map(String::as_str).collect::<Vec<_>>(),
        ["cpp", "go", "rust", "zig"]
    );
    for usage in workloads.values() {
        assert!(usage["allocations"].as_u64().is_some_and(|n| n > 0));
        assert!(usage["allocated_bytes"].as_u64().is_some_and(|n| n > 0));
    }
    assert!(!scratch.path().join("cache").exists());
}

#[test]
fn unknown_tools_suggest_profile_and_record() {
    let hotspots = microscope(&["hotspots", "foo.usprof"]);
    assert!(!hotspots.status.success());
    let said = String::from_utf8_lossy(&hotspots.stderr);
    assert!(
        said.contains("did you mean 'microscope profile foo.usprof'?"),
        "{said}"
    );

    let bare_hotspots = microscope(&["hotspots"]);
    assert!(!bare_hotspots.status.success());
    let said = String::from_utf8_lossy(&bare_hotspots.stderr);
    assert!(
        said.contains("did you mean 'microscope profile'?"),
        "{said}"
    );

    let dash_i = microscope(&["-i", "foo.usprof"]);
    assert!(!dash_i.status.success());
    let said = String::from_utf8_lossy(&dash_i.stderr);
    assert!(
        said.contains("did you mean 'microscope profile foo.usprof'?"),
        "{said}"
    );

    let bogus = microscope(&["--bogus", "./app"]);
    assert!(!bogus.status.success());
    let said = String::from_utf8_lossy(&bogus.stderr);
    assert!(!said.contains("microscope profile"), "{said}");
    assert!(
        said.contains("did you mean 'microscope debug ./app'?"),
        "{said}"
    );
}

#[test]
fn help_is_task_oriented_and_progressive() {
    let root = assert_success(microscope(&["-h"]));
    assert_in_order(
        &root,
        &[
            "Debug, profile, and query the telemetry of Linux and macOS programs",
            "Usage:",
            "Observe & Debug:",
            "Query:",
            "Cloud:",
            "Setup:",
            "Options:",
            "Exit codes:",
        ],
    );

    let short = assert_success(microscope(&["debug", "-h"]));
    assert_in_order(
        &short,
        &[
            "Debug a program, a running process, or a core dump",
            "Usage:",
            "Target:",
            "Commands:",
            "Settings:",
            "Examples:",
        ],
    );
    for invocation in [
        "microscope debug [OPTIONS] [PROGRAM] [-- <ARGS>...]",
        "microscope debug ./server -- --port 8080",
        "microscope debug --attach 1234",
        "microscope debug --core core.1234",
        "--launch <NAME>",
    ] {
        assert!(short.contains(invocation), "{short}");
    }

    for advanced in ["--sysroot", "--module-path", "--source-map"] {
        assert!(!short.contains(advanced), "{short}");
    }

    let long = assert_success(microscope(&["debug", "--help"]));
    assert_in_order(
        &long,
        &[
            "Target:",
            "Commands:",
            "Settings:",
            "Core dump files:",
            "Debug information:",
            "Launch environment:",
            "Examples:",
        ],
    );
    for advanced in ["--sysroot", "--module-path", "--source-map"] {
        assert!(long.contains(advanced), "{long}");
    }

    assert!(!root.contains("microscope dap ["), "{root}");
    assert!(!long.contains("microscope dap ["), "{long}");

    for subcommand in [
        "run", "record", "debug", "web", "dap", "profile", "sql", "config",
    ] {
        assert!(root.contains(subcommand), "{root}");
        let own = assert_success(microscope(&[subcommand, "--help"]));
        assert!(own.contains(&format!("microscope {subcommand}")), "{own}");
    }
}

#[test]
fn an_empty_command_prints_short_help() {
    let empty = microscope(&[]);
    let short_help = microscope(&["-h"]);

    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(empty.stdout, short_help.stdout);
    assert_eq!(empty.stderr, short_help.stderr);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one case for each command-line mistake and its message"
)]
fn command_line_errors_explain_themselves() {
    let missing_process = i32::MAX.to_string();
    for (arguments, expected) in [
        (
            &["debug", "--attach", &missing_process, "--batch"][..],
            "pass PROGRAM explicitly",
        ),
        (
            &["debug", "--core", SEGV_CORE, "--attach", "1"],
            "cannot be used with",
        ),
        (
            &["debug", "--core", SEGV_CORE, "--cwd", "/", "--batch"],
            "cannot be used with",
        ),
        (
            &["debug", "--allow-module-mismatch", BASIC],
            "--core <CORE>",
        ),
        (&["debug", "--sysroot", "/", BASIC], "--core <CORE>"),
        (&["debug", "--module-path", "/", BASIC], "--core <CORE>"),
        (
            &["debug", "--env", "novalue", BASIC],
            "expected NAME=VALUE, found 'novalue'",
        ),
        (
            &["debug", BASIC, "--source-map", "/nonexistent"],
            "'--source-map <FROM=TO>': expected FROM=TO, found '/nonexistent'",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/core-foreign/crash.core",
                "--module-path",
                "absent",
                "--batch",
            ],
            "cannot search absent for core dump modules: No such file or directory",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/core-missing-executable/crash.core",
                "--batch",
            ],
            "no longer exists; supply the executable explicitly",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/crash-gcc-o0",
                "--batch",
            ],
            "invalid core dump: the ELF file is not a core dump",
        ),
        (
            &[
                "debug",
                "--core",
                SEGV_CORE,
                "build/test-programs/crash-gcc-o0-rebuilt",
                "--batch",
            ],
            "does not match the image recorded in the core dump: the build-id note differs; allow module mismatches",
        ),
        (
            &["record", "--set", "record.stack-bytes=65536", "--", "true"],
            "stack-bytes is at most 65528, the most stack perf copies per sample",
        ),
        (
            &[
                "record",
                "--set",
                "record.stack-bytes=1000000",
                "--",
                "true",
            ],
            "stack-bytes is at most 65528, the most stack perf copies per sample",
        ),
        (
            &["record", "--save-on-slow", "10ms", "--", "true"],
            "save a window or end a segment: give --window or --continuous",
        ),
        (
            &[
                "record",
                "--window",
                "1s",
                "--save-on-errno",
                "ENOPE",
                "--",
                "true",
            ],
            "--save-on-errno: ENOPE is not an errno",
        ),
        (
            &[
                "record",
                "--window",
                "1s",
                "--syscalls",
                "off",
                "--save-on-errno",
                "EIO",
                "--",
                "true",
            ],
            "need system calls, which this recording does not keep",
        ),
    ] {
        assert_failure(&microscope(arguments), expected);
    }
}

#[test]
fn termination_signals_release_an_attached_process_unharmed() {
    for signal in [Signal::SIGTERM, Signal::SIGHUP] {
        for running in [false, true] {
            let case = format!(
                "{signal} with the process {}",
                if running { "running" } else { "stopped" }
            );
            let mut target =
                support::ExternalProcess::spawn(&fixture("build/test-programs/attach"));
            let process = target.process_id().get();
            let mut microscope = Microscope::spawn(
                microscope_command()
                    .args(["debug", "--attach", &process.to_string()])
                    .current_dir(env!("CARGO_MANIFEST_DIR")),
            );
            microscope.send("break attach_breakpoint\n");
            microscope.line("the breakpoint", |line| {
                line.starts_with("breakpoint 1 set at attach_breakpoint")
            });

            if running {
                microscope.send("continue\n");
                let pid = u32::try_from(process).expect("PID fits u32");
                support::wait_until("the attached process runs", || {
                    process_state(pid) == Some('S')
                });
            }

            kill(
                Pid::from_raw(i32::try_from(microscope.id()).expect("debugger PID fits i32")),
                signal,
            )
            .expect("signal microscope");
            let output = microscope.finish();
            target.release();
            assert_eq!(target.wait().code(), Some(23), "{case}: {output:?}");
            assert_eq!(
                output.status.code(),
                Some(128 + signal as i32),
                "{case}: {output:?}"
            );
        }
    }
}

#[test]
fn a_cli_panic_releases_an_attached_process_unharmed() {
    let mut target =
        support::ExternalProcess::spawn(&fixture("build/test-programs/attach-sleepers"));
    let process = target.process_id().get().to_string();
    let output = microscope_command()
        .env("MICROSCOPE_TEST_CLI_PANIC", "1")
        .args(["debug", "--batch", "--attach", &process])
        .args(["--eval", "break attach_breakpoint"])
        .args(["--eval", "continue"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("a panic injected"), "{stderr}");

    target.release();
    assert_eq!(target.wait().code(), Some(23), "{stderr}");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
}

#[test]
fn attach_by_name_needs_exactly_one_process_of_that_name() {
    let directory = support::ScratchDir::new("cli-attach-name");
    let name = format!("named-{}", std::process::id());
    let copy = directory.path().join(&name);
    fs::copy(fixture("build/test-programs/attach"), &copy).expect("copy the fixture");
    let mut target = support::ExternalProcess::spawn(&copy);
    let stdout = batch(&["--attach", &name], &["quit"]);
    assert!(stdout.is_empty(), "{stdout}");
    target.release();
    assert_eq!(target.wait().code(), Some(23));

    let script = format!("app-{}.js", std::process::id());
    let mut runner = support::ExternalProcess::spawn_command(
        Command::new(fixture("build/test-programs/attach")).arg(directory.path().join(&script)),
    );
    let stdout = batch(&["--attach", &script], &["quit"]);
    assert!(stdout.is_empty(), "{stdout}");
    runner.release();
    assert_eq!(runner.wait().code(), Some(23));

    let first = support::ExternalProcess::spawn(&copy);
    let second = support::ExternalProcess::spawn(&copy);
    let output = batch_output(&["--attach", &name], &["quit"]);

    for process in [&first, &second] {
        assert_failure(
            &output,
            &format!("  {}  {}  (command)", process.process_id(), copy.display()),
        );
    }

    assert_failure(
        &output,
        &format!("2 processes match '{name}'; attach to one by its id:\n"),
    );
    assert_failure(
        &batch_output(&["--attach", "no-such-process-name"], &["quit"]),
        "no process matches 'no-such-process-name'",
    );
}

#[test]
fn color_follows_the_choice_and_the_environment_on_both_streams() {
    assert_no_sgr(&batch(&[BASIC], &["help"]));
    let colored_help = assert_success(microscope(&["--color", "always", "-h"]));
    assert!(colored_help.contains("\x1b["), "{colored_help:?}");
    let plain_help = microscope_command()
        .env("CLICOLOR_FORCE", "1")
        .args(["--color", "never", "-h"])
        .output()
        .expect("run microscope help with color disabled");
    assert_no_sgr(&assert_success(plain_help));

    let never = microscope_command()
        .env("CLICOLOR_FORCE", "1")
        .args(["debug", "--batch", "--color", "never", "--eval", "help"])
        .arg(fixture(BASIC))
        .output()
        .expect("run microscope with color disabled");
    assert_no_sgr(&assert_success(never));

    let forced = batch_output(
        &["--color", "always", BASIC],
        &["help", "break breakpoint_target", "run", "invalid"],
    );
    let stdout = String::from_utf8_lossy(&forced.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&forced.stderr).into_owned();
    assert!(!forced.status.success(), "{stdout}");

    assert!(stdout.contains("\x1b[1m\x1b[94mbreak\x1b[0m"), "{stdout:?}");
    assert!(stdout.contains("\x1b[94mb\x1b[0m"), "{stdout:?}");
    assert!(
        !stdout.contains("\x1b[94m\x1b[0m"),
        "empty aliases emitted styling: {stdout:?}"
    );

    for plain in ["commands", "Set a breakpoint", "Use `help <command>`"] {
        assert!(!stdout.contains(&format!("\x1b[2m{plain}")), "{stdout:?}");
    }

    let current = stdout
        .lines()
        .find(|line| line.contains("uint64_t breakpoint_target("))
        .expect("current source line");
    let (margin, source) = current.split_once("| ").expect("source separator");
    assert!(
        margin.contains("\x1b["),
        "metadata was not styled: {current:?}"
    );
    assert!(
        source.contains("uint64_t breakpoint_target(\x1b[") && source.contains("void\x1b[0m)"),
        "the keyword was not highlighted: {current:?}"
    );

    assert!(
        stderr.contains("\x1b[1m\x1b[91merror\x1b[0m: --eval #4: unknown command 'invalid'"),
        "{stderr:?}"
    );
}

#[test]
fn batch_mode_streams_commands_from_stdin() {
    let output = piped_output(
        &["--batch", BASIC],
        &["break breakpoint_target", "invalid", "run", "quit"],
    );
    assert_failure(&output, "error: stdin:2: unknown command 'invalid'");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("breakpoint 1 set at breakpoint_target"),
        "{stdout}"
    );
    assert!(!stdout.contains("stopped at breakpoint"), "{stdout}");
}

#[test]
fn piped_input_reports_errors_and_runs_to_its_end() {
    let (stdout, stderr) = piped(
        &[BASIC],
        &["invalid", "break breakpoint_target", "run", "registers"],
    );
    assert!(
        stderr.contains("stdin:1: unknown command 'invalid'"),
        "{stderr}"
    );
    assert!(stdout.starts_with("debugging "), "{stdout}");
    #[cfg(target_arch = "x86_64")]
    {
        assert!(stdout.lines().any(|line| line.starts_with("rax ")));
        assert!(stdout.lines().any(|line| line.starts_with("orig_rax ")));
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert!(stdout.lines().any(|line| line.starts_with("x0 ")));
        assert!(stdout.lines().any(|line| line.starts_with("pc ")));
    }
}

#[test]
fn a_repository_inside_a_project_is_its_own_project() {
    let directory = support::ScratchDir::new("cli-project-root");
    let outer = directory.path().join("outer");
    let inner = outer.join("worktrees/inner");
    let subdirectory = inner.join("src");
    fs::create_dir_all(outer.join(".microscope/state")).expect("make the outer project");
    fs::create_dir_all(&subdirectory).expect("make the inner repository");

    fs::write(inner.join(".git"), "gitdir: elsewhere\n").expect("mark the repository");
    let root = |start: &std::path::Path| {
        let output = microscope_command()
            .current_dir(start)
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .args(["config", "path"])
            .output()
            .expect("run microscope");
        assert!(output.status.success(), "{output:?}");

        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    };

    assert_eq!(
        root(&subdirectory),
        format!("project root: {}", inner.display())
    );

    assert_eq!(
        root(&outer.join("worktrees")),
        format!("project root: {}", outer.display())
    );
}

#[test]
fn ctrl_c_pauses_a_running_inferior_before_accepting_more_commands() {
    let mut microscope = Microscope::spawn(
        microscope_command()
            .arg("debug")
            .arg(fixture("build/test-programs/spin")),
    );
    microscope.send("break main\nrun\nthreads\n");
    microscope.line("the breakpoint stop", |line| {
        line.starts_with("stopped at breakpoint 1")
    });
    let thread = microscope.line("the stopped thread", |line| line.starts_with("* "));
    let inferior: u32 = thread
        .split_whitespace()
        .nth(1)
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("no thread ID in {thread:?}"));

    microscope.send("delete 1\ncontinue\n");
    #[cfg(target_os = "linux")]
    support::wait_until("the inferior runs main's loop", || {
        process_state(inferior) == Some('R')
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = inferior;
        std::thread::sleep(std::time::Duration::from_millis(50)); // sleep-ok: workload
    }
    kill(
        Pid::from_raw(i32::try_from(microscope.id()).expect("debugger PID fits i32")),
        Signal::SIGINT,
    )
    .expect("pause microscope");
    microscope.line("the pause", |line| {
        line.starts_with("inferior paused in main at ")
    });

    microscope.send("where\n");
    microscope.close_stdin();
    let stdout = assert_success(microscope.finish());
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("main at ") && line.contains("spin.c:10 ")),
        "the pause did not land in main's loop:\n{stdout}"
    );
    assert_eq!(
        process_state(inferior),
        None,
        "inferior {inferior} survived debugger shutdown"
    );
}

#[test]
fn a_breakpoint_in_a_node_function_stops_at_its_first_call() {
    const SCRIPT: &str = "function outer() {
  const inner = (n) => {
    return n * 2;
  };
  return inner(21);
}
console.log('got', outer());";
    let commands = ["break js:inner", "run", "print n", "continue"];
    let stdout = batch(&["node", "--", "-e", SCRIPT], &commands);
    let mut rest = stdout.as_str();
    for expected in [
        "stopped at breakpoint 1 (hit 1) in inner at [eval]:3:5 ",
        "(number) n = 21",
        "got 42",
        "exited with status 0",
    ] {
        (_, rest) = (rest.split_once(expected))
            .unwrap_or_else(|| panic!("no {expected:?} in turn:\n{stdout}"));
    }
}

/// macOS does not report the thread that a worker starts, so this also runs there.
#[test]
fn a_breakpoint_in_a_node_worker_stops_on_the_worker_thread_each_time() {
    let stdout = batch(
        &["node", "--", "tests/fixtures/node/worker/main.js"],
        &[
            "break w.js:3",
            "run",
            "threads",
            "print n",
            "continue",
            "print n",
            "delete 1",
            "continue",
        ],
    );
    let stop = |hit: u32| {
        let start = format!("stopped at breakpoint 1 (hit {hit}) in ");
        let line = (stdout.lines())
            .find(|line| line.starts_with(&start) && line.contains("/worker/w.js:3:3 "))
            .unwrap_or_else(|| panic!("no stop for hit {hit}:\n{stdout}"));
        let (_, thread) = line.split_once("[thread ").expect("the thread that hit");
        thread.split(' ').next().expect("a thread ID").to_owned()
    };

    let worker = stop(1);
    assert_eq!(worker, stop(2), "{stdout}");
    let listed = (stdout.lines()).find(|line| line.starts_with(&format!("* {worker} ")));
    assert!(
        listed.is_some_and(|line| !line.contains("MainThread")),
        "`threads` does not mark the worker's thread {worker}:\n{stdout}"
    );

    let after_stops = [
        "(number) n = 0",
        "(number) n = 1",
        "worker done",
        "exited with status 0",
    ];
    let mut rest = stdout.as_str();
    for expected in after_stops {
        (_, rest) = (rest.split_once(expected))
            .unwrap_or_else(|| panic!("no {expected:?} in its place:\n{stdout}"));
    }
}

#[test]
fn a_program_named_alone_is_found_on_path() {
    let interpreters = std::path::PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
    )
    .join("3.14");
    let path = std::env::join_paths(std::iter::once(interpreters).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("a PATH");
    let found = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "python",
            "--",
            "-c",
            "print('found on PATH')",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(found);
    assert!(stdout.contains("found on PATH"), "{stdout}");

    let directory = support::ScratchDir::new("cli-path-directory");
    std::fs::create_dir(directory.path().join("python")).expect("make a directory");
    let shadowed = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "python",
            "--",
            "-c",
            "print('found on PATH')",
        ])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(shadowed);
    assert!(stdout.contains("found on PATH"), "{stdout}");

    let missing = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "no-such-program-anywhere",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success(), "{stderr}");
    assert!(
        stderr.contains("no-such-program-anywhere")
            && stderr.contains("current directory")
            && stderr.contains("PATH"),
        "{stderr}"
    );
}

#[test]
fn run_starts_the_program_with_the_command_line_arguments_directory_and_environment() {
    let directory = support::ScratchDir::new("cli-launch-directory");
    let directory_argument = directory.path().to_str().expect("UTF-8 scratch path");
    let output = batch_output(
        &[
            "--cwd",
            directory_argument,
            "--env",
            "MICROSCOPE_FIXTURE_VALUE=a=b",
            "build/test-programs/process-environment",
            "--",
            "--not-an-option",
            "two words",
        ],
        &["run"],
    );
    assert_eq!(
        output.status.code(),
        Some(3),
        "expected batch mode to propagate inferior exit status 3: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let directory = directory
        .path()
        .canonicalize()
        .expect("canonical scratch directory");
    assert!(
        stdout.contains(&format!(
            "argument 1: --not-an-option\nargument 2: two words\nvalue: a=b\nremoved: absent\ndirectory: {}\n",
            directory.display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("exited with status 3"), "{stdout}");
}

#[test]
fn the_terminal_launcher_explains_why_it_cannot_run_the_program() {
    let directory = support::ScratchDir::new("cli-launcher");
    let socket = directory.path().join("launcher");
    let output = microscope(&[
        "dap-launcher",
        "--connect",
        socket.to_str().expect("path"),
        "--",
        "/bin/true",
    ]);
    assert_eq!(output.status.code(), Some(127));
    assert_failure(
        &output,
        "microscope: cannot run /bin/true: No such file or directory",
    );

    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let adapter = thread::spawn(move || drop(listener.accept().expect("accept")));
    let output = microscope(&[
        "dap-launcher",
        "--connect",
        socket.to_str().expect("path"),
        "--",
        "/bin/true",
    ]);
    adapter.join().expect("adapter");
    assert_eq!(output.status.code(), Some(127));
    assert_failure(
        &output,
        "microscope: cannot run /bin/true: the debugger stopped before it could debug it",
    );
}

#[test]
fn files_that_are_no_program_to_debug_say_what_they_are() {
    let scratch = support::ScratchDir::new("no-program");
    let text = scratch.path().join("notes.txt");
    fs::write(&text, "not a program\n").expect("write a text file");
    let basic = fs::read(fixture(BASIC)).expect("read basic");
    let truncated = scratch.path().join("truncated");
    fs::write(&truncated, &basic[..basic.len() / 2]).expect("write half a program");

    let mut foreign = basic.clone();
    foreign[18..20].copy_from_slice(&183_u16.to_le_bytes());
    let aarch64 = scratch.path().join("aarch64");
    fs::write(&aarch64, foreign).expect("write a foreign program");

    for (program, reason) in [
        (
            text.display().to_string(),
            "not an ELF or Mach-O file".to_owned(),
        ),
        (
            truncated.display().to_string(),
            format!(
                "the file is truncated: its ELF headers describe {} bytes, but it has {}",
                basic.len(),
                basic.len() / 2
            ),
        ),
        (
            "build/test-programs/basic.o".to_owned(),
            "it is a relocatable object file, whose DWARF has relocations only a linker applies; \
             debug the executable or shared library it is linked into"
                .to_owned(),
        ),
        (
            SEGV_CORE.to_owned(),
            "it is a core dump, not a program; open it as a core dump".to_owned(),
        ),
    ] {
        assert_failure(
            &batch_output(&[&program], &["info modules"]),
            &format!("error: failed to initialize debugger for {program}: {reason}\n"),
        );
    }

    // Foreign-architecture ELFs open for static inspection, and only fail when launched.
    assert_failure(
        &batch_output(&[&aarch64.display().to_string()], &["run"]),
        "it is a program for AArch64, and this debugger debugs x86-64 programs",
    );
}

#[test]
fn a_batch_run_fails_when_the_program_execs_one_it_does_not_follow() {
    let output = batch_output(&["build/test-programs/thread-exec"], &["run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("inferior executed a program microscope cannot load"),
        "the stop is reported: {stdout}"
    );
    assert_failure(
        &output,
        "error: the inferior replaced its program with another, which microscope does not \
         follow; launch that program itself\n",
    );
}

#[test]
fn sessions_cache_images_unless_told_not_to() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = support::ScratchDir::new("cli-image-cache");
    let entries = |cache: &std::path::Path| {
        std::fs::read_dir(cache).map_or(0, |entries| {
            entries
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".image")
                })
                .count()
        })
    };

    let session = |cache: &std::path::Path, arguments: &[&str]| {
        let mut all = vec!["debug", "--batch", "--eval", "break main"];
        all.extend_from_slice(arguments);
        all.push(BASIC);
        microscope_command()
            .env("MICROSCOPE_CACHE_DIR", cache)
            .args(&all)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope")
    };

    let off = directory.path().join("off");
    let stdout = assert_success(session(&off, &["--no-cache"]));
    assert!(stdout.contains("breakpoint 1"), "{stdout}");
    assert!(!off.exists(), "an uncached session makes no cache");

    let on = directory.path().join("on");
    assert_success(session(&on, &[]));
    assert_eq!(entries(&on), 1, "the program's image");
    let stdout = assert_success(session(&on, &[]));
    assert!(stdout.contains("breakpoint 1"), "{stdout}");
    assert_eq!(entries(&on), 1, "read again, not written again");

    let file = directory.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let output = session(&file.join("images"), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("warning: cannot use the image cache"),
        "{stderr}"
    );
    assert!(assert_success(output).contains("breakpoint 1"));

    let unwritable = directory.path().join("unwritable");
    std::fs::create_dir(&unwritable).unwrap();
    std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o500)).unwrap();
    let output = session(&unwritable, &[]);
    std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("basic's image was not kept in the image cache"),
        "{stderr}"
    );
    assert!(assert_success(output).contains("breakpoint 1"));
}

#[test]
fn timings_report_each_stop_and_request() {
    let directory = support::ScratchDir::new("cli-timings");
    let report = directory.path().join("timings.json");
    assert_success(
        microscope_command()
            .env("MICROSCOPE_TIMINGS", &report)
            .args(["debug", "--batch"])
            .args(["--eval", "break breakpoint_target"])
            .args(["--eval", "run", "--eval", "backtrace", BASIC])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope"),
    );
    let report: microscope::timings::Report =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    let phases = report
        .phases
        .iter()
        .map(|phase| phase.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for phase in ["load", "stop", "modules", "load_modules", "request"] {
        assert!(phases.contains(phase), "{phase} in {phases:?}");
    }
}

#[test]
fn double_dash_accepts_executable_and_arguments() {
    let program = fixture("build/test-programs/profile-stacks-gcc-o0");
    let program = program.to_string_lossy();
    let output = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "print argc",
        "--",
        &program,
        "123",
    ]));
    assert!(output.contains("= 2"), "{output}");
}

#[test]
fn cli_post_exit_message_locals_alias_and_record_rate() {
    let scratch = support::ScratchDir::new("cli-post-exit");

    // Post-exit error says "the inferior has exited (status 0)", not "has not been launched".
    let post_exit = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &fixture(BASIC).to_string_lossy(),
        "-e",
        "run",
        "-e",
        "bt",
    ]);
    assert_failure(&post_exit, "the inferior has exited (status 0)");

    // `locals` and `info locals` aliases work.
    let locals_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &fixture(BASIC).to_string_lossy(),
        "-e",
        "b main",
        "-e",
        "run",
        "-e",
        "locals",
        "-e",
        "info locals",
    ]));
    assert!(!locals_out.contains("unknown command"), "{locals_out}");

    // `--rate` in `microscope record`.
    let rate_prof = scratch.path().join("rate.usprof");
    let rate_out = microscope_command()
        .args(["record", "--rate", "999", "--syscalls", "off", "-o"])
        .arg(&rate_prof)
        .arg("--")
        .arg(fixture(BASIC))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record --rate");
    assert!(
        rate_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rate_out.stderr)
    );
}

#[test]
fn debug_runs_python_script_directly() {
    let scratch = support::ScratchDir::new("cli-py-script");
    let script = scratch.path().join("app.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        format!(
            "#!{}\nimport sys\nval = len(sys.argv)\nprint(val)\n",
            py.display()
        ),
    )
    .expect("write app.py");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:4", script.display()),
        "-e",
        "run",
        "-e",
        "print val",
        &script.to_string_lossy(),
        "extra-arg",
    ]));
    assert!(stdout.contains("= 2"), "{stdout}");

    // Also works for a plain .py script with no shebang (resolves python3 on PATH).
    let plain = scratch.path().join("plain.py");
    std::fs::write(&plain, "answer = 77\nprint(answer)\n").expect("write plain.py");
    let stdout_plain = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:2", plain.display()),
        "-e",
        "run",
        "-e",
        "print answer",
        &plain.to_string_lossy(),
    ]));
    assert!(stdout_plain.contains("= 77"), "{stdout_plain}");
}

#[test]
fn debug_accepts_program_and_arguments_without_double_dash() {
    let scratch = support::ScratchDir::new("cli-no-double-dash");
    let script = scratch.path().join("hello.py");
    std::fs::write(&script, "x = 42\nprint(x)\n").expect("write script");
    let py = support::python::interpreter("3.14");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:2", script.display()),
        "-e",
        "run",
        "-e",
        "print x",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(stdout.contains("= 42"), "{stdout}");

    let stdout_dd = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:2", script.display()),
        "-e",
        "run",
        "-e",
        "print x",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(stdout_dd.contains("= 42"), "{stdout_dd}");
}

#[test]
fn detach_alone_detaches_the_sole_process() {
    let mut cmd = support::python::command("3.14");
    cmd.args([
        "-c",
        "import sys; print('READY', flush=True); sys.stdin.read(1)",
    ]);
    let mut process = support::ExternalProcess::spawn_command(&mut cmd);
    let pid = process.process_id().get().to_string();
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-p",
        &pid,
        "-e",
        "detach",
    ]));
    assert!(stdout.contains("detached"), "{stdout}");

    process.release();
    assert_eq!(process.wait().code(), Some(0));
}

#[test]
fn locals_omit_unassigned_python_variables() {
    let scratch = support::ScratchDir::new("cli-omit-unbound");
    let script = scratch.path().join("unbound.py");
    std::fs::write(
        &script,
        "def work(assigned):\n    step = assigned + 1\n    later = step * 2\n    return later\n\nwork(10)\n",
    )
    .expect("write script");
    let py = support::python::interpreter("3.14");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:2", script.display()),
        "-e",
        "run",
        "-e",
        "locals",
        "-e",
        "print later",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(stdout.contains("(int) assigned = 10"), "{stdout}");
    assert!(
        !stdout.contains(") step ="),
        "unassigned local `step` should be omitted from `locals`:\n{stdout}"
    );
    assert!(
        !stdout.contains("(<unknown type>)"),
        "unassigned locals should not appear as `<unknown type>` in `locals`:\n{stdout}"
    );
    // Explicit `print later` still reports why it is unavailable.
    assert!(
        stdout.contains("the variable is unbound"),
        "explicit `print later` should report unbound:\n{stdout}"
    );
}

#[test]
fn python_print_formats_floats_bools_tuples_and_sets() {
    let scratch = support::ScratchDir::new("cli-py-format");
    let script = scratch.path().join("fmt.py");
    std::fs::write(
        &script,
        "\
def inspect():
    pair = (1, 2)
    single = (7,)
    empty_tuple = ()
    items = {42}
    empty_set = set()
    frozen = frozenset({9})
    x = 5
    return pair, single, empty_tuple, items, empty_set, frozen, x

inspect()
",
    )
    .expect("write script");
    let py = support::python::interpreter("3.14");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:9", script.display()),
        "-e",
        "run",
        "-e",
        "print 1.0",
        "-e",
        "print x == 5",
        "-e",
        "print x == 0",
        "-e",
        "print pair",
        "-e",
        "print single",
        "-e",
        "print empty_tuple",
        "-e",
        "print items",
        "-e",
        "print empty_set",
        "-e",
        "print frozen",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(stdout.contains("(float) 1.0 = 1.0"), "{stdout}");
    assert!(stdout.contains("(bool) x == 5 = True"), "{stdout}");
    assert!(stdout.contains("(bool) x == 0 = False"), "{stdout}");
    assert!(stdout.contains("(tuple) pair = len=2 (1, 2)"), "{stdout}");
    assert!(stdout.contains("(tuple) single = len=1 (7,)"), "{stdout}");
    assert!(stdout.contains("(tuple) empty_tuple = ()"), "{stdout}");
    assert!(stdout.contains("(set) items = len=1 {42}"), "{stdout}");
    assert!(stdout.contains("(set) empty_set = set()"), "{stdout}");
    assert!(
        stdout.contains("(frozenset) frozen = len=1 frozenset({9})"),
        "{stdout}"
    );
}

#[test]
fn numpy_arrays_show_shape_dtype_and_clean_omission() {
    let scratch = support::ScratchDir::new("cli-np-shape");
    let script = scratch.path().join("arr.py");
    let py = support::python::interpreter("3.14");
    let site = py.with_file_name("site");
    std::fs::write(
        &script,
        format!(
            "\
import sys
sys.path.insert(0, {site:?})
import numpy as np

def check():
    empty = np.zeros((0, 3))
    grid = np.arange(12, dtype=np.int32).reshape(3, 4)
    big = np.arange(10000).reshape(100, 100)
    return empty, grid, big

check()
",
            site = site.to_string_lossy()
        ),
    )
    .expect("write script");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:9", script.display()),
        "-e",
        "run",
        "-e",
        "print empty",
        "-e",
        "print grid",
        "-e",
        "print big",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(
        stdout.contains("array([], shape=(0, 3), dtype=float64)"),
        "empty array lost its shape:\n{stdout}"
    );
    assert!(
        stdout.contains("shape=(3, 4) dtype=int32 [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]"),
        "grid should show shape and dtype first:\n{stdout}"
    );
    assert!(
        stdout.contains("shape=(100, 100) dtype=int64 ["),
        "large array should show shape and dtype first:\n{stdout}"
    );
    assert!(
        stdout.contains("omitted>"),
        "large array should indicate omitted elements:\n{stdout}"
    );
    assert!(
        !stdout.contains("ValueNodes"),
        "internal ValueNodes limit name must not leak to user:\n{stdout}"
    );
}

#[test]
fn asyncio_tasks_renders_tree_and_truncates_grouped_ids() {
    let scratch = support::ScratchDir::new("cli-py-tasks-tree");
    let script = scratch.path().join("tree.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        "\
import asyncio

ready = asyncio.Event()
release = asyncio.Event()
started = 0
TOTAL = 12

async def leaf():
    global started
    started += 1
    if started == TOTAL:
        ready.set()
    await release.wait()

async def parent_task():
    child = asyncio.create_task(leaf(), name='child-leaf')
    await child

async def main():
    p = asyncio.create_task(parent_task(), name='parent-node')
    others = [asyncio.create_task(leaf(), name=f'extra-{i}') for i in range(TOTAL - 1)]
    await ready.wait()
    snap = len(others)
    release.set()
    await asyncio.gather(p, *others)
    return snap

asyncio.run(main())
",
    )
    .expect("write script");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:23", script.display()),
        "-e",
        "run",
        "-e",
        "tasks",
        "-e",
        "tasks -g",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    // `child-leaf` is awaited by `parent-node` so it should be indented as a tree child.
    assert!(
        stdout.contains("parent-node") && stdout.contains("child-leaf"),
        "expected parent and child tasks:\n{stdout}"
    );
    let has_branch = stdout.lines().any(|line| {
        line.contains("child-leaf")
            && (line.contains("└── ")
                || line.contains("\\-- ")
                || line.contains("├── ")
                || line.contains("|-- "))
    });
    assert!(
        has_branch,
        "expected child-leaf to be rendered as an indented tree branch under parent-node:\n{stdout}"
    );
    // `tasks -g` should truncate the 12 leaf tasks to 8 IDs + `... (+4 more)`.
    assert!(
        stdout.contains("... (+4 more)"),
        "expected grouped tasks to truncate >8 IDs:\n{stdout}"
    );
}

#[test]
fn python_objects_exceptions_and_stdlib_types_print_fields_and_values() {
    let scratch = support::ScratchDir::new("cli-py-objects");
    let script = scratch.path().join("objects.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        "\
import collections
import dataclasses
import pathlib
import re

@dataclasses.dataclass
class Basket:
    owner: str
    total: float

Point = collections.namedtuple('Point', ['x', 'y'])

def check():
    basket = Basket(owner='ann', total=12.5)
    pt = Point(3, 4)
    rng = range(2, 10, 2)
    z = 1.5 - 2.5j
    m = re.search(r'(\\d+)', 'abc123def')
    p = pathlib.Path('/tmp/demo/file.py')
    val_err = ValueError('bad input')
    os_err = FileNotFoundError(2, 'No such file', '/tmp/missing.txt')
    return basket, pt, rng, z, m, p, val_err, os_err

check()
",
    )
    .expect("write script");
    let bp = format!("break {}:22", script.display());
    let (stdout, _) = piped(
        &[
            "--no-config",
            "--",
            &py.to_string_lossy(),
            &script.to_string_lossy(),
        ],
        &[
            &bp,
            "run",
            "print basket",
            "print pt",
            "print pt.x",
            "print rng",
            "print len(rng)",
            "print rng.step",
            "print z",
            "print z.real",
            "print z.imag",
            "print m",
            "print p",
            "print val_err",
            "print val_err.args",
            "print os_err",
            "print os_err.errno",
            "print os_err.filename",
            "quit",
        ],
    );
    for expected in [
        "Basket(owner='ann', total=12.5)",
        "Point(x=3, y=4)",
        "(int) pt.x = 3",
        "range(2, 10, 2)",
        "len(rng) = 4",
        "rng.step = 2",
        "(1.5-2.5j)",
        "z.real = 1.5",
        "z.imag = -2.5",
        "<re.Match object; span=(3, 6), match='123'>",
        "'/tmp/demo/file.py'",
        "ValueError('bad input')",
        "val_err.args = len=1 ('bad input',)",
        "FileNotFoundError(2, 'No such file', '/tmp/missing.txt')",
        "os_err.errno = 2",
        "os_err.filename = '/tmp/missing.txt'",
    ] {
        assert!(
            stdout.contains(expected),
            "expected `{expected}` in:\n{stdout}"
        );
    }
}

#[test]
fn python_module_level_print_and_locals_list_module_variables() {
    let scratch = support::ScratchDir::new("cli-py-modlevel");
    let script = scratch.path().join("modlevel.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        "\
LIMIT = 10
names = ['a', 'b']
total = 0
for name in names:
    total += len(name)
print(total)
",
    )
    .expect("write script");
    let stdout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        &format!("break {}:6", script.display()),
        "-e",
        "run",
        "-e",
        "print",
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ]));
    assert!(
        !stdout.contains("no variables in scope"),
        "module-level `print` must list module variables:\n{stdout}"
    );
    assert!(stdout.contains("(int) LIMIT = 10"), "{stdout}");
    assert!(stdout.contains("(int) total = 2"), "{stdout}");
    assert!(stdout.contains("(str) name = 'b'"), "{stdout}");
    assert!(
        !stdout.contains("__builtins__"),
        "dunder internals should not clutter module variables:\n{stdout}"
    );
}

#[test]
fn python_call_command_evaluates_in_frame_without_running_code_on_print_or_locals() {
    let scratch = support::ScratchDir::new("cli-py-call");
    let script = scratch.path().join("call_demo.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        "\
repr_calls = 0

class Table:
    def __init__(self, rows):
        self.rows = rows
    @property
    def summary(self):
        return f'Table({len(self.rows)} rows)'
    def __repr__(self):
        global repr_calls
        repr_calls += 1
        return '   a  b\\n0  1  2'

def inspect_table(tbl, nums):
    marker = len(nums)
    return marker

inspect_table(Table([(1, 2)]), [10, 20, 30])
",
    )
    .expect("write script");
    let bp = format!("break {}:15", script.display());
    let (stdout, stderr) = piped(
        &[
            "--no-config",
            "--",
            &py.to_string_lossy(),
            &script.to_string_lossy(),
        ],
        &[
            &bp,
            "run",
            "locals",
            "print tbl",
            "print repr_calls",
            "call tbl",
            "print repr_calls",
            "call repr(tbl)",
            "call tbl.summary",
            "call sum(nums)",
            "call 1 / 0",
            "call",
            "print nums",
            "quit",
        ],
    );
    assert!(
        stdout.contains("(int) repr_calls = 0"),
        "locals and print must not trigger __repr__:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(Table) tbl =\n   a  b\n0  1  2"),
        "expected multi-line call result:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(int) repr_calls = 1"),
        "call tbl should have run __repr__ once:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(str) repr(tbl) = '   a  b\\n0  1  2'"),
        "expected call repr(tbl) string result:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(str) tbl.summary = 'Table(1 rows)'"),
        "expected @property evaluation:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(int) sum(nums) = 60"),
        "expected builtin evaluation:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("ZeroDivisionError") || stdout.contains("ZeroDivisionError"),
        "expected clean Python exception from call 1 / 0:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("usage: call <expression...>")
            || stdout.contains("usage: call <expression...>"),
        "expected usage error for bare call:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(list) nums = len=3 [10, 20, 30]"),
        "session should stay usable after failed call:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn python_finish_displays_returned_values() {
    let scratch = support::ScratchDir::new("cli-py-finish-ret");
    let script = scratch.path().join("ret.py");
    let py = support::python::interpreter("3.14");
    std::fs::write(
        &script,
        "\
def make_int():
    x = 42
    return x

def make_str():
    s = 'hello'
    return s

def make_none():
    y = 1

def main():
    a = make_int()
    b = make_str()
    c = make_none()
    return a, b, c

main()
",
    )
    .expect("write script");
    let bp1 = format!("break {}:2", script.display());
    let bp2 = format!("break {}:6", script.display());
    let bp3 = format!("break {}:10", script.display());
    let (stdout, _) = piped(
        &[
            "--no-config",
            "--",
            &py.to_string_lossy(),
            &script.to_string_lossy(),
        ],
        &[
            &bp1, &bp2, &bp3, "run", "finish", "continue", "finish", "continue", "finish", "quit",
        ],
    );
    for expected in [
        "returned (int) make_int = 42",
        "returned (str) make_str = 'hello'",
        "returned (NoneType) make_none = None",
    ] {
        assert!(
            stdout.contains(expected),
            "expected `{expected}` after finish:\n{stdout}"
        );
    }
}
