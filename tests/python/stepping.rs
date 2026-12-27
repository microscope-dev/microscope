use microscope::{
    BreakpointOptions, BreakpointSpec, CodeRole, ExceptionStops, ExitStatus, LanguageException,
    LanguageExceptionKind, LineNumber, StackFrame, StepKind, StopReason,
};

use crate::extension::extension_directory;
use crate::session::PythonSession;
use crate::support::python;

const FIXTURE: &str = "stepping.py";
const NATIVE: &str = "stepping_native.py";

fn line(fixture: &str, marker: &str) -> LineNumber {
    let text = std::fs::read_to_string(python::fixture(fixture)).expect("read the fixture");
    let index = text
        .lines()
        .position(|line| line.ends_with(&format!("# {marker}")))
        .unwrap_or_else(|| panic!("no line is marked {marker}"));
    LineNumber::new(index as u64 + 1).expect("a one-based line")
}

fn at(fixture: &str, marker: &str) -> (BreakpointSpec, BreakpointOptions) {
    (
        BreakpointSpec::Source {
            path: python::fixture(fixture),
            line: line(fixture, marker),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )
}

async fn selected(session: &mut PythonSession) -> (StackFrame, Vec<StackFrame>) {
    let snapshot = session.scenario.snapshot().await;
    let id = snapshot.selected_frame.expect("a selected frame");

    let trace = session
        .scenario
        .operation("backtrace", session.scenario.handle().backtrace())
        .await;

    let index = trace
        .frames
        .iter()
        .position(|frame| frame.id == id)
        .expect("the selected frame is in the backtrace");

    (trace.frames[index].clone(), trace.frames[..index].to_vec())
}

async fn assert_at(
    session: &mut PythonSession,
    reason: &StopReason,
    expected: &StopReason,
    function: &str,
    marker: &str,
) {
    let context = session.context();
    assert_eq!(
        reason,
        expected,
        "{context}: at {function} {marker}: {}",
        session.output()
    );

    let (frame, inner) = selected(session).await;
    let recorded = frame
        .recorded
        .as_ref()
        .unwrap_or_else(|| panic!("{context}: the selected frame is not Python's: {frame:?}"));

    assert_eq!(
        (
            &*recorded.function,
            recorded.place.as_ref().map(|place| place.line)
        ),
        (
            function,
            Some(u32::try_from(line(&session.fixture, marker).get()).expect("a small line"))
        ),
        "{context}: stopped at {reason:?}"
    );

    assert_eq!(frame.role, CodeRole::Ordinary, "{context}");
    assert!(
        inner
            .iter()
            .all(|hidden| hidden.role == CodeRole::Interpreter),
        "{context}: machinery inner to the program's frame is hidden: {inner:?}"
    );
}

async fn step(session: &mut PythonSession, kind: StepKind) -> StopReason {
    session.scenario.step_to_stop(kind).await
}

const fn stepped(kind: StepKind) -> StopReason {
    StopReason::Step { kind }
}

async fn over_in_the_selected_caller(session: &mut PythonSession) {
    let reason = session.scenario.resume_to_stop().await;
    assert!(
        matches!(reason, StopReason::Breakpoint { address: None, .. }),
        "{}: {reason:?}",
        session.context()
    );

    assert_at(session, &reason, &reason.clone(), "deep", "DEEP").await;

    session.select_python_frame("shallow").await;

    let reason = step(session, StepKind::OverSource).await;
    let over = stepped(StepKind::OverSource);
    assert_at(session, &reason, &over, "shallow", "SHALLOW_AFTER").await;
}

async fn step_from_native_pause(session: &mut PythonSession) {
    let trace = session
        .scenario
        .operation("backtrace", session.scenario.handle().backtrace())
        .await;

    let module = trace
        .frames
        .iter()
        .find(|frame| {
            frame
                .recorded
                .as_ref()
                .is_some_and(|recorded| &*recorded.function == "<module>")
        })
        .unwrap_or_else(|| panic!("{}: no module frame: {trace:?}", session.context()))
        .id;

    session
        .scenario
        .operation("select", session.scenario.handle().select_frame(module))
        .await;

    session.release();
    let reason = step(session, StepKind::OverSource).await;
    assert_eq!(
        reason,
        stepped(StepKind::OverSource),
        "{}: step over from native checkpoint must succeed: {}",
        session.context(),
        session.output()
    );
    let (frame, _) = selected(session).await;
    let recorded = frame.recorded.as_ref().unwrap_or_else(|| {
        panic!(
            "{}: expected Python frame after stepping from native stop: {frame:?}",
            session.context()
        )
    });
    assert_eq!(
        &*recorded.function,
        "<module>",
        "{}: {frame:?}",
        session.context()
    );
}

async fn exceptions(session: &mut PythonSession) {
    let choose = |names: &[&str]| {
        names
            .iter()
            .try_fold(ExceptionStops::NONE, |stops, name| stops.with(name, true))
            .expect("known filters")
    };

    let context = session.context();
    session
        .scenario
        .operation(
            "choose exceptions",
            session
                .scenario
                .handle()
                .set_exception_stops(choose(&["python-raised"])),
        )
        .await;

    let reason = session.scenario.resume_to_stop().await;

    let StopReason::LanguageException(LanguageException {
        kind: LanguageExceptionKind::Raised,
        message,
        value: Some(value),
    }) = &reason
    else {
        panic!("{context}: {reason:?}: {}", session.output());
    };

    assert_eq!(&**message, "KeyError: 'missing'", "{context}");
    assert_at(session, &reason, &reason.clone(), "lookup", "LOOKUP").await;

    let summary = session.summary(value).await;
    assert!(
        summary.contains("KeyError"),
        "{context}: {value} is {summary}"
    );

    session
        .scenario
        .operation(
            "choose exceptions",
            session
                .scenario
                .handle()
                .set_exception_stops(choose(&["python-uncaught"])),
        )
        .await;

    let reason = session.scenario.resume_to_stop().await;
    let StopReason::LanguageException(LanguageException {
        kind: LanguageExceptionKind::Unhandled,
        message,
        value: Some(_),
    }) = &reason
    else {
        panic!("{context}: {reason:?}: {}", session.output());
    };

    assert_eq!(&**message, "RuntimeError: worker failed", "{context}");

    let (frame, _) = selected(session).await;
    let function = frame.recorded.as_ref().map(|recorded| &*recorded.function);
    assert_eq!(function, Some("worker"), "{context}: {frame:?}");
    let stopped_line = frame
        .recorded
        .as_ref()
        .and_then(|recorded| recorded.place.as_ref().map(|place| u64::from(place.line)));
    assert_eq!(
        stopped_line,
        Some(line(FIXTURE, "WORKER_RAISE").get()),
        "{context}: {frame:?}"
    );
}

async fn every_kind_of_step(build: &str) {
    let (mut session, reason, _) = PythonSession::launch_to_stop(
        build,
        FIXTURE,
        &[],
        vec![
            at(FIXTURE, "CALLER_START"),
            at(FIXTURE, "TASK_AWAIT"),
            at(FIXTURE, "HANDLES_CALL"),
            at(FIXTURE, "DEEP"),
        ],
    )
    .await;

    let hit = |reason: &StopReason| matches!(reason, StopReason::Breakpoint { address: None, .. });
    assert!(
        hit(&reason),
        "{}: {reason:?}: {}",
        session.context(),
        session.output()
    );

    let breakpoint = reason.clone();
    assert_at(&mut session, &reason, &breakpoint, "caller", "CALLER_START").await;

    let over = stepped(StepKind::OverSource);
    let into = stepped(StepKind::IntoSource);

    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "caller", "CALLER_CALL").await;
    let reason = step(&mut session, StepKind::IntoSource).await;
    assert_at(&mut session, &reason, &into, "callee", "CALLEE_FIRST").await;

    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "callee", "CALLEE_LAST").await;

    assert_eq!(
        (
            session.integer("value").await,
            session.integer("doubled").await
        ),
        (1, 2),
        "{}: the callee's locals",
        session.context()
    );

    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "caller", "CALLER_CALL").await;
    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "caller", "CALLER_AFTER").await;

    assert_eq!(session.integer("result").await, 3, "{}", session.context());

    let reason = step(&mut session, StepKind::Out).await;
    assert_at(
        &mut session,
        &reason,
        &stepped(StepKind::Out),
        "outer",
        "OUTER_CALL",
    )
    .await;

    let reason = session.scenario.resume_to_stop().await;
    assert!(hit(&reason), "{}: {reason:?}", session.context());
    assert_at(&mut session, &reason, &reason.clone(), "task", "TASK_AWAIT").await;
    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "task", "TASK_END").await;

    let reason = session.scenario.resume_to_stop().await;
    assert!(hit(&reason), "{}: {reason:?}", session.context());
    assert_at(
        &mut session,
        &reason,
        &reason.clone(),
        "handles",
        "HANDLES_CALL",
    )
    .await;

    let reason = step(&mut session, StepKind::OverSource).await;
    assert_at(&mut session, &reason, &over, "handles", "HANDLES_EXCEPT").await;
    over_in_the_selected_caller(&mut session).await;

    session.resume().await;
    session.stop_at("parked").await;
    step_from_native_pause(&mut session).await;

    exceptions(&mut session).await;

    let reason = session.scenario.resume_to_stop().await;
    let output = session.output();
    assert_eq!(
        reason,
        StopReason::Exited(ExitStatus::Code(0)),
        "{}: {output}",
        session.context()
    );

    for printed in [
        "OUTER 5",
        "TASK 2",
        "HANDLED True",
        "SHALLOW 2",
        "CAUGHT caught",
        "STEPPING DONE",
    ] {
        assert!(
            output.contains(printed),
            "{}: no {printed:?} in {output}",
            session.context()
        );
    }
    session.shutdown().await;
}

async fn assert_in_reached(
    session: &mut PythonSession,
    reason: &StopReason,
    expected: &StopReason,
) {
    let context = session.context();
    assert_eq!(reason, expected, "{context}: {}", session.output());

    let (frame, _) = selected(session).await;
    let function = frame.function.as_ref().map(|function| &*function.name);
    assert!(
        frame.recorded.is_none() && function == Some("reached") && frame.source.is_some(),
        "{context}: {frame:?}"
    );
}

async fn steps_between_python_and_c(build: &str) {
    let directory = extension_directory(build);
    let (mut session, reason, _) = PythonSession::launch_to_stop(
        build,
        NATIVE,
        &[&directory],
        vec![at(NATIVE, "FIRST_CALL"), at(NATIVE, "UNUSED")],
    )
    .await;

    let StopReason::Breakpoint {
        address: None,
        hits,
    } = &reason
    else {
        panic!("{}: {reason:?}: {}", session.context(), session.output());
    };

    let first = hits[0].breakpoint;
    assert_at(&mut session, &reason, &reason.clone(), "main", "FIRST_CALL").await;

    session
        .scenario
        .operation(
            "remove breakpoint",
            session.scenario.handle().remove_breakpoint(first),
        )
        .await;

    let into = stepped(StepKind::IntoSource);
    let over = stepped(StepKind::OverSource);
    let out = stepped(StepKind::Out);

    let reason = step(&mut session, StepKind::IntoSource).await;
    assert_in_reached(&mut session, &reason, &into).await;

    let reason = step(&mut session, StepKind::Out).await;
    assert_at(&mut session, &reason, &out, "main", "SECOND_CALL").await;

    let reason = step(&mut session, StepKind::IntoSource).await;
    assert_in_reached(&mut session, &reason, &into).await;

    let mut reason = step(&mut session, StepKind::OverSource).await;
    for _ in 0..8 {
        if selected(&mut session).await.0.recorded.is_some() {
            break;
        }
        reason = step(&mut session, StepKind::OverSource).await;
    }

    assert_at(&mut session, &reason, &over, "main", "COUNTED").await;

    let reason = step(&mut session, StepKind::IntoSource).await;
    assert_at(&mut session, &reason, &into, "main", "BARE_CALL").await;
    let reason = step(&mut session, StepKind::IntoSource).await;
    assert_at(&mut session, &reason, &into, "main", "THIRD_CALL").await;

    let reached_bp = session
        .scenario
        .operation(
            "add breakpoint",
            session
                .scenario
                .handle()
                .add_breakpoint(BreakpointSpec::Function("reached".to_owned())),
        )
        .await
        .id;

    let reason = session.scenario.resume_to_stop().await;
    assert!(
        matches!(
            reason,
            StopReason::Breakpoint {
                address: Some(_),
                ..
            }
        ),
        "{}: {reason:?}",
        session.context()
    );

    assert_in_reached(&mut session, &reason, &reason.clone()).await;

    session
        .scenario
        .operation(
            "remove reached breakpoint",
            session.scenario.handle().remove_breakpoint(reached_bp),
        )
        .await;

    let reason = step(&mut session, StepKind::Out).await;
    assert_at(&mut session, &reason, &out, "main", "NATIVE_END").await;

    check_extension_steps(&mut session).await;

    let reason = session.scenario.resume_to_stop().await;
    let output = session.output();
    assert_eq!(
        reason,
        StopReason::Exited(ExitStatus::Code(0)),
        "{}: {output}",
        session.context()
    );

    assert!(
        output.contains("NATIVE 2"),
        "{}: {output}",
        session.context()
    );

    session.shutdown().await;
}

async fn check_extension_steps(session: &mut PythonSession) {
    let into = stepped(StepKind::IntoSource);
    let over = stepped(StepKind::OverSource);

    let reason = step(session, StepKind::OverSource).await;
    assert_at(session, &reason, &over, "main", "INSPECT").await;

    let reason = step(session, StepKind::IntoSource).await;
    assert_eq!(reason, into, "{}", session.context());

    let call = extension_line("PyObject_CallNoArgs(args[4])");
    let mut at = native_line(session).await;
    for _ in 0..8 {
        if at.1 == Some(call) {
            break;
        }

        let reason = step(session, StepKind::OverSource).await;
        assert_eq!(reason, over, "{}: {at:?}", session.context());
        at = native_line(session).await;
        assert_eq!(at.0.as_deref(), Some("inspect"), "{}", session.context());
    }

    assert_eq!(at.1, Some(call), "{}", session.context());

    let reason = step(session, StepKind::OverSource).await;
    assert_eq!(reason, over, "{}", session.context());

    let (function, line) = native_line(session).await;
    assert_eq!(
        function.as_deref(),
        Some("inspect"),
        "{}",
        session.context()
    );

    assert!(
        line.is_some_and(|line| line > call),
        "{}: {line:?}",
        session.context()
    );
}

fn extension_line(text: &str) -> u64 {
    let source = std::fs::read_to_string(python::fixture("extension.c")).expect("read the source");
    let index = source
        .lines()
        .position(|line| line.contains(text))
        .unwrap_or_else(|| panic!("no line of extension.c holds {text}"));
    index as u64 + 1
}

async fn native_line(session: &mut PythonSession) -> (Option<String>, Option<u64>) {
    let (frame, _) = selected(session).await;

    (
        frame.function.map(|function| function.name.to_string()),
        frame.source.map(|source| source.line.get()),
    )
}

#[tokio::test]
async fn steps_between_python_and_c_on_each_build() {
    for build in ["3.14", "3.14t", "3.15"] {
        steps_between_python_and_c(build).await;
    }
}

#[tokio::test]
async fn every_kind_of_step_on_3_12() {
    every_kind_of_step("3.12").await;
}

#[tokio::test]
async fn every_kind_of_step_on_3_14() {
    every_kind_of_step("3.14").await;
}

#[tokio::test]
async fn every_kind_of_step_on_3_14t() {
    every_kind_of_step("3.14t").await;
}

#[tokio::test]
async fn every_kind_of_step_on_standalone_3_14() {
    every_kind_of_step("standalone-3.14").await;
}

#[tokio::test]
async fn pause_and_step_without_breakpoints_on_python_and_sleep() {
    let scratch = crate::support::ScratchDir::new("python-pause-step");
    let script = scratch.path().join("busy_pause.py");
    std::fs::write(
        &script,
        "import time\n\ndef spin(n):\n    total = 0\n    for i in range(n):\n        total += i\n        total %= 1000003\n    return total\n\ndef main():\n    print('READY', flush=True)\n    t = time.monotonic()\n    while time.monotonic() - t < 10:\n        r = spin(50000)\n        time.sleep(0.05)\n    print('BUSY DONE', flush=True)\n\nmain()\n", // sleep-ok: workload
    )
    .expect("write busy_pause.py");
    let script_str = script.to_str().expect("script utf-8");

    for build in ["3.14", "3.12"] {
        let mut session = PythonSession::launch(build, script_str, &[]).await;
        session.wait_for_output("READY").await;

        // First pause with ZERO breakpoints ever set: may land in Python or time.sleep.
        session.pause().await;
        let (paused_frame, _) = selected(&mut session).await;
        assert!(
            paused_frame.recorded.is_some(),
            "{build}: pause must select the calling Python frame, got {paused_frame:?}"
        );

        // Step Over from the native pause must succeed and land on a Python line.
        let reason = step(&mut session, StepKind::OverSource).await;
        assert_eq!(
            reason,
            stepped(StepKind::OverSource),
            "{build}: next after first pause must stop at Python line, not exit or refuse"
        );
        let (after_over, _) = selected(&mut session).await;
        assert!(
            after_over.recorded.is_some(),
            "{build}: expected Python frame after OverSource: {after_over:?}"
        );

        // Continue briefly, pause again (agent is now loaded!), and verify Step Into works too.
        session.resume().await;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await; // sleep-ok: workload let target run before second pause
        session.pause().await;
        let (second_paused, _) = selected(&mut session).await;
        assert!(
            second_paused.recorded.is_some(),
            "{build}: second pause must land on a Python frame: {second_paused:?}"
        );

        let reason = step(&mut session, StepKind::IntoSource).await;
        assert_eq!(
            reason,
            stepped(StepKind::IntoSource),
            "{build}: stepIn after second pause must succeed"
        );
        let (after_into, _) = selected(&mut session).await;
        assert!(
            after_into.recorded.is_some(),
            "{build}: expected Python frame after IntoSource: {after_into:?}"
        );

        session.shutdown().await;
    }
}

#[tokio::test]
async fn pause_inside_callee_and_step_out_returns_to_caller() {
    let scratch = crate::support::ScratchDir::new("python-pause-stepout");
    let script = scratch.path().join("spin_callee.py");
    std::fs::write(
        &script,
        "def spin(n):\n    total = 0\n    for i in range(n):\n        total += i\n        total %= 1000003\n    return total\n\ndef main():\n    print('READY', flush=True)\n    acc = 0\n    for _ in range(500):\n        acc += spin(200000)\n    print('DONE', acc, flush=True)\n\nmain()\n",
    )
    .expect("write spin_callee.py");
    let script_str = script.to_str().expect("script utf-8");

    let mut session = PythonSession::launch("3.14", script_str, &[]).await;
    session.wait_for_output("READY").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await; // sleep-ok: workload let spin() enter its hot loop

    session.pause().await;
    let (paused_frame, _) = selected(&mut session).await;
    let paused_fn = paused_frame
        .recorded
        .as_ref()
        .map(|rec| rec.function.as_ref());
    assert!(
        matches!(paused_fn, Some("spin" | "main")),
        "expected pause in spin or main, got {paused_frame:?}"
    );

    if paused_fn == Some("spin") {
        let reason = step(&mut session, StepKind::Out).await;
        assert_eq!(reason, stepped(StepKind::Out));
        let (after_out, _) = selected(&mut session).await;
        assert_eq!(
            after_out.recorded.as_ref().map(|r| r.function.as_ref()),
            Some("main"),
            "stepOut from paused spin() must land in main(): {after_out:?}"
        );
    } else {
        let reason = step(&mut session, StepKind::OverSource).await;
        assert_eq!(reason, stepped(StepKind::OverSource));
    }

    session.shutdown().await;
}

#[tokio::test]
async fn finish_reports_python_return_value() {
    let scratch = crate::support::ScratchDir::new("python-finish-return");
    let script = scratch.path().join("ret_val.py");
    std::fs::write(
        &script,
        "def answer(x):\n    res = x * 6\n    return res\n\ndef main():\n    v = answer(7)\n    print('GOT', v, flush=True)\n\nmain()\n",
    )
    .expect("write ret_val.py");
    let script_str = script.to_str().expect("script utf-8");

    let requests = vec![(
        BreakpointSpec::Source {
            path: script.clone(),
            line: LineNumber::new(2).expect("line 2"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )];
    let (mut session, reason, _) =
        PythonSession::launch_to_stop("3.14", script_str, &[], requests).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    let reason = step(&mut session, StepKind::Out).await;
    assert_eq!(reason, stepped(StepKind::Out));

    let vars = session
        .scenario
        .operation("variables", session.scenario.handle().variables())
        .await;
    let returned = vars
        .variables
        .iter()
        .find(|var| var.kind == microscope::VariableKind::Returned)
        .unwrap_or_else(|| panic!("expected VariableKind::Returned after finish: {vars:?}"));
    assert_eq!(&*returned.name, "answer");
    assert!(
        format!("{returned:?}").contains("42"),
        "expected returned value 42, got {returned:?}"
    );
    assert_eq!(
        session.scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    assert!(session.output().contains("GOT 42"));
    session.shutdown().await;
}

#[tokio::test]
async fn evaluate_call_runs_python_expressions_and_methods_in_frame() {
    let scratch = crate::support::ScratchDir::new("python-eval-call");
    let script = scratch.path().join("call_expr.py");
    std::fs::write(
        &script,
        "class User:\n    def __init__(self, name, role):\n        self.name = name\n        self.role = role\n    def is_admin(self):\n        return self.role == 'admin'\n    @property\n    def upper(self):\n        return self.name.upper()\n\ndef inner(user, items):\n    marker = 1\n    return marker\n\ndef outer(scale):\n    u = User('alice', 'admin')\n    return inner(u, [10, 20, 30]) + scale\n\nprint('CALL_DONE', outer(3), flush=True)\n",
    )
    .expect("write call_expr.py");
    let script_str = script.to_str().expect("script utf-8");

    let requests = vec![(
        BreakpointSpec::Source {
            path: script.clone(),
            line: LineNumber::new(12).expect("line 12"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )];
    let (mut session, reason, _) =
        PythonSession::launch_to_stop("3.14", script_str, &[], requests).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    let is_admin = session
        .scenario
        .operation(
            "call is_admin",
            session.scenario.handle().evaluate_call("user.is_admin()"),
        )
        .await;
    assert!(
        is_admin.ok
            && &*is_admin.text == "True"
            && &*is_admin.type_name == "bool"
            && is_admin.object.is_some(),
        "{is_admin:?}"
    );

    let upper = session
        .scenario
        .operation(
            "call upper",
            session.scenario.handle().evaluate_call("user.upper"),
        )
        .await;
    assert!(
        upper.ok && &*upper.text == "'ALICE'" && &*upper.type_name == "str",
        "{upper:?}"
    );

    let len_expr = session
        .scenario
        .operation(
            "call len",
            session.scenario.handle().evaluate_call("len(items) + 100"),
        )
        .await;
    assert!(
        len_expr.ok && &*len_expr.text == "103" && &*len_expr.type_name == "int",
        "{len_expr:?}"
    );

    let err_expr = session
        .scenario
        .operation(
            "call div0",
            session.scenario.handle().evaluate_call("1 / 0"),
        )
        .await;
    assert!(
        !err_expr.ok && err_expr.text.contains("ZeroDivisionError"),
        "{err_expr:?}"
    );

    session.select_python_frame("outer").await;
    let caller_expr = session
        .scenario
        .operation(
            "call caller",
            session.scenario.handle().evaluate_call("scale * 7"),
        )
        .await;
    assert!(
        caller_expr.ok && &*caller_expr.text == "21" && &*caller_expr.type_name == "int",
        "{caller_expr:?}"
    );

    assert_eq!(
        session.scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    assert!(session.output().contains("CALL_DONE 4"));
    session.shutdown().await;
}

#[test]
fn uncaught_python_exceptions_stop_at_raising_frame_by_default_with_full_messages() {
    let scratch = crate::support::ScratchDir::new("python-exc-uncaught");
    let script = scratch.path().join("exc_cases.py");
    std::fs::write(
        &script,
        "import sys\n\nclass Custom(Exception):\n    ran = False\n    def __init__(self, code, msg):\n        self.code = code\n        super().__init__(msg)\n    def __str__(self):\n        Custom.ran = True\n        return f'[{self.code}] {self.args[0]}'\n\ndef two_args():\n    raise OSError(2, 'No such file', 'missing.txt')\n\ndef custom():\n    raise Custom(7, 'custom msg')\n\nglobals()[sys.argv[1]]()\n",
    )
    .expect("write exc_cases.py");

    let inner_script = scratch.path().join("exc_inner.py");
    std::fs::write(
        &inner_script,
        "def inner(n):\n    raise ValueError(f'boom {n}')\n\ninner(42)\n",
    )
    .expect("write exc_inner.py");
    let out_inner = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug", "--batch", "-e", "run", "-e", "bt", "-e", "print n", "-e", "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&inner_script)
        .output()
        .expect("run exc_inner");
    let text_inner = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_inner.stdout),
        String::from_utf8_lossy(&out_inner.stderr)
    );
    assert!(
        text_inner.contains("in inner at")
            && text_inner.contains("ValueError: boom 42")
            && text_inner.contains("42"),
        "expected default uncaught stop in inner with local n=42:\n{text_inner}"
    );

    let out_os = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-e",
            "catch python-uncaught off",
            "-e",
            "catch python-uncaught",
            "-e",
            "run",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .arg("two_args")
        .output()
        .expect("run exc_cases two_args");
    let text_os = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_os.stdout),
        String::from_utf8_lossy(&out_os.stderr)
    );
    assert!(
        text_os.contains("[Errno 2] No such file: 'missing.txt'")
            && text_os.contains("python-uncaught"),
        "expected full OSError message and bare toggle on:\n{text_os}"
    );

    let out_custom = std::process::Command::new(crate::support::microscope_bin())
        .args(["debug", "--batch", "-e", "run", "-e", "continue"])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .arg("custom")
        .output()
        .expect("run exc_cases custom");
    let text_custom = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_custom.stdout),
        String::from_utf8_lossy(&out_custom.stderr)
    );
    assert!(
        text_custom.contains("Custom: custom msg"),
        "expected Custom: custom msg without running __str__:\n{text_custom}"
    );
}

#[test]
fn c_caught_protocol_exceptions_do_not_false_stop_uncaught_filter() {
    let scratch = crate::support::ScratchDir::new("python-exc-c-caught");
    let script = scratch.path().join("c_caught.py");
    std::fs::write(
        &script,
        "\
import re

class Seq:
    def __getitem__(self, i):
        if i < 2:
            return i
        raise IndexError(i)

class Prop:
    @property
    def missing(self):
        raise AttributeError('nope')

def gen():
    yield 1

m = re.search(r'(\\d+)', 'abc123def')
items = list(Seq())
has = hasattr(Prop(), 'missing')
val = getattr(Prop(), 'missing', 42)
nxt = next(iter(gen()), None)
print('ALL_OK', m.group(1), items, has, val, nxt)
",
    )
    .expect("write c_caught.py");

    let out = std::process::Command::new(crate::support::microscope_bin())
        .args(["debug", "--batch", "-e", "run"])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&script)
        .output()
        .expect("run c_caught.py");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("ALL_OK 123 [0, 1] False 42 1") && !text.contains("unhandled exception"),
        "expected C-caught protocol exceptions not to stop under default python-uncaught:\n{text}"
    );
}

#[test]
fn raised_python_exceptions_filter_by_type_exclude_stdlib_and_dedup_async() {
    let scratch = crate::support::ScratchDir::new("python-exc-raised");
    let async_script = scratch.path().join("raise_async.py");
    std::fs::write(
        &async_script,
        "import asyncio, json\nasync def a5(): raise ValueError('once')\nasync def a4(): await a5()\nasync def a3(): await a4()\nasync def a2(): await a3()\nasync def a1(): await a2()\nasync def main():\n    await asyncio.sleep(0.01)\n    try:\n        await a1()\n    except ValueError:\n        pass\n    print('ASYNC_OK', json.dumps([1]), flush=True)\nasyncio.run(main())\n", // sleep-ok: workload
    )
    .expect("write raise_async.py");
    let out_async = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-e",
            "catch python-raised on",
            "-e",
            "run",
            "-e",
            "continue",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&async_script)
        .output()
        .expect("run raise_async.py");
    let text_async = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_async.stdout),
        String::from_utf8_lossy(&out_async.stderr)
    );
    assert_eq!(
        text_async.matches("exception was raised").count(),
        1,
        "expected exactly 1 stop (deduped async + stdlib excluded):\n{text_async}"
    );
    assert!(
        text_async.contains("in a5 at") && text_async.contains("ASYNC_OK"),
        "expected stop in a5 and clean exit:\n{text_async}"
    );

    let typed_script = scratch.path().join("raise_typed.py");
    std::fs::write(
        &typed_script,
        "for exc in (KeyError('k'), TypeError('t'), ValueError('wanted')):\n    try:\n        raise exc\n    except Exception:\n        pass\nprint('TYPED_OK', flush=True)\n",
    )
    .expect("write raise_typed.py");
    let out_typed = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-e",
            "catch python-raised ValueError",
            "-e",
            "run",
            "-e",
            "continue",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&typed_script)
        .output()
        .expect("run raise_typed.py");
    let text_typed = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_typed.stdout),
        String::from_utf8_lossy(&out_typed.stderr)
    );
    assert_eq!(
        text_typed.matches("exception was raised").count(),
        1,
        "expected exactly 1 stop matching ValueError:\n{text_typed}"
    );
    assert!(
        text_typed.contains("ValueError: wanted") && text_typed.contains("TYPED_OK"),
        "expected stop on ValueError: wanted:\n{text_typed}"
    );
}

#[test]
fn user_uncaught_filter_stops_before_framework_swallows_exception() {
    let scratch = crate::support::ScratchDir::new("python-exc-user-uncaught");
    let site_dir = scratch.path().join("site-packages");
    std::fs::create_dir_all(&site_dir).expect("create site-packages");
    std::fs::write(
        site_dir.join("fakefw.py"),
        "def dispatch(fn):\n    try:\n        return fn()\n    except Exception:\n        return '500'\n",
    )
    .expect("write fakefw.py");
    let app_script = scratch.path().join("user_app.py");
    std::fs::write(
        &app_script,
        format!(
            "import sys\nsys.path.insert(0, {:?})\nimport fakefw\ndef user_view():\n    req_id = 77\n    raise RuntimeError('view failed')\nprint('APP_RES', fakefw.dispatch(user_view), flush=True)\n",
            site_dir.to_str().expect("site_dir utf-8")
        ),
    )
    .expect("write user_app.py");
    let out_user = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-e",
            "catch python-user-uncaught",
            "-e",
            "run",
            "-e",
            "print req_id",
            "-e",
            "continue",
        ])
        .arg(python::interpreter("3.14"))
        .arg("--")
        .arg(&app_script)
        .output()
        .expect("run user_app.py");
    let text_user = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_user.stdout),
        String::from_utf8_lossy(&out_user.stderr)
    );
    assert!(
        text_user.contains("in user_view at")
            && text_user.contains("RuntimeError: view failed")
            && text_user.contains("77")
            && text_user.contains("APP_RES 500"),
        "expected python-user-uncaught to stop in user_view with req_id=77:\n{text_user}"
    );
}

#[test]
fn catch_python_raised_before_run_skips_bootstrap_and_stdlib() {
    let out = std::process::Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "--no-config",
            "-e",
            "catch python-raised",
            "-e",
            "run",
            "--",
        ])
        .arg(python::interpreter("3.14"))
        .args([
            "-c",
            "import json, urllib.request; print('STDLIB_CLEAN', flush=True)",
        ])
        .output()
        .expect("run catch python-raised before run");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("STDLIB_CLEAN") && !text.contains("exception was raised"),
        "expected 0 spurious stops from bootstrap/stdlib when catch python-raised is set before run:\n{text}"
    );
}
