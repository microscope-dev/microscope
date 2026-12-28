use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use object::{Object as _, ObjectSection as _, ObjectSegment as _, ObjectSymbol as _};

use microscope::python_agent::{self, hook};

use crate::support::{Reaped, ScratchDir, python};

const PEP_768: [&str; 2] = ["3.14", "3.15t"];

#[test]
fn the_hook_is_a_loadable_exported_function() {
    let bytes = hook::library();
    let file = object::File::parse(bytes.as_slice()).expect("parse the generated hook");
    assert_eq!(file.kind(), object::ObjectKind::Dynamic);
    let symbol = file
        .dynamic_symbols()
        .find(|symbol| symbol.name() == Ok(hook::SYMBOL))
        .expect("the exported hook");
    assert!(symbol.is_global());
    assert!(symbol.is_definition());
    assert_eq!(symbol.kind(), object::SymbolKind::Text);
}

#[test]
fn the_hook_loads_under_older_glibc() {
    let scratch = ScratchDir::new("python-hook-glibc");
    let library = scratch.path().join("hook.so");
    std::fs::write(&library, hook::library()).expect("write the hook");

    for version in ["2.31", "2.35"] {
        let program =
            crate::support::Scenario::fixture(&format!("tls-modules-single-thread-glibc{version}"));
        let output = Command::new(&program)
            .env("LD_PRELOAD", &library)
            .stdin(Stdio::null())
            .output()
            .expect("run the program");
        assert!(output.status.success(), "glibc {version}: {output:?}");
    }
}

#[test]
fn the_command_slot_and_atomic_reader_have_the_declared_abi() {
    let bytes = hook::library();
    let file = object::File::parse(bytes.as_slice()).expect("parse companion");
    let control = file
        .dynamic_symbols()
        .find(|symbol| symbol.name() == Ok(hook::CONTROL_SYMBOL))
        .expect("control object");
    assert_eq!(control.kind(), object::SymbolKind::Data);
    assert_eq!(control.address(), hook::CONTROL_OFFSET as u64);
    assert_eq!(control.address() % 8, 0);
    assert_eq!(control.size(), hook::CONTROL_SIZE as u64);
    let data = file
        .section_by_name(".data")
        .expect("writable section")
        .data()
        .expect("data bytes");
    assert_eq!(&data[..8], hook::CONTROL_MAGIC);
    assert_eq!(&data[20..24], hook::CONTROL_CAPACITY.to_le_bytes());
    assert_eq!(&data[8..20], &[0; 12]);
    assert_eq!(&data[24..hook::CONTROL_HEADER], &[0; 8]);

    let segment = file
        .segments()
        .find(|segment| segment.address() == control.address())
        .expect("control mapping");
    assert_eq!(
        segment.flags(),
        object::SegmentFlags::Elf {
            p_flags: object::elf::PF_R | object::elf::PF_W
        }
    );

    let sequence = file
        .dynamic_symbols()
        .find(|symbol| symbol.name() == Ok(hook::SEQUENCE_SYMBOL))
        .expect("sequence reader");
    assert_eq!(sequence.kind(), object::SymbolKind::Text);

    let text = file.section_by_name(".text").expect("text");
    let offset = usize::try_from(sequence.address() - text.address()).expect("code offset");
    let code = &text.data().expect("code bytes")
        [offset..offset + usize::try_from(sequence.size()).expect("code length")];

    let mut decoder =
        iced_x86::Decoder::with_ip(64, code, sequence.address(), iced_x86::DecoderOptions::NONE);
    assert_eq!(decoder.decode().mnemonic(), iced_x86::Mnemonic::Endbr64);
    let load = decoder.decode();
    assert_eq!(load.mnemonic(), iced_x86::Mnemonic::Mov);
    assert_eq!(load.op0_register(), iced_x86::Register::RAX);
    assert_eq!(load.op1_kind(), iced_x86::OpKind::Memory);
    assert_eq!(load.memory_size(), iced_x86::MemorySize::UInt64);
    assert_eq!(load.ip_rel_memory_address(), control.address() + 8);
    assert_eq!(decoder.decode().mnemonic(), iced_x86::Mnemonic::Ret);
    assert!(!decoder.can_decode(), "exactly one native data load");
}

#[test]
fn monitoring_reconfiguration_and_cleanup() {
    let scratch = ScratchDir::new("python-agent");
    let library = scratch.path().join("hook.so");
    std::fs::write(&library, hook::library()).expect("write the hook");
    let agent = scratch.path().join("agent.py");
    std::fs::write(&agent, python_agent::bootstrap().expect("agent bootstrap"))
        .expect("write the agent");
    let standalone = scratch.path().join("standalone.py");
    std::fs::write(
        &standalone,
        python_agent::script(library.to_str().expect("hook path"), 100, &[], None, 0)
            .expect("whole-state script"),
    )
    .expect("write script");

    for interpreter in ["3.12", "3.13", "3.14", "3.14t", "3.15", "3.15t"] {
        let output = scratch.path().join(format!("{interpreter}.out"));
        let output = fixture_output(
            interpreter,
            "agent.py",
            &[
                agent.as_os_str(),
                library.as_os_str(),
                standalone.as_os_str(),
            ],
            &output,
        );

        assert!(output.contains("AGENT OK"), "{interpreter}: {output}");
    }
}

fn fixture_output(
    interpreter: &str,
    fixture: &str,
    arguments: &[&std::ffi::OsStr],
    output: &std::path::Path,
) -> String {
    let stdout = std::fs::File::create(output).expect("fixture output");
    let mut child = Reaped(
        python::command(interpreter)
            .args(["-I", "-B"])
            .arg(python::fixture(fixture))
            .args(arguments)
            .stdout(stdout.try_clone().expect("share output"))
            .stderr(stdout)
            .stdin(Stdio::null())
            .spawn()
            .expect("run the agent fixture"),
    );

    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("wait for the fixture") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "{interpreter}: {fixture} {arguments:?} timed out: {}",
            std::fs::read_to_string(output).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll
    };

    let output = std::fs::read_to_string(output).expect("read fixture output");
    assert!(
        status.success(),
        "{interpreter} {fixture} {arguments:?} {status:?}: {output}"
    );

    output
}

const AGENT_FIXTURES: [(&str, &str, &[&str]); 6] = [
    (
        "agent_safety.py",
        "SAFETY AGENT",
        &[
            "fork",
            "fork_again",
            "drain",
            "drain_together",
            "drain_race",
            "hook_interrupt",
            "arming_fault",
            "reentry",
            "keyboard",
            "exit",
            "custom",
            "cancelled",
            "timeout",
            "malformed",
            "interrupt_race",
            "reentry_race",
        ],
    ),
    ("agent_races.py", "RACE", &["capture", "disable"]),
    ("agent_control.py", "CONTROL AGENT", &["chain", "batch"]),
    (
        "agent_discovery.py",
        "DISCOVERY",
        &[
            "repeat",
            "fault",
            "resumed",
            "delegated",
            "identity",
            "gc",
            "reused",
            "coexist",
            "coexist_matching",
            "running",
            "together",
            "matching",
        ],
    ),
    (
        "agent_stepping.py",
        "STEPPING AGENT",
        &[
            "over",
            "into",
            "out",
            "recursion",
            "generator",
            "coroutine",
            "exception",
            "outermost",
            "mismatch",
            "late",
            "threads",
            "reconfigured",
            "malformed",
        ],
    ),
    (
        "agent_exceptions.py",
        "EXCEPTIONS AGENT",
        &["raised", "off", "internal", "malformed", "uncaught"],
    ),
];

fn write_agent_source(dir: &std::path::Path) -> std::path::PathBuf {
    let agent_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/microscope-lang-python/src/runtime/agent");
    let mut parts: Vec<std::path::PathBuf> = std::fs::read_dir(&agent_dir)
        .expect("read agent module directory")
        .map(|entry| entry.expect("agent module entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("py"))
        .collect();
    parts.sort();
    assert!(!parts.is_empty(), "expected modular agent/*.py sources");
    let combined = parts
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("read agent module"))
        .collect::<Vec<_>>()
        .join("\n");
    let out = dir.join("agent_source.py");
    std::fs::write(&out, combined).expect("write combined agent source");
    out
}

fn write_agent_batch(scratch: &ScratchDir) -> (std::path::PathBuf, String) {
    let hook_bytes = hook::library();
    let source = write_agent_source(scratch.path());
    let runner = scratch.path().join("agent_batch_runner.py");
    std::fs::write(
        &runner,
        concat!(
            "import json, os, runpy, sys\n",
            "plan = json.loads(sys.argv[1])\n",
            "for path, argv in plan[:-1]:\n",
            "    sys.argv = [path, *argv]\n",
            "    runpy.run_path(path, run_name='__main__')\n",
            "sys.stdout.flush()\n",
            "sys.stderr.flush()\n",
            "last_path, last_argv = plan[-1]\n",
            "os.execv(sys.executable, [sys.executable, '-I', '-B', last_path, *last_argv])\n",
        ),
    )
    .expect("write agent batch runner");

    let plan: Vec<_> = AGENT_FIXTURES
        .iter()
        .enumerate()
        .map(|(index, (fixture, _, modes))| {
            let library = scratch.path().join(format!("hook-{index}.so"));
            std::fs::write(&library, &hook_bytes).expect("write control companion");
            serde_json::json!([
                python::fixture(fixture).to_str().expect("UTF-8 fixture"),
                [
                    source.to_str().expect("UTF-8 agent.py"),
                    &modes.join(","),
                    library.to_str().expect("UTF-8 hook.so"),
                ]
            ])
        })
        .collect();
    (runner, serde_json::Value::Array(plan).to_string())
}

#[test]
fn monitoring_callbacks_survive_reconfiguration_and_code_reuse() {
    let scratch = ScratchDir::new("python-agent-races");
    let (runner, plan_json) = write_agent_batch(&scratch);

    let interpreters = ["3.12", "3.13", "3.14", "3.14t", "3.15", "3.15t"];
    std::thread::scope(|scope| {
        for interpreter in interpreters {
            let runner = &runner;
            let plan_json = &plan_json;
            let scratch = &scratch;
            scope.spawn(move || {
                let output_path = scratch.path().join(format!("{interpreter}-batch.out"));
                let output = fixture_output(
                    interpreter,
                    runner.to_str().expect("UTF-8 runner"),
                    &[std::ffi::OsStr::new(plan_json)],
                    &output_path,
                );
                for (_, prefix, modes) in AGENT_FIXTURES {
                    for mode in modes {
                        assert!(
                            output
                                .lines()
                                .any(|line| line == format!("{prefix} OK {mode}")),
                            "{interpreter}: missing `{prefix} OK {mode}` in:\n{output}"
                        );
                    }
                }
            });
        }
    });
}

#[tokio::test]
async fn native_reports_cross_the_public_debugger_boundary() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, BreakpointSpec, Condition, ExitStatus, StopReason};

    let scratch = ScratchDir::new("python-agent-native");
    let library = scratch.path().join("hook.so");
    let script = scratch.path().join("agent.py");
    std::fs::write(&library, hook::library()).expect("write hook");
    std::fs::write(&script, python_agent::bootstrap().expect("bootstrap")).expect("write agent");

    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop_with_exceptions(
            interpreter,
            "agent.py",
            &[
                script.to_str().expect("script path"),
                library.to_str().expect("hook path"),
                "--native",
            ],
            vec![(
                BreakpointSpec::Function(hook::SYMBOL.to_owned()),
                BreakpointOptions {
                    condition: Some(Condition::parse("$rdi == 1").expect("hook condition")),
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
            Some(microscope::ExceptionStops::NONE),
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );

        let trace = session
            .scenario
            .operation("hook backtrace", session.scenario.handle().backtrace())
            .await;
        assert!(
            trace.frames.iter().any(|frame| frame
                .recorded
                .as_ref()
                .is_some_and(|recorded| &*recorded.function == "target")),
            "{interpreter}: {trace:#?}"
        );
        assert_eq!(
            trace.termination,
            microscope::UnwindTermination::Complete,
            "{interpreter}"
        );
        assert!(trace.unfollowed.is_empty(), "{interpreter}: {trace:#?}");

        let registers = session
            .scenario
            .operation("hook arguments", session.scenario.handle().registers())
            .await;

        for (name, expected) in [("rdi", 1_u64), ("rsi", 42), ("rdx", 0)] {
            let value = registers
                .registers
                .iter()
                .find(|value| &*value.register.name == name)
                .and_then(|value| value.bytes.as_ref())
                .expect("hook register");
            assert_eq!(
                value.as_ref(),
                expected.to_le_bytes(),
                "{interpreter}: {name}"
            );
        }

        let reason = session.scenario.resume_to_stop().await;
        assert!(
            matches!(reason, StopReason::RuntimeEvent { ref description } if description.contains("invalid Python agent")),
            "{interpreter}: {reason:?}"
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn bootstrap_failure_reports_its_generation_through_the_owned_library() {
    use crate::session::PythonSession;
    use microscope::{ExitStatus, StopReason};
    let scratch = ScratchDir::new("python-agent-failed-bootstrap");
    let library = scratch.path().join("hook.so");
    let bootstrap = scratch.path().join("bootstrap.py");
    std::fs::write(&library, hook::library()).expect("write hook");
    std::fs::write(&bootstrap, python_agent::bootstrap().expect("bootstrap"))
        .expect("write script");

    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop_with_exceptions(
            interpreter,
            "agent.py",
            &[
                bootstrap.to_str().expect("script"),
                library.to_str().expect("library"),
                "--failed-bootstrap",
            ],
            Vec::new(),
            Some(microscope::ExceptionStops::NONE),
        )
        .await;
        assert!(
            matches!(reason, StopReason::RuntimeEvent { ref description } if description.contains("generation 1") && description.contains("initialization failed")),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );
        assert!(session.output().contains("FAILED BOOTSTRAP OK"));
        session.shutdown().await;
    }
}

#[tokio::test]
async fn user_reentry_and_interruptions_are_visible_at_the_native_boundary_on_3_14() {
    user_reentry_and_interruptions_are_visible_at_the_native_boundary("3.14").await;
}

#[tokio::test]
async fn user_reentry_and_interruptions_are_visible_at_the_native_boundary_on_3_15t() {
    user_reentry_and_interruptions_are_visible_at_the_native_boundary("3.15t").await;
}

async fn user_reentry_and_interruptions_are_visible_at_the_native_boundary(interpreter: &str) {
    use crate::session::PythonSession;
    use microscope::{ExitStatus, StopReason};
    let scratch = ScratchDir::new("python-agent-safety-native");
    let library = scratch.path().join("hook.so");
    std::fs::write(&library, hook::library()).expect("write companion");
    let source = write_agent_source(scratch.path());
    {
        for (mode, description) in [
            ("reentry", "monitoring coverage is unconfirmed"),
            ("keyboard", "interruption is preserved"),
        ] {
            let (mut session, reason, _) = PythonSession::launch_to_stop_with_exceptions(
                interpreter,
                "agent_safety.py",
                &[
                    source.to_str().expect("source path"),
                    mode,
                    library.to_str().expect("library path"),
                    "--native",
                ],
                Vec::new(),
                Some(microscope::ExceptionStops::NONE),
            )
            .await;
            assert!(
                matches!(reason, StopReason::RuntimeEvent { description: ref reported } if reported.contains(description)),
                "{interpreter} {mode}: {reason:?}: {}",
                session.output()
            );
            assert_eq!(
                session.scenario.resume_to_stop().await,
                StopReason::Exited(ExitStatus::Code(0)),
                "{interpreter} {mode}"
            );
            assert!(
                session
                    .output()
                    .lines()
                    .any(|line| line == format!("SAFETY AGENT OK {mode}")),
                "{interpreter} {mode}: {}",
                session.output()
            );
            session.shutdown().await;
        }
    }
}

#[tokio::test]
async fn a_python_line_breakpoint_installs_without_cooperation_and_retires_its_files() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, BreakpointSpec, ExitStatus, LineNumber, StopReason};
    let source = python::fixture("control.py");
    let text = std::fs::read_to_string(&source).expect("read fixture");
    let line = LineNumber::new(
        text.lines()
            .position(|line| line.contains("# TARGET_LINE"))
            .expect("marked line") as u64
            + 1,
    )
    .expect("nonzero line");

    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control.py",
            &[],
            vec![(
                BreakpointSpec::Source {
                    path: source.clone(),
                    line,
                },
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { address: None, ref hits } if hits.len() == 1),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );

        let trace = session
            .scenario
            .operation(
                "Python breakpoint backtrace",
                session.scenario.handle().backtrace(),
            )
            .await;
        assert!(
            trace
                .frames
                .iter()
                .any(
                    |frame| frame.recorded.as_ref().is_some_and(|recorded| recorded
                        .function
                        .as_ref()
                        == "target"
                        && recorded
                            .place
                            .as_ref()
                            .is_some_and(|place| u64::from(place.line) == line.get()))
                ),
            "{interpreter}: {trace:#?}"
        );

        let output = session.output();
        let library = output
            .lines()
            .find_map(|line| line.strip_prefix("AGENT LIBRARY "))
            .expect("the application reports the installed transport's private path");
        let directory = std::path::Path::new(library)
            .parent()
            .expect("private parent")
            .to_owned();

        let mut entries = std::fs::read_dir(&directory)
            .expect("agent directory")
            .map(|entry| entry.expect("owned file").file_name())
            .collect::<Vec<_>>();
        entries.sort();

        assert_eq!(
            entries,
            [
                std::ffi::OsString::from("hook.so"),
                std::ffi::OsString::from("owner.pid"),
                std::ffi::OsString::from("wake"),
            ],
            "acknowledged source has been retired"
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}"
        );
        assert!(
            session.output().contains("CONTROL RESULT 42"),
            "{interpreter}: {}",
            session.output()
        );
        session.shutdown().await;

        assert!(
            !directory.exists(),
            "{interpreter}: leaked {}",
            directory.display()
        );
    }
}

fn control_line(fixture: &str, marker: &str) -> microscope::BreakpointSpec {
    let path = python::fixture(fixture);
    let text = std::fs::read_to_string(&path).expect("read fixture");
    let line = text
        .lines()
        .position(|line| line.contains(marker))
        .expect("marked line") as u64
        + 1;
    microscope::BreakpointSpec::Source {
        path,
        line: microscope::LineNumber::new(line).expect("nonzero line"),
    }
}

#[tokio::test]
async fn automatic_configuration_is_pending_until_acknowledged_and_edits_supersede_old_sites() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExitStatus, StopReason};
    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control_reconfigure.py",
            &[],
            vec![(
                control_line("control_reconfigure.py", "# FIRST_LINE"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );

        let snapshot = session.scenario.snapshot().await;
        let first = snapshot.breakpoints.first().expect("first site");
        assert!(
            first.pending_locations.is_empty(),
            "{interpreter}: {first:?}"
        );
        let first = first.id;
        let second = session
            .scenario
            .add_breakpoint_spec(control_line("control_reconfigure.py", "# SECOND_LINE"))
            .await;
        assert!(
            !second.pending_locations.is_empty(),
            "publication alone cannot establish readiness: {second:?}"
        );
        let snapshot = session.scenario.snapshot().await;
        let kept = snapshot
            .breakpoints
            .iter()
            .find(|breakpoint| breakpoint.id == first)
            .expect("the first breakpoint");
        assert!(
            kept.pending_locations.is_empty(),
            "{interpreter}: the agent holds the old configuration or the new, and both keep the \
             first site: {kept:?}"
        );
        session.scenario.remove_breakpoint(first).await;

        for _ in 0..3 {
            let reason = session.scenario.resume_to_stop().await;
            assert!(
                matches!(reason, StopReason::Breakpoint { ref hits, .. } if hits.len() == 1 && hits[0].breakpoint == second.id),
                "{interpreter}: {reason:?}: {}",
                session.output()
            );
            let snapshot = session.scenario.snapshot().await;
            assert!(
                snapshot.breakpoints[0].pending_locations.is_empty(),
                "{interpreter}: {:?}",
                snapshot.breakpoints
            );
        }

        session.scenario.remove_breakpoint(second.id).await;
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}: {}",
            session.output()
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn a_free_threaded_monitoring_agent_refuses_thread_only_resume_without_consuming_the_stop() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExceptionDisposition, ResumeScope, StopReason, ThreadId};
    for interpreter in ["3.14t", "3.15t"] {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control.py",
            &[],
            vec![(
                control_line("control.py", "# TARGET_LINE"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );

        let snapshot = session.scenario.snapshot().await;
        let stop = snapshot.stop_id.expect("public stop");
        let microscope::InferiorState::Stopped { process_id, .. } = snapshot.inferior else {
            panic!("not stopped")
        };

        let result = session
            .scenario
            .attempt(
                "thread-only resume refusal",
                session.scenario.handle().continue_execution(
                    stop,
                    ResumeScope::Thread(ThreadId::new(process_id.get())),
                    ExceptionDisposition::Pass,
                ),
            )
            .await;
        assert!(
            result.is_err(),
            "{interpreter}: unsafe thread-only resume was accepted: {result:?}"
        );
        assert!(result.unwrap_err().to_string().contains("process-wide"));
        assert_eq!(session.scenario.snapshot().await.stop_id, Some(stop));
        session.shutdown().await;
    }
}

fn main_thread(truth: &[Vec<String>]) -> microscope::ThreadId {
    truth
        .iter()
        .find(|fields| fields[0] == "thread" && fields[3] == "printer")
        .and_then(|fields| fields[1].parse().ok())
        .map(microscope::ThreadId::new)
        .expect("the fixture names its main thread")
}

async fn step_into_the_loop(
    session: &mut crate::session::PythonSession,
    main: microscope::ThreadId,
    interpreter: &str,
) {
    let mut steps = 0;

    loop {
        let trace = session.backtrace(main).await;
        let looping = trace
            .frames
            .iter()
            .find_map(|frame| frame.symbol.as_ref())
            .is_some_and(|symbol| {
                symbol.name.starts_with("_TAIL_CALL_")
                    || symbol.name.starts_with("_PyEval_EvalFrameDefault")
            });

        if looping {
            return;
        }
        steps += 1;
        assert!(
            steps < 100_000,
            "{interpreter}: never stepped back into the loop: {trace:#?}"
        );
        session
            .scenario
            .operation(
                "select the main thread",
                session.scenario.handle().select_context(main),
            )
            .await;
        session
            .scenario
            .step_to_stop(microscope::StepKind::Instruction)
            .await;
    }
}

#[tokio::test]
async fn an_agent_installs_from_a_thread_paused_among_the_loops_instructions() {
    use crate::session::PythonSession;
    use microscope::StopReason;
    for interpreter in ["3.14", "standalone-3.14", "3.15t"] {
        let mut session =
            PythonSession::launch_without_exceptions(interpreter, "control_spin.py", &[]).await;
        let truth = session.stop_at("initial").await;
        let main = main_thread(&truth);
        session.go_on().await;
        session.wait_for_output("SPINNING").await;
        session.pause().await;
        step_into_the_loop(&mut session, main, interpreter).await;

        session
            .scenario
            .add_breakpoint_spec(control_line("control_spin.py", "# TARGET_LINE"))
            .await;
        session.resume().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn an_automatic_agent_detaches_disarms_and_can_be_installed_by_a_new_session() {
    use crate::session::PythonSession;
    use microscope::StopReason;
    for interpreter in PEP_768 {
        let (mut session, _) =
            PythonSession::attach_at(interpreter, "control_attach.py", "initial").await;
        session
            .scenario
            .add_breakpoint_spec(control_line("control_attach.py", "# TARGET_LINE"))
            .await;
        session.go_on().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );

        let trace = session.scenario.snapshot().await;
        assert!(trace.breakpoints[0].pending_locations.is_empty());
        let mut session = session.reattach_at("detached").await;
        assert!(
            session
                .output()
                .contains("DETACHED TOOLS [None, None, None, None, None, None]"),
            "{interpreter}: {}",
            session.output()
        );
        session
            .scenario
            .add_breakpoint_spec(control_line("control_attach.py", "# TARGET_LINE"))
            .await;
        session.go_on().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        session.detach_and_finish().await;
    }
}

#[tokio::test]
async fn a_detach_withdraws_a_request_no_thread_has_taken() {
    use crate::session::PythonSession;
    for interpreter in PEP_768 {
        let (mut session, truth) = PythonSession::attach_without_exceptions_at(
            interpreter,
            "control_spin.py",
            &["--release"],
            "initial",
        )
        .await;
        let main = main_thread(&truth);
        session.go_on().await;
        session.wait_for_output("SPINNING").await;
        session.pause().await;
        step_into_the_loop(&mut session, main, interpreter).await;

        let site = session
            .scenario
            .add_breakpoint_spec(control_line("control_spin.py", "# TARGET_LINE"))
            .await;
        assert!(
            site.pending_locations
                .iter()
                .any(|pending| pending.reason.contains("acknowledge")),
            "{interpreter}: the request is outstanding: {site:?}"
        );

        session.release();
        let session = session.reattach_at("released").await;
        assert!(
            session
                .output()
                .contains("RELEASED TOOLS [None, None, None, None, None, None]"),
            "{interpreter}: the withdrawn request ran: {}",
            session.output()
        );
        session.detach_and_finish().await;
    }
}

#[tokio::test]
async fn exec_retires_old_agent_files_and_reinstalls_before_the_next_requested_line() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExitStatus, StopReason};
    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control_exec.py",
            &[],
            vec![(
                control_line("control_exec.py", "# TARGET_LINE"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );
        session
            .scenario
            .operation("catch exec", session.scenario.handle().set_exec_stops(true))
            .await;

        let reason = session.scenario.resume_to_stop().await;
        assert_eq!(
            reason,
            StopReason::Exec { followed: true },
            "{interpreter}: {}",
            session.output()
        );

        let output = session.output();
        let old = output
            .lines()
            .find_map(|line| line.strip_prefix("AGENT LIBRARY "))
            .expect("first installation");
        let old = std::path::Path::new(old).parent().expect("agent parent");
        assert!(
            !old.exists(),
            "{interpreter}: exec retained {}",
            old.display()
        );
        let reason = session.scenario.resume_to_stop().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}: {}",
            session.output()
        );

        let output = session.output();
        let paths = output
            .lines()
            .filter_map(|line| line.strip_prefix("AGENT LIBRARY "))
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 2, "{interpreter}: {output}");
        assert_ne!(paths[0], paths[1]);
        assert!(paths.iter().all(|path| {
            !std::path::Path::new(path)
                .parent()
                .expect("agent parent")
                .exists()
        }));
        session.shutdown().await;
    }
}

#[tokio::test]
async fn exec_retires_a_launch_bootstrap() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExitStatus, StopReason};
    for interpreter in ["3.12", "3.13"] {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control_exec.py",
            &["--park"],
            vec![(
                control_line("control_exec.py", "# TARGET_LINE"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );
        session
            .scenario
            .operation("catch exec", session.scenario.handle().set_exec_stops(true))
            .await;
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exec { followed: true },
            "{interpreter}: {}",
            session.output()
        );

        let output = session.output();
        let bootstrap = output
            .lines()
            .find_map(|line| line.strip_prefix("BOOTSTRAP "))
            .unwrap_or_else(|| panic!("{interpreter}: no bootstrap in:\n{output}"));
        assert!(
            !std::path::Path::new(bootstrap).exists(),
            "{interpreter}: exec retained {bootstrap}"
        );

        session.resume().await;
        session.wait_for_output("PARKED").await;
        session.pause().await;

        let breakpoints = session.scenario.snapshot().await.breakpoints;
        assert!(
            breakpoints[0].pending_locations.iter().any(|place| place
                .reason
                .contains("need microscope to launch the interpreter")),
            "{interpreter}: {breakpoints:?}"
        );

        session.go_on().await;
        assert_eq!(
            session.finish_run().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}: {}",
            session.output()
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn exhausted_monitoring_tools_report_failure_and_preserve_application_tools() {
    use crate::session::PythonSession;
    use microscope::StopReason;
    for interpreter in PEP_768 {
        let (mut session, _) =
            PythonSession::attach_at(interpreter, "control_failure.py", "initial").await;
        session
            .scenario
            .add_breakpoint_spec(control_line("control_failure.py", "# TARGET_LINE"))
            .await;
        session.go_on().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::RuntimeEvent { ref description } if description.contains("tool") && description.contains("generation")),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );

        let snapshot = session.scenario.snapshot().await;
        assert!(!snapshot.breakpoints[0].pending_locations.is_empty());
        assert!(
            snapshot.breakpoints[0].pending_locations[0]
                .reason
                .contains("tool"),
            "{interpreter}: {:?}",
            snapshot.breakpoints
        );

        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(microscope::ExitStatus::Code(0)),
            "{interpreter}: {}",
            session.output()
        );
        assert!(session.output().contains("APPLICATION TOOLS ['application-0', 'application-1', 'application-2', 'application-3', 'application-4', 'application-5']"), "{interpreter}: {}", session.output());
        session.shutdown().await;
    }
}

#[tokio::test]
async fn steps_are_as_prompt_while_an_acknowledgement_is_outstanding() {
    use crate::session::PythonSession;
    use microscope::{StepKind, StopReason};
    const STEPS: u32 = 60;

    let (mut session, _) = PythonSession::attach_at("3.14", "control_noack.py", "initial").await;
    let first = session
        .scenario
        .add_breakpoint_spec(control_line("control_noack.py", "# FIRST_LINE"))
        .await;
    session.go_on().await;
    let reason = session.finish_run().await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    session.resume().await;
    session.stop_at("faulted").await;
    session.release();

    let steps = async |session: &mut PythonSession| {
        let recording =
            microscope::timings::Recording::start(microscope::timings::Options::default())
                .expect("no other timings recording in this test's process");
        for _ in 0..STEPS {
            let reason = session.scenario.step_to_stop(StepKind::Instruction).await;
            assert_eq!(
                reason,
                StopReason::Step {
                    kind: StepKind::Instruction
                }
            );
        }

        let counters = recording.finish().expect("the timings report").counters;
        let count = |name: &str| counters.get(name).copied().unwrap_or(0);
        (
            count("agent_outstanding_messages"),
            count("agent_poll_sleeps"),
        )
    };

    let acknowledged = steps(&mut session).await;
    assert_eq!(acknowledged, (0, 0), "(outstanding messages, poll sleeps)");

    session.scenario.remove_breakpoint(first.id).await;
    let snapshot = session.scenario.snapshot().await;
    let second = session
        .scenario
        .add_breakpoint_spec(control_line("control_noack.py", "# SECOND_LINE"))
        .await;
    assert!(
        second
            .pending_locations
            .iter()
            .any(|pending| pending.reason.contains("acknowledge")),
        "{second:?} {:?}",
        snapshot.breakpoints
    );

    let (outstanding, poll_sleeps) = steps(&mut session).await;
    assert_eq!(
        poll_sleeps, 0,
        "{STEPS} steps slept in a poll {poll_sleeps} times"
    );
    let after = session.scenario.snapshot().await;
    let still_pending = after
        .breakpoints
        .iter()
        .any(|bp| bp.id == second.id && !bp.pending_locations.is_empty());
    assert!(
        outstanding >= u64::from(STEPS) || (!still_pending && outstanding > 0),
        "{STEPS} steps took {outstanding} messages with the acknowledgement outstanding (still_pending={still_pending})"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn removing_all_sites_then_reactivating_uses_a_fresh_source_request() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExitStatus, StopReason};
    for interpreter in PEP_768 {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "control_reconfigure.py",
            &[],
            vec![(
                control_line("control_reconfigure.py", "# FIRST_LINE"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}"
        );

        for marker in ["# FIRST_LINE", "# SECOND_LINE"] {
            session.scenario.remove_all_breakpoints().await;
            let site = session
                .scenario
                .add_breakpoint_spec(control_line("control_reconfigure.py", marker))
                .await;
            assert!(!site.pending_locations.is_empty());

            let reason = session.scenario.resume_to_stop().await;
            assert!(
                matches!(reason, StopReason::Breakpoint { ref hits, .. } if hits.len() == 1 && hits[0].breakpoint == site.id),
                "{interpreter}: {reason:?}: {}",
                session.output()
            );
        }

        session.scenario.remove_all_breakpoints().await;
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}: {}",
            session.output()
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn unsupported_python_injection_is_visible_even_for_pending_breakpoints() {
    use crate::session::PythonSession;
    use microscope::BreakpointOptions;
    for interpreter in ["3.12", "3.13"] {
        let (session, _) =
            PythonSession::attach_at(interpreter, "control_attach.py", "initial").await;
        let site = session
            .scenario
            .operation(
                "unsupported pending breakpoint",
                session.scenario.handle().add_breakpoint_with(
                    control_line("control_attach.py", "# TARGET_LINE"),
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
            )
            .await;
        assert!(
            !site.pending_locations.is_empty(),
            "{interpreter}: unsupported injection lost its reason: {site:?}"
        );

        assert!(
            site.pending_locations[0]
                .reason
                .contains("need microscope to launch the interpreter"),
            "{interpreter}: {site:?}"
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn automatic_agents_use_target_process_ids_in_a_nested_pid_namespace() {
    use crate::session::PythonSession;
    use microscope::StopReason;
    for interpreter in PEP_768 {
        let (mut session, _) = PythonSession::attach_in_pid_namespace_at(
            interpreter,
            "control_attach.py",
            "initial",
            &["--namespace"],
        )
        .await;
        session
            .scenario
            .add_breakpoint_spec(control_line("control_attach.py", "# TARGET_LINE"))
            .await;
        session.go_on().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        let mut session = session.reattach_at("detached").await;
        assert!(
            session
                .output()
                .contains("DETACHED TOOLS [None, None, None, None, None, None]")
        );
        session
            .scenario
            .add_breakpoint_spec(control_line("control_attach.py", "# TARGET_LINE"))
            .await;
        session.go_on().await;
        let reason = session.finish_run().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: {reason:?}: {}",
            session.output()
        );
        session.detach_and_finish().await;
    }
}

#[tokio::test]
async fn attach_hits_bursty_worker_and_retracts_idle_thread_requests() {
    use microscope::{Debugger, ProcessId, StopReason};
    use std::io::BufRead as _;
    use std::process::Stdio;

    for interpreter in ["3.14", "3.14t"] {
        let mut cmd = std::process::Command::new(python::interpreter(interpreter));
        cmd.arg(python::fixture("attach_bursty_worker.py"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in python::environment() {
            if let Some(value) = value {
                cmd.env(key, value);
            } else {
                cmd.env_remove(key);
            }
        }
        let mut child = cmd.spawn().expect("spawn attach_bursty_worker");

        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let mut stderr = child.stderr.take().expect("child stderr");
        let mut reader = std::io::BufReader::new(stdout);
        let mut ready = String::new();
        reader.read_line(&mut ready).expect("read READY");
        assert!(ready.contains("READY"), "{interpreter}: {ready}");

        let pid = ProcessId::new(u64::from(child.id()));
        let debug_files = microscope::DebugFileOptions {
            directories: python::debug_directory(interpreter).into_iter().collect(),
            ..microscope::DebugFileOptions::default()
        };
        let debugger = Debugger::new_with(python::interpreter(interpreter), &debug_files)
            .expect("create debugger");
        let handle = debugger.handle();
        let stop_id = handle
            .attach_process(pid)
            .await
            .expect("attach to bursty worker");
        let _bp = handle
            .add_breakpoint_with(
                control_line("attach_bursty_worker.py", "# BURST_LINE"),
                microscope::BreakpointOptions {
                    pending: true,
                    ..microscope::BreakpointOptions::default()
                },
            )
            .await
            .expect("add breakpoint in bursty worker");

        let mut events = handle.subscribe();
        handle
            .continue_execution(
                stop_id,
                microscope::ResumeScope::Process(pid),
                microscope::ExceptionDisposition::Pass,
            )
            .await
            .expect("continue attached process");
        let reason = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                match events.recv().await {
                    Ok(microscope::DebuggerEvent::InferiorStopped { reason, .. }) => {
                        break reason;
                    }
                    Ok(_) => {}
                    Err(error) => panic!("event stream failed: {error}"),
                }
            }
        })
        .await
        .expect("breakpoint hit in bursty worker timed out");
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: expected Breakpoint stop, got {reason:?}"
        );

        debugger.shutdown().await.expect("detach cleanly");
        drop(stdin);

        let status = child.wait().expect("wait for child exit");
        let mut rest_out = String::new();
        let _ = std::io::Read::read_to_string(&mut reader, &mut rest_out);
        let mut err_text = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut err_text);

        assert!(
            status.success(),
            "{interpreter}: child exited with {status}\nstdout: {rest_out}\nstderr: {err_text}"
        );
        assert!(
            rest_out.contains("IDLE WOKE") && rest_out.contains("DONE"),
            "{interpreter}: missing IDLE WOKE / DONE in:\n{rest_out}\nstderr:\n{err_text}"
        );
        assert!(
            !err_text.contains("Can't open debugger script"),
            "{interpreter}: idle thread printed leftover PEP 768 error:\n{err_text}"
        );
    }
}

#[tokio::test]
async fn breakpoint_overhead_stays_near_native_speed_across_calls_and_lines() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, BreakpointSpec, ExitStatus, StopReason};

    let parse_elapsed_ms = |output: &str| -> f64 {
        output
            .lines()
            .find_map(|line| line.strip_prefix("ELAPSED_MS "))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|ms| ms.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("missing ELAPSED_MS in output:\n{output}"))
    };

    for interpreter in ["3.14", "3.14t"] {
        let mut base_cmd = Command::new(python::interpreter(interpreter));
        base_cmd.arg(python::fixture("overhead_disable.py"));
        for (key, value) in python::environment() {
            if let Some(value) = value {
                base_cmd.env(key, value);
            } else {
                base_cmd.env_remove(key);
            }
        }
        let base_out = base_cmd.output().expect("run baseline overhead_disable.py");
        assert!(base_out.status.success(), "{interpreter}: baseline failed");
        let baseline_ms = parse_elapsed_ms(&String::from_utf8_lossy(&base_out.stdout));

        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "overhead_disable.py",
            &[],
            vec![
                (
                    control_line("overhead_disable.py", "# DONE_LINE"),
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
                (
                    BreakpointSpec::Source {
                        path: "nosuch.py".into(),
                        line: microscope::LineNumber::new(1).expect("line"),
                    },
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
            ],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: expected breakpoint on DONE_LINE, got {reason:?}"
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}"
        );
        let debug_ms = parse_elapsed_ms(&session.output());
        session.shutdown().await;

        let max_allowed_ms = (baseline_ms * 8.0).max(250.0);
        assert!(
            debug_ms <= max_allowed_ms,
            "{interpreter}: breakpoint overhead too high: debug={debug_ms:.2}ms vs baseline={baseline_ms:.2}ms (max={max_allowed_ms:.2}ms)"
        );
    }
}

#[tokio::test]
async fn breakpoints_never_swallow_sigalrm_leak_getframe_or_disarm_on_recursion() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, BreakpointSpec, ExitStatus, StopReason};

    for interpreter in ["3.14", "3.14t"] {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "exception_safety.py",
            &[],
            vec![
                (
                    BreakpointSpec::Source {
                        path: "nosuch.py".into(),
                        line: microscope::LineNumber::new(1).expect("line"),
                    },
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
                (
                    control_line("exception_safety.py", "# AFTER_LINE"),
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
            ],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: expected AFTER_LINE breakpoint after SIGALRM, del _getframe, and RecursionError; got {reason:?}\noutput:\n{}",
            session.output()
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}"
        );
        let output = session.output();
        session.shutdown().await;

        assert!(
            output.contains("TIMEOUT_OK"),
            "{interpreter}: SIGALRM Timeout was swallowed!\n{output}"
        );
        assert!(
            output.contains("GETFRAME_OK_2"),
            "{interpreter}: del sys._getframe leaked AttributeError!\n{output}"
        );
        assert!(
            output.contains("RECURSION_OK"),
            "{interpreter}: RecursionError failed!\n{output}"
        );
        assert!(
            output.contains("AFTER 99"),
            "{interpreter}: missing AFTER 99!\n{output}"
        );
    }
}

#[tokio::test]
async fn fork_under_python_312_and_313_emits_no_multithreaded_deprecation_warning() {
    use crate::session::PythonSession;
    use microscope::{BreakpointOptions, ExitStatus, StopReason};

    for interpreter in ["3.12", "3.13"] {
        let (mut session, reason, _) = PythonSession::launch_to_stop(
            interpreter,
            "fork_no_warning.py",
            &[],
            vec![(
                control_line("fork_no_warning.py", "# AFTER_FORKS"),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )],
        )
        .await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{interpreter}: expected AFTER_FORKS breakpoint, got {reason:?}\noutput:\n{}",
            session.output()
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{interpreter}"
        );
        let output = session.output();
        session.shutdown().await;

        assert!(
            output.contains("DEPRECATION_WARNINGS 0"),
            "{interpreter}: os.fork() emitted multi-threaded DeprecationWarning!\n{output}"
        );
        assert!(
            output.contains("AFTER_FORKS 7"),
            "{interpreter}: missing AFTER_FORKS 7\n{output}"
        );
    }
}

#[test]
fn missing_ctypes_reports_clean_init_error_instead_of_crashing_target() {
    let scratch = ScratchDir::new("python-init-error");
    let library = scratch.path().join("hook.so");
    std::fs::write(&library, hook::library()).expect("write hook");
    let source = python_agent::script(
        library.to_str().expect("library path"),
        1,
        &[("LINE", 1, 1, "app.py", 1, "", None, None, None, 0)],
        None,
        0,
    )
    .expect("generate agent script");

    let mut wrapped = String::from("import sys\nsys.modules['ctypes'] = None\ntry:\n");
    for line in source.lines() {
        wrapped.push_str("    ");
        wrapped.push_str(line);
        wrapped.push('\n');
    }
    wrapped.push_str("except Exception:\n    pass\nprint('PROGRAM_SURVIVED')\n");

    let mut cmd = Command::new(python::interpreter("3.14"));
    cmd.args(["-I", "-c", &wrapped]);
    let output = cmd.output().expect("run missing-ctypes test");
    assert!(
        output.status.success(),
        "program crashed!\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("PROGRAM_SURVIVED"),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let init_err = std::fs::read_to_string(scratch.path().join("init-error.txt"))
        .expect("init-error.txt should be written");
    assert!(
        init_err.contains("ModuleNotFoundError") || init_err.contains("ImportError"),
        "unexpected init-error.txt: {init_err}"
    );
}

fn spawn_line_reader(
    stream: std::process::ChildStdout,
) -> (
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<String>,
) {
    use std::io::BufRead as _;

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let handle = std::thread::spawn(move || {
        let mut br = std::io::BufReader::new(stream);
        let mut all = String::new();
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            all.push_str(&line);
            let _ = tx.send(line.clone());
            line.clear();
        }
        all
    });
    (rx, handle)
}

fn run_kill9_attached_python_case(
    ms_bin: &std::path::Path,
    fixture: &std::path::Path,
    tick_line: usize,
    mode: &str,
) {
    use std::io::{Read as _, Write as _};

    let mut target_cmd = Command::new(python::interpreter("3.14"));
    target_cmd
        .arg(fixture)
        .arg(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in python::environment() {
        if let Some(value) = value {
            target_cmd.env(key, value);
        } else {
            target_cmd.env_remove(key);
        }
    }
    let mut target = target_cmd.spawn().expect("spawn kill9_target");
    let mut target_stdin = target.stdin.take().expect("target stdin");
    let mut target_stderr = target.stderr.take().expect("target stderr");
    let (target_rx, target_thread) =
        spawn_line_reader(target.stdout.take().expect("target stdout"));
    let ready = target_rx
        .recv_timeout(crate::support::DEADLINE)
        .expect("read READY");
    assert!(ready.contains("READY"), "{mode}: {ready}");

    let mut dbg_cmd = Command::new(ms_bin);
    dbg_cmd
        .args(["debug", "-p", &target.id().to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = python::debug_directory("3.14") {
        dbg_cmd.arg("--debug-dir").arg(dir);
    }
    let mut dbg = dbg_cmd.spawn().expect("spawn microscope debug");
    let mut dbg_stdin = dbg.stdin.take().expect("dbg stdin");
    let (rx, reader_thread) = spawn_line_reader(dbg.stdout.take().expect("dbg stdout"));

    let wait_for = |needle: &str| {
        let deadline = Instant::now() + crate::support::DEADLINE;
        let mut seen = String::new();
        while Instant::now() < deadline {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
                seen.push_str(&line);
                if seen.contains(needle) {
                    return seen;
                }
            }
        }
        panic!("{mode}: timed out waiting for `{needle}` in debugger output:\n{seen}");
    };

    let _ = wait_for("attached");
    if mode != "attached" {
        writeln!(dbg_stdin, "break {}:{tick_line}", fixture.display()).unwrap();
    }
    if mode == "attached" {
        writeln!(target_stdin, "go").unwrap();
    } else if mode == "stopped" {
        writeln!(dbg_stdin, "continue").unwrap();
        let _ = dbg_stdin.flush();
        writeln!(target_stdin, "go").unwrap();
        let _ = target_stdin.flush();
        let _ = wait_for("tick");
    } else {
        // Confirm the Python agent is fully loaded, monitoring is armed, and
        // `_dl_debug_state` is disarmed before sending SIGKILL while running.
        writeln!(dbg_stdin, "break nosuch_kill9.py:1").unwrap();
        writeln!(dbg_stdin, "continue").unwrap();
        let _ = dbg_stdin.flush();
        let _ = wait_for("tick");
        while target_rx.try_recv().is_ok() {}
        writeln!(dbg_stdin, "delete 1").unwrap();
        writeln!(dbg_stdin, "continue").unwrap();
        let _ = dbg_stdin.flush();
        let post_resume = target_rx
            .recv_timeout(crate::support::DEADLINE)
            .expect("wait for post-resume TICK before SIGKILL");
        assert!(
            post_resume.starts_with("TICK "),
            "{mode}: unexpected target output before SIGKILL: {post_resume}"
        );
    }

    dbg.kill().expect("SIGKILL debugger");
    let _ = dbg.wait();
    let _ = reader_thread.join();
    drop(target_stdin);

    let status = target.wait().expect("wait for target");
    let out = target_thread.join().expect("join target stdout reader");
    let mut err = String::new();
    let _ = target_stderr.read_to_string(&mut err);
    assert!(
        status.success(),
        "{mode}: target died after debugger SIGKILL! status={status}\nstdout: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("CLEAN_EXIT 100000"),
        "{mode}: target did not reach CLEAN_EXIT!\nstdout: {out}\nstderr: {err}"
    );
}

#[test]
fn killing_debugger_with_sigkill_leaves_attached_python_program_running_at_native_speed() {
    let ms_bin = crate::support::microscope_bin();
    let fixture = python::fixture("kill9_target.py");
    let tick_line = {
        let source = std::fs::read_to_string(&fixture).expect("read kill9_target.py");
        source
            .lines()
            .enumerate()
            .find_map(|(idx, line)| line.contains("# TICK_LINE").then_some(idx + 1))
            .expect("TICK_LINE marker")
    };

    for mode in ["attached", "stopped", "running"] {
        run_kill9_attached_python_case(&ms_bin, &fixture, tick_line, mode);
    }
}
