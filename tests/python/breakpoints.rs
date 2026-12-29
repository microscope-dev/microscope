use microscope::{
    BreakpointId, BreakpointOptions, BreakpointSpec, CodeRole, Condition, ConditionOwner,
    DebuggerEvent, ExitStatus, HitComparison, HitCondition, LineNumber, LogMessage, LogPart,
    StackFrame, StopReason, VariableState, VariableValue,
};
use tokio::sync::broadcast;

use crate::session::{PythonSession, as_integer};
use crate::support::python;

fn line_of(fixture: &str, marker: &str) -> LineNumber {
    let text = std::fs::read_to_string(python::fixture(fixture)).expect("read the fixture");
    let index = text
        .lines()
        .position(|line| line.contains(marker))
        .expect("a marked line");
    LineNumber::new(index as u64 + 1).expect("a one-based line")
}

fn pending() -> BreakpointOptions {
    BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    }
}

#[derive(Debug, Clone, Copy)]
enum Planted {
    Condition,
    Log,
    EverySecond,
    FailingCondition,
    Method,
    LastPart,
    PartOfName,
    LaterAbsolute,
    LaterName,
    LaterDirectory,
    LaterPartOfName,
    LaterOtherName,
    LaterElsewhere,
}

const PLANTED: [Planted; 13] = [
    Planted::Condition,
    Planted::Log,
    Planted::EverySecond,
    Planted::FailingCondition,
    Planted::Method,
    Planted::LastPart,
    Planted::PartOfName,
    Planted::LaterAbsolute,
    Planted::LaterName,
    Planted::LaterDirectory,
    Planted::LaterPartOfName,
    Planted::LaterOtherName,
    Planted::LaterElsewhere,
];

impl Planted {
    fn request(self) -> (BreakpointSpec, BreakpointOptions) {
        let main = |marker| BreakpointSpec::Source {
            path: python::fixture("breakpoints.py"),
            line: line_of("breakpoints.py", marker),
        };
        let later = |path: std::path::PathBuf| BreakpointSpec::Source {
            path,
            line: line_of("breakpoints_later.py", "LATER_LINE"),
        };
        let function = |name: &str| BreakpointSpec::Function(format!("py:{name}"));
        let condition = |text| BreakpointOptions {
            condition: Some(Condition::parse(text).expect("a condition")),
            ..pending()
        };
        match self {
            Self::Condition => (main("LOOP_LINE"), condition("index == 3")),
            Self::Log => (
                main("LOG_LINE"),
                BreakpointOptions {
                    log_message: Some(
                        LogMessage::parse("index={index} total={total} lost={missing}")
                            .expect("a message"),
                    ),
                    ..pending()
                },
            ),
            Self::EverySecond => (
                main("TICK_LINE"),
                BreakpointOptions {
                    hit_condition: Some(
                        HitCondition::new(HitComparison::Multiple, 2).expect("a count"),
                    ),
                    ..pending()
                },
            ),
            Self::FailingCondition => (main("AREA_LINE"), condition("missing > 1")),
            Self::Method => (function("Shape.area"), pending()),
            Self::LastPart => (function("area"), pending()),
            Self::PartOfName => (function("rea"), pending()),
            Self::LaterAbsolute => (later(python::fixture("breakpoints_later.py")), pending()),
            Self::LaterName => (later("breakpoints_later.py".into()), pending()),
            Self::LaterDirectory => (later("python/breakpoints_later.py".into()), pending()),
            Self::LaterPartOfName => (later("later.py".into()), pending()),
            Self::LaterOtherName => (later("s_later.py".into()), pending()),
            Self::LaterElsewhere => (later("/elsewhere/breakpoints_later.py".into()), pending()),
        }
    }
}

struct Run {
    session: PythonSession,
    ids: Vec<BreakpointId>,
    events: broadcast::Receiver<DebuggerEvent>,
    logged: Vec<std::sync::Arc<[LogPart]>>,
    failed: Vec<(ConditionOwner, String)>,
}

impl Run {
    async fn launch(build: &str) -> (Self, StopReason) {
        let requests = PLANTED.iter().map(|planted| planted.request()).collect();
        let (mut session, reason, events) =
            PythonSession::launch_to_stop(build, "breakpoints.py", &[], requests).await;

        let snapshot = session.scenario.snapshot().await;
        let mut ids: Vec<_> = snapshot
            .breakpoints
            .iter()
            .map(|breakpoint| breakpoint.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids.len(), PLANTED.len(), "{}", session.context());

        let mut run = Self {
            session,
            ids,
            events,
            logged: Vec::new(),
            failed: Vec::new(),
        };
        run.drain();
        (run, reason)
    }

    fn id(&self, planted: Planted) -> BreakpointId {
        self.ids[planted as usize]
    }

    fn drain(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                DebuggerEvent::LogMessage {
                    breakpoint, parts, ..
                } => {
                    assert_eq!(
                        breakpoint,
                        self.id(Planted::Log),
                        "{}",
                        self.session.context()
                    );
                    self.logged.push(parts);
                }
                DebuggerEvent::ConditionFailed { owner, error, .. } => {
                    self.failed.push((owner, error.to_string()));
                }
                _ => {}
            }
        }
    }

    fn assert_hits(&self, reason: &StopReason, expected: &[(Planted, u64)]) {
        let context = self.session.context();
        let StopReason::Breakpoint {
            address: None,
            hits,
        } = reason
        else {
            panic!(
                "{context}: not a Python breakpoint stop: {reason:?}: {}",
                self.session.output()
            );
        };

        let mut actual: Vec<_> = hits
            .iter()
            .map(|hit| (hit.breakpoint, hit.hit_count))
            .collect();
        let mut expected: Vec<_> = expected
            .iter()
            .map(|&(planted, count)| (self.id(planted), count))
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{context}: {reason:?}");
    }

    async fn resume(&mut self) -> StopReason {
        let reason = self.session.scenario.resume_to_stop().await;
        self.drain();
        reason
    }

    async fn selected(&mut self) -> (StackFrame, Vec<StackFrame>) {
        let scenario = &mut self.session.scenario;
        let snapshot = scenario.snapshot().await;
        let id = snapshot.selected_frame.expect("a selected frame");

        let trace = scenario
            .operation("backtrace", scenario.handle().backtrace())
            .await;

        let index = trace
            .frames
            .iter()
            .position(|frame| frame.id == id)
            .expect("the selected frame is in the backtrace");

        (trace.frames[index].clone(), trace.frames[..index].to_vec())
    }

    async fn assert_frame(&mut self, function: &str, line: Option<LineNumber>) {
        let context = self.session.context();
        let (frame, inner) = self.selected().await;
        let recorded = frame
            .recorded
            .as_ref()
            .unwrap_or_else(|| panic!("{context}: the selected frame is not Python's: {frame:?}"));
        assert_eq!(&*recorded.function, function, "{context}: {frame:?}");

        if let Some(line) = line {
            assert_eq!(
                recorded.place.as_ref().map(|place| u64::from(place.line)),
                Some(line.get()),
                "{context}: {frame:?}"
            );
        }

        assert_eq!(frame.role, CodeRole::Ordinary, "{context}");
        assert!(
            inner.iter().any(|hidden| hidden
                .recorded
                .as_ref()
                .and_then(|recorded| recorded.place.as_ref())
                .is_some_and(|place| microscope::python_agent::is_agent_filename(&place.path))),
            "{context}: the agent's frames that reported the hit are in the stack: {inner:?}"
        );

        for hidden in inner {
            assert_eq!(
                hidden.role,
                CodeRole::Interpreter,
                "{context}: machinery inner to the program's frame is hidden: {hidden:?}"
            );
        }
    }

    async fn integer(&self, text: &str) -> i128 {
        self.session.integer(text).await
    }

    async fn disable(&self, planted: Planted) {
        let scenario = &self.session.scenario;
        scenario
            .operation(
                "disable",
                scenario
                    .handle()
                    .set_breakpoint_enabled(self.id(planted), false),
            )
            .await;
    }
}

fn logged_integers(parts: &[LogPart]) -> Vec<i128> {
    parts
        .iter()
        .filter_map(|part| match part {
            LogPart::Value {
                state:
                    VariableState::Available {
                        value: VariableValue::Scalar(scalar),
                        ..
                    },
                ..
            } => as_integer(scalar),
            _ => None,
        })
        .collect()
}

async fn every_kind_of_breakpoint(build: &str) {
    let main = |marker| Some(line_of("breakpoints.py", marker));
    let (mut run, reason) = Run::launch(build).await;
    let context = run.session.context();

    run.assert_hits(&reason, &[(Planted::Condition, 1)]);
    run.assert_frame("accumulate", main("LOOP_LINE")).await;
    assert_eq!(run.integer("index").await, 3, "{context}");
    assert_eq!(run.integer("total").await, 3, "{context}");
    assert_eq!(run.integer("limit").await, 5, "{context}");

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::EverySecond, 2)]);
    run.assert_frame("count", main("TICK_LINE")).await;
    assert_eq!(run.integer("tick").await, 1, "{context}");

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::EverySecond, 4)]);
    assert_eq!(run.integer("tick").await, 3, "{context}");
    run.disable(Planted::EverySecond).await;

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::Method, 1), (Planted::LastPart, 1)]);
    run.assert_frame("Shape.area", None).await;
    assert_eq!(run.integer("scale").await, 3, "{context}");

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::FailingCondition, 1)]);
    run.assert_frame("Shape.area", main("AREA_LINE")).await;
    let failing = ConditionOwner::Breakpoint(run.id(Planted::FailingCondition));
    assert!(
        matches!(&run.failed[..], [(breakpoint, error)] if *breakpoint == failing && error.contains("missing")),
        "{context}: the failed condition is reported once: {:?}",
        run.failed
    );

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::LastPart, 2)]);
    run.assert_frame("outer.<locals>.area", None).await;
    assert_eq!(run.integer("side").await, 4, "{context}");

    let reason = run.resume().await;
    run.assert_hits(
        &reason,
        &[
            (Planted::LaterAbsolute, 1),
            (Planted::LaterName, 1),
            (Planted::LaterDirectory, 1),
        ],
    );
    run.assert_frame("later", Some(line_of("breakpoints_later.py", "LATER_LINE")))
        .await;
    assert_eq!(run.integer("value").await, 7, "{context}");

    let reason = run.resume().await;
    run.assert_hits(&reason, &[(Planted::LastPart, 3)]);
    run.assert_frame("outer.<locals>.area", None).await;
    let output = run.session.output();
    for line in ["CHILD TOOLS [] NESTED 16", "CHILD EXIT 0"] {
        assert!(output.contains(line), "{context}: no {line:?} in {output}");
    }

    let reason = run.resume().await;
    let output = run.session.output();
    assert_eq!(
        reason,
        StopReason::Exited(ExitStatus::Code(0)),
        "{context}: {output}"
    );
    for line in [
        "ACCUMULATED 10",
        "COUNTED 6",
        "AREA 6",
        "NESTED 16",
        "LATER 15",
        "PARENT NESTED 16",
        "BREAKPOINTS DONE",
    ] {
        assert!(output.contains(line), "{context}: no {line:?} in {output}");
    }

    assert_eq!(run.logged.len(), 5, "{context}: {:?}", run.logged);
    for (index, parts) in (0..).zip(&run.logged) {
        let total = (0..=index).sum::<i128>();
        assert_eq!(
            logged_integers(parts),
            [index, total],
            "{context}: {parts:?}"
        );
        assert!(
            parts
                .iter()
                .any(|part| matches!(part, LogPart::Error { .. })),
            "{context}: the unreadable value is reported: {parts:?}"
        );
    }

    assert_eq!(run.failed.len(), 1, "{context}: {:?}", run.failed);
    run.session.shutdown().await;
}

#[tokio::test]
async fn every_kind_of_breakpoint_on_3_12() {
    every_kind_of_breakpoint("3.12").await;
}

#[tokio::test]
async fn every_kind_of_breakpoint_on_3_14() {
    every_kind_of_breakpoint("3.14").await;
}

#[tokio::test]
async fn every_kind_of_breakpoint_on_3_14t() {
    every_kind_of_breakpoint("3.14t").await;
}

#[tokio::test]
async fn every_kind_of_breakpoint_on_standalone_3_14() {
    every_kind_of_breakpoint("standalone-3.14").await;
}

#[tokio::test]
async fn builtin_breakpoint_works_alongside_microscope_breakpoint() {
    for build in ["3.14", "3.14t", "3.15"] {
        let requests = vec![(
            BreakpointSpec::Source {
                path: "nosuch.py".into(),
                line: LineNumber::new(1).expect("line 1"),
            },
            pending(),
        )];
        let (session, reason, _) =
            PythonSession::launch_to_stop(build, "breakpoint_call.py", &[], requests).await;
        let output = session.output();
        assert_eq!(
            reason,
            StopReason::Exited(ExitStatus::Code(0)),
            "{}: {output}",
            session.context()
        );
        assert!(
            output.contains("RESULT 42"),
            "{}: missing RESULT 42 in {output}",
            session.context()
        );
        assert!(
            !output.contains("Another debugger is using the monitoring tool"),
            "{}: pdb crashed on monitoring tool id: {output}",
            session.context()
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn ignored_signals_do_not_stop_debugger() {
    let (session, reason, _) =
        PythonSession::launch_to_stop("3.14", "sigpipe.py", &[], Vec::new()).await;
    let output = session.output();
    assert_eq!(
        reason,
        StopReason::Exited(ExitStatus::Code(0)),
        "{}: expected clean exit without stopping on ignored SIGPIPE: {output}",
        session.context()
    );
    assert!(
        output.contains("HANDLED BrokenPipeError"),
        "{}: missing HANDLED BrokenPipeError in {output}",
        session.context()
    );
    session.shutdown().await;

    // An explicit user override (`handle SIGPIPE stop`) must still stop.
    let mut scenario = crate::support::Scenario::with_debug_files(
        "3.14 sigpipe.py override",
        python::interpreter("3.14"),
        &microscope::DebugFileOptions {
            directories: python::debug_directory("3.14").into_iter().collect(),
            ..microscope::DebugFileOptions::default()
        },
    );
    scenario
        .operation(
            "override SIGPIPE policy",
            scenario.handle().set_signal_policy(
                13,
                microscope::SignalPolicy {
                    stop: true,
                    print: true,
                    pass: true,
                },
            ),
        )
        .await;
    let reason = scenario
        .run_with_to_stop(microscope::LaunchOptions {
            arguments: vec![python::fixture("sigpipe.py").into_os_string()],
            environment: python::environment(),
            ..microscope::LaunchOptions::default()
        })
        .await;
    assert!(
        matches!(reason, StopReason::Exception(ref info) if info.code == 13),
        "explicit SIGPIPE stop override should stop: {reason:?}"
    );
    let exit = scenario.resume_to_stop().await;
    assert_eq!(exit, StopReason::Exited(ExitStatus::Code(0)));
    scenario.shutdown().await;
}

#[test]
fn break_bare_python_function_name_without_py_prefix() {
    let output = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-e",
            "break accumulate",
            "-e",
            "run",
            "-e",
            "where",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(python::fixture("breakpoints.py"))
        .output()
        .expect("run microscope debug with bare Python function breakpoint");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("accumulate") && combined.contains("stopped"),
        "expected bare `break accumulate` to stop in Python function accumulate:\n{combined}"
    );
}

#[test]
fn relative_breakpoint_prefers_file_in_cwd_over_library_with_same_name() {
    let scratch = crate::support::ScratchDir::new("python-samename");
    let lib_dir = scratch.path().join("fakepkg");
    std::fs::create_dir_all(&lib_dir).expect("create fakepkg dir");
    std::fs::write(lib_dir.join("__init__.py"), "").expect("write __init__.py");
    std::fs::write(
        lib_dir.join("app.py"),
        "def lib_fn():\n    x = 1\n    x += 2\n    x += 3\n    x += 4\n    x += 5\n    x += 6\n    return x\n",
    )
    .expect("write fakepkg/app.py");
    std::fs::write(
        scratch.path().join("app.py"),
        "from fakepkg.app import lib_fn\n\ndef user_main():\n    got = lib_fn()\n    marker = got + 100\n    return marker\n\nprint('DONE', user_main(), flush=True)\n",
    )
    .expect("write app.py");

    for spec in ["break ./app.py:5", "break app.py:5"] {
        let output = std::process::Command::new(crate::support::microscope_bin())
            .current_dir(scratch.path())
            .args([
                "debug", "--batch", "-e", spec, "-e", "run", "-e", "where", "-e", "continue",
            ])
            .arg(python::interpreter("3.14"))
            .arg("--")
            .arg("app.py")
            .output()
            .expect("run microscope debug for samename");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("in user_main at app.py:5")
                && !combined.contains("in lib_fn")
                && !combined.contains("fakepkg/app.py"),
            "{spec}: expected stop only in user_main (cwd app.py), not fakepkg/app.py:\n{combined}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[expect(clippy::too_many_lines)]
fn stripped_monitoring_symbols_still_select_user_python_frame_and_hide_unnamed_helpers() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = crate::support::ScratchDir::new("python-stripped-stop");
    let src = std::fs::canonicalize(python::interpreter("standalone-3.14"))
        .expect("canonicalize standalone-3.14");
    let src_root = src
        .parent()
        .and_then(std::path::Path::parent)
        .expect("python root");
    let dst_root = scratch.path().join("py");
    std::fs::create_dir_all(dst_root.join("bin")).expect("create bin");
    for entry in ["lib", "include"] {
        let from = src_root.join(entry);
        if from.exists() {
            std::os::unix::fs::symlink(&from, dst_root.join(entry)).expect("symlink support dir");
        }
    }
    let copied = dst_root.join("bin/python3.14");
    std::fs::copy(&src, &copied).expect("copy python binary");
    std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    // Blank the 4 internal monitoring helpers in `.symtab`, mirroring stripped Docker/Debian/Ubuntu builds.
    let mut elf = std::fs::read(&copied).expect("read copied python");
    let shoff = usize::try_from(u64::from_le_bytes(elf[40..48].try_into().unwrap())).unwrap();
    let shentsize = usize::from(u16::from_le_bytes(elf[58..60].try_into().unwrap()));
    let shnum = usize::from(u16::from_le_bytes(elf[60..62].try_into().unwrap()));
    let symtab = (0..shnum)
        .map(|i| shoff + i * shentsize)
        .find(|&h| u32::from_le_bytes(elf[h + 4..h + 8].try_into().unwrap()) == 2)
        .expect("standalone-3.14 has .symtab");
    let sym_off = usize::try_from(u64::from_le_bytes(
        elf[symtab + 24..symtab + 32].try_into().unwrap(),
    ))
    .unwrap();
    let sym_len = usize::try_from(u64::from_le_bytes(
        elf[symtab + 32..symtab + 40].try_into().unwrap(),
    ))
    .unwrap();
    let strtab_idx = usize::try_from(u32::from_le_bytes(
        elf[symtab + 40..symtab + 44].try_into().unwrap(),
    ))
    .unwrap();
    let strtab_hdr = shoff + strtab_idx * shentsize;
    let str_off = usize::try_from(u64::from_le_bytes(
        elf[strtab_hdr + 24..strtab_hdr + 32].try_into().unwrap(),
    ))
    .unwrap();

    let hide = [
        b"call_one_instrument".as_slice(),
        b"_Py_call_instrumentation_line",
        b"_PyFunction_Vectorcall",
        b"call_instrumentation_vector",
    ];
    let mut hidden = 0_usize;
    for entry in (sym_off..sym_off + sym_len).step_by(24) {
        let name_idx = usize::try_from(u32::from_le_bytes(
            elf[entry..entry + 4].try_into().unwrap(),
        ))
        .unwrap();
        let start = str_off + name_idx;
        let end = elf[start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(elf.len(), |n| start + n);
        let base = elf[start..end].split(|&b| b == b'.').next().unwrap_or(&[]);
        if hide.contains(&base) {
            elf[entry..entry + 5].fill(0);
            hidden += 1;
        }
    }
    assert!(
        hidden > 0,
        "expected to blank monitoring helpers in .symtab"
    );
    std::fs::write(&copied, &elf).expect("write stripped python");

    let script = scratch.path().join("target.py");
    std::fs::write(
        &script,
        "\
def compute(n):
    answer = n * 2
    return answer

print(compute(21))
",
    )
    .expect("write script");

    let cache = scratch.path().join("cache");
    let output = std::process::Command::new(crate::support::microscope_bin())
        .env_remove(python::SYSCONFIGDATA_NAME)
        .env("MICROSCOPE_CACHE_DIR", &cache)
        .args([
            "debug",
            "--batch",
            "-e",
            "break target.py:3",
            "-e",
            "run",
            "-e",
            "print answer",
            "-e",
            "bt",
        ])
        .arg(&copied)
        .arg("--")
        .arg(&script)
        .output()
        .expect("run microscope debug");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("stopped at breakpoint 1") && text.contains("in compute at"),
        "expected stop in user Python frame compute, got:\n{text}"
    );
    assert!(
        text.contains("answer = 42"),
        "expected locals readable at stopped user frame, got:\n{text}"
    );
    assert!(
        !text.contains("in <unknown>"),
        "stripped monitoring frames must not become the selected frame:\n{text}"
    );
}

const VALID_COND_CASES: &[(&str, &[i128])] = &[
    ("i == 3", &[3]),
    ("i == 3 and name == \"ann\"", &[3]),
    ("name == 'ann'", &[3]),
    ("name == \"ann\"", &[3]),
    ("name != \"bob\"", &[3]),
    ("not maybe", &[0, 1, 2, 4, 5]),
    ("maybe is None", &[0, 1, 2, 4, 5]),
    ("maybe is not None", &[3]),
    ("maybe == None", &[0, 1, 2, 4, 5]),
    ("i in (1, 3)", &[1, 3]),
    ("i in [1, 3]", &[1, 3]),
    ("3 in items", &[4, 5]),
    ("\"admin\" in user.tags", &[3]),
    ("len(items) > 3", &[4, 5]),
    ("len(items) == i", &[0, 1, 2, 3, 4, 5]),
    ("user.name == \"u3\"", &[3]),
    ("user.is_admin()", &[3]),
    ("user.name.startswith(\"u3\")", &[3]),
    ("user.upper == \"U3\"", &[3]),
    ("user.manager is None", &[0, 1, 2, 3, 4, 5]),
    ("items[0] == 0", &[1, 2, 3, 4, 5]),
    ("items[-1] == 2", &[3]),
    ("i % 2 == 0", &[0, 2, 4]),
    ("i % 2", &[1, 3, 5]),
    ("i // 2 == 1", &[2, 3]),
    ("i ** 2 == 9", &[3]),
    ("1 < i < 4", &[2, 3]),
    ("i > 2 or i < 1", &[0, 3, 4, 5]),
    ("price > 3.0", &[3, 4, 5]),
    ("price == 4.5", &[3]),
    ("isinstance(maybe, str)", &[3]),
    ("type(maybe) == str", &[3]),
    ("any(x > 3 for x in items)", &[5]),
    ("f\"{name}\" == \"ann\"", &[3]),
    ("color == Color.RED", &[0, 1, 2, 3, 4, 5]),
    ("color is Color.RED", &[0, 1, 2, 3, 4, 5]),
    ("color.name == \"RED\"", &[0, 1, 2, 3, 4, 5]),
    ("abs(i) == 3", &[3]),
    ("str(i) == \"3\"", &[3]),
    ("sum(items) == 3", &[3]),
    ("name[0] == \"a\"", &[3]),
    ("name in (\"ann\", \"x\")", &[3]),
    ("items == [0, 1, 2]", &[3]),
];

#[tokio::test]
async fn python_conditions_match_cpython_across_all_48_expressions() {
    use std::collections::BTreeMap;

    let valid_cases = VALID_COND_CASES;

    let spec = BreakpointSpec::Source {
        path: python::fixture("cond_matrix.py"),
        line: line_of("cond_matrix.py", "HERE"),
    };
    let requests: Vec<_> = valid_cases
        .iter()
        .map(|(expr, _)| {
            (
                spec.clone(),
                BreakpointOptions {
                    condition: Some(Condition::parse_runtime(expr).expect(expr)),
                    ..pending()
                },
            )
        })
        .collect();

    let (mut session, mut reason, mut events) =
        PythonSession::launch_to_stop("3.14", "cond_matrix.py", &[], requests).await;
    let snapshot = session.scenario.snapshot().await;
    let mut bp_to_expr: BTreeMap<BreakpointId, &str> = BTreeMap::new();
    for (bp, (expr, _)) in snapshot.breakpoints.iter().zip(valid_cases.iter()) {
        bp_to_expr.insert(bp.id, *expr);
    }

    let mut observed: BTreeMap<&str, Vec<i128>> = BTreeMap::new();
    let mut failed_bps: Vec<(BreakpointId, String)> = Vec::new();
    while let StopReason::Breakpoint { ref hits, .. } = reason {
        while let Ok(event) = events.try_recv() {
            if let DebuggerEvent::ConditionFailed {
                owner: ConditionOwner::Breakpoint(bp_id),
                error,
                ..
            } = event
            {
                failed_bps.push((bp_id, error.to_string()));
            }
        }
        let current_i = session.integer("i").await;
        for hit in hits.iter() {
            let expr = bp_to_expr[&hit.breakpoint];
            observed.entry(expr).or_default().push(current_i);
        }
        reason = session.scenario.resume_to_stop().await;
    }
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
    session.shutdown().await;

    for &(expr, expected) in valid_cases {
        let got = observed.get(expr).map_or(&[][..], Vec::as_slice);
        if expr == "items[0] == 0" || expr == "items[-1] == 2" {
            let mut with_err = vec![0];
            with_err.extend_from_slice(expected);
            assert_eq!(got, with_err.as_slice(), "condition `{expr}`");
            assert!(
                failed_bps
                    .iter()
                    .any(|(id, err)| bp_to_expr[id] == expr && err.contains("IndexError")),
                "expected IndexError for `{expr}` at i=0, got {failed_bps:?}"
            );
        } else {
            assert_eq!(got, expected, "condition `{expr}`");
        }
    }

    let ms_bin = crate::support::microscope_bin();
    let fixture = python::fixture("cond_matrix.py");
    let here_line = line_of("cond_matrix.py", "HERE").get();
    for (expr, expected_err) in [
        ("undefined_name == 1", "NameError"),
        ("i == 3 && name == \"ann\"", "SyntaxError"),
        ("!maybe", "SyntaxError"),
        ("i > 2 || i < 1", "SyntaxError"),
        ("i = 3", "SyntaxError"),
    ] {
        let mut cmd = std::process::Command::new(&ms_bin);
        cmd.args([
            "debug",
            "--batch",
            "-e",
            &format!("break {}:{here_line} if {expr}", fixture.display()),
            "-e",
            "run",
        ]);
        if let Some(dir) = python::debug_directory("3.14") {
            cmd.arg("--debug-dir").arg(dir);
        }
        cmd.arg(python::interpreter("3.14")).arg("--").arg(&fixture);
        let out = cmd
            .output()
            .expect("run microscope CLI for error condition");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains(expected_err),
            "condition `{expr}` should report {expected_err}, got:\n{combined}"
        );
    }
}

#[tokio::test]
async fn condition_on_oneline_loop_and_comprehension_stops_at_matching_iteration() {
    let requests = ["FOR_LINE", "COMP_LINE", "TWO_LINE"]
        .into_iter()
        .map(|marker| {
            (
                BreakpointSpec::Source {
                    path: python::fixture("oneline_loop.py"),
                    line: line_of("oneline_loop.py", marker),
                },
                BreakpointOptions {
                    condition: Some(Condition::parse_runtime("i == 50").expect("condition")),
                    ..pending()
                },
            )
        })
        .collect();

    let (mut session, mut reason, mut events) =
        PythonSession::launch_to_stop("3.14", "oneline_loop.py", &[], requests).await;

    let mut stopped_at = Vec::new();
    while let StopReason::Breakpoint { ref hits, .. } = reason {
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, DebuggerEvent::ConditionFailed { .. }),
                "unbound loop variable must not emit ConditionFailed: {event:?}"
            );
        }
        let val = session.integer("i").await;
        stopped_at.push((val, hits[0].hit_count));
        reason = session.scenario.resume_to_stop().await;
    }
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
    assert!(session.output().contains("ONELINE_DONE"));
    session.shutdown().await;

    assert_eq!(
        stopped_at,
        vec![(50, 1), (50, 1), (50, 1)],
        "for_loop, comprehension, and two_lines must each stop once at i == 50 with hit_count 1"
    );
}

#[tokio::test]
async fn false_condition_in_tight_loop_evaluates_in_process_without_trapping() {
    let requests = vec![
        (
            BreakpointSpec::Source {
                path: python::fixture("false_cond_cost.py"),
                line: line_of("false_cond_cost.py", "FALSE_COND_LINE"),
            },
            BreakpointOptions {
                condition: Some(Condition::parse_runtime("i == -1").expect("condition")),
                ..pending()
            },
        ),
        (
            BreakpointSpec::Source {
                path: python::fixture("false_cond_cost.py"),
                line: line_of("false_cond_cost.py", "DONE_LINE"),
            },
            pending(),
        ),
    ];

    let (mut session, reason, _) =
        PythonSession::launch_to_stop("3.14", "false_cond_cost.py", &[], requests).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected DONE_LINE breakpoint, got {reason:?}"
    );
    let snapshot = session.scenario.snapshot().await;
    let false_bp = snapshot
        .breakpoints
        .iter()
        .find(|bp| bp.condition.is_some())
        .expect("false-condition breakpoint");
    assert_eq!(
        false_bp.hit_count, 0,
        "false conditions must not increment hit_count"
    );
    assert_eq!(
        session.scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    let output = session.output();
    session.shutdown().await;

    let elapsed_ms: f64 = output
        .lines()
        .find_map(|line| line.strip_prefix("FALSE_COND_MS "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("missing FALSE_COND_MS in output:\n{output}"));
    assert!(
        elapsed_ms < 1500.0,
        "100k false condition hits took {elapsed_ms:.2} ms CPU time (expected in-process eval << 1500 ms)"
    );
}

#[test]
fn python_logpoint_formats_integers_and_expressions_in_cli() {
    let scratch = crate::support::ScratchDir::new("python-logpoint-cli");
    let script = scratch.path().join("log_ints.py");
    std::fs::write(
        &script,
        "def run():\n    total = 0\n    for i in range(100):\n        total += i\n    return total\n\nprint('DONE', run(), flush=True)\n",
    )
    .expect("write log_ints.py");

    let output = std::process::Command::new(crate::support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "-e",
            "break log_ints.py:4 if i >= 98 log 'i={i}, sq={i*i}'",
            "-e",
            "run",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .output()
        .expect("run microscope debug with Python logpoint");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("i=98, sq=9604")
            && combined.contains("i=99, sq=9801")
            && !combined.contains("<unknown value>"),
        "expected formatted integer logpoint output without <unknown value>:\n{combined}"
    );
}

#[tokio::test]
async fn blank_and_comment_lines_slide_and_past_eof_reports_unbound() {
    let scratch = crate::support::ScratchDir::new("python-unbound-lines");
    let script = scratch.path().join("blank_and_eof.py");
    std::fs::write(
        &script,
        "def work():\n    # comment line 2\n\n    val = 42\n    return val\n\nprint('RESULT', work(), flush=True)\n",
    )
    .expect("write blank_and_eof.py");

    let script_str = script.to_str().expect("script utf-8");
    let requests = vec![
        (
            BreakpointSpec::Source {
                path: script.clone(),
                line: LineNumber::new(2).expect("line 2"),
            },
            pending(),
        ),
        (
            BreakpointSpec::Source {
                path: script.clone(),
                line: LineNumber::new(999).expect("line 999"),
            },
            pending(),
        ),
        (
            BreakpointSpec::Source {
                path: scratch.path().join("nosuch_module_xyz.py"),
                line: LineNumber::new(1).expect("line 1"),
            },
            pending(),
        ),
    ];

    let (mut session, reason, _) =
        PythonSession::launch_to_stop("3.14", script_str, &[], requests).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected slid breakpoint at line 4, got {reason:?}"
    );
    let snapshot = session.scenario.snapshot().await;
    let slid_bp = snapshot
        .breakpoints
        .iter()
        .find(|bp| matches!(&bp.spec, BreakpointSpec::Source { line, .. } if line.get() == 2))
        .expect("line 2 breakpoint");
    assert!(
        slid_bp.pending_locations.is_empty(),
        "slid breakpoint should be bound: {slid_bp:?}"
    );
    let slid_line = slid_bp
        .locations
        .iter()
        .find_map(|loc| match &loc.location {
            microscope::BreakpointLocation::Managed(managed) => match &managed.place {
                microscope::ManagedPlace::Line { line, .. } => Some(*line),
                microscope::ManagedPlace::Function { .. } => None,
            },
            _ => None,
        });
    assert_eq!(
        slid_line,
        Some(4),
        "comment line 2 must slide to executable line 4: {slid_bp:?}"
    );

    let eof_bp = snapshot
        .breakpoints
        .iter()
        .find(|bp| matches!(&bp.spec, BreakpointSpec::Source { line, .. } if line.get() == 999))
        .expect("line 999 breakpoint");
    assert!(
        eof_bp
            .pending_locations
            .iter()
            .any(|p| p.reason.contains("line 999 has no executable code")),
        "past-EOF breakpoint must report unbound reason: {eof_bp:?}"
    );

    let missing_bp = snapshot
        .breakpoints
        .iter()
        .find(|bp| {
            matches!(&bp.spec, BreakpointSpec::Source { path, .. }
                if path.ends_with("nosuch_module_xyz.py"))
        })
        .expect("missing file breakpoint");
    assert!(
        missing_bp
            .pending_locations
            .iter()
            .any(|p| p.reason.contains("no matching Python code has loaded yet")),
        "unloaded file breakpoint must stay pending: {missing_bp:?}"
    );

    assert_eq!(
        session.scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    assert!(session.output().contains("RESULT 42"));
    session.shutdown().await;
}

#[test]
fn cli_exit_report_names_only_unbound_python_breakpoints() {
    let scratch = crate::support::ScratchDir::new("python-unbound-cli");
    let script = scratch.path().join("blank_and_eof.py");
    std::fs::write(
        &script,
        "def work():\n    # comment line 2\n\n    val = 42\n    return val\n\nprint('RESULT', work(), flush=True)\n",
    )
    .expect("write blank_and_eof.py");

    let cli_out = std::process::Command::new(crate::support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "-e",
            "break blank_and_eof.py:2",
            "-e",
            "break blank_and_eof.py:999",
            "-e",
            "break nosuch_module_xyz.py:1",
            "-e",
            "run",
            "-e",
            "where",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .output()
        .expect("run microscope debug for unbound breakpoint exit report");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(
        combined.contains("blank_and_eof.py:4")
            && combined.contains("breakpoints never bound")
            && combined.contains("line 999 has no executable code")
            && combined.contains("nosuch_module_xyz.py")
            && !combined.contains("breakpoint 1 (blank_and_eof.py:2)"),
        "expected slid stop at line 4 and accurate unbound exit report (bound bp 1 must not warn):\n{combined}"
    );
}

#[test]
fn module_qualified_python_function_breakpoint_matches_only_named_module() {
    let scratch = crate::support::ScratchDir::new("python-twopkg");
    for (pkg, delta, cls_val) in [("alpha", 1, 10), ("beta", 2, 20)] {
        let dir = scratch.path().join(pkg);
        std::fs::create_dir_all(&dir).expect("create package dir");
        std::fs::write(dir.join("__init__.py"), "").expect("write __init__.py");
        std::fs::write(
            dir.join("util.py"),
            format!(
                "def helper(x):\n    return x + {delta}\n\nclass Klass:\n    def run(self):\n        return {cls_val}\n"
            ),
        )
        .expect("write util.py");
    }
    let script = scratch.path().join("twopkg.py");
    std::fs::write(
        &script,
        "import alpha.util\nimport beta.util\nprint(beta.util.helper(1), alpha.util.helper(1), beta.util.Klass().run(), alpha.util.Klass().run(), flush=True)\n",
    )
    .expect("write twopkg.py");

    let output = std::process::Command::new(crate::support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "-e",
            "break py:alpha.util.helper",
            "-e",
            "break py:alpha.util.Klass.run",
            "-e",
            "run",
            "-e",
            "where",
            "-e",
            "continue",
            "-e",
            "where",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .output()
        .expect("run microscope debug for twopkg");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("alpha/util.py")
            && combined.contains("in helper")
            && combined.contains("in Klass.run")
            && !combined.contains("beta/util.py")
            && !combined.contains("never bound"),
        "expected stops only in alpha.util.helper and alpha.util.Klass.run, never beta/util.py:\n{combined}"
    );
}

#[test]
fn bare_stdlib_filename_breakpoint_before_run_does_not_disarm_agent() {
    let interp = python::interpreter("3.14");
    let probe_line = std::process::Command::new(&interp)
        .args([
            "-I",
            "-B",
            "-c",
            "import inspect, json.encoder; src, start = inspect.getsourcelines(json.encoder.JSONEncoder.encode); print(next(start + i for i, l in enumerate(src) if 'self.iterencode' in l))",
        ])
        .output()
        .expect("find line in json.encoder");
    assert!(probe_line.status.success(), "{probe_line:?}");
    let line: u64 = String::from_utf8_lossy(&probe_line.stdout)
        .trim()
        .parse()
        .expect("parse json.encoder line number");

    let scratch = crate::support::ScratchDir::new("python-stdlib-bp");
    let script = scratch.path().join("use_json.py");
    std::fs::write(
        &script,
        "import json\ndef main():\n    return json.dumps({'a': 1})\nprint(main(), flush=True)\n",
    )
    .expect("write use_json.py");

    let output = std::process::Command::new(crate::support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "-e",
            &format!("break encoder.py:{line}"),
            "-e",
            "run",
            "-e",
            "bt",
            "-e",
            "continue",
        ])
        .arg(&interp)
        .arg("--")
        .arg(&script)
        .output()
        .expect("run microscope debug for bare stdlib breakpoint");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains(&format!("encoder.py:{line}"))
            && combined.contains("in JSONEncoder.encode")
            && combined.contains("in main")
            && combined.contains("{\"a\": 1}")
            && !combined.contains("reentered")
            && !combined.contains("disarmed")
            && !combined.contains("never bound"),
        "expected bare encoder.py:{line} breakpoint to hit in user json.dumps without disarming the agent:\n{combined}"
    );
}
