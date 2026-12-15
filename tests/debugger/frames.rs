use crate::support;

use std::fs;
use std::path::Path;

use microscope::{
    CoreDumpOptions, DebuggerEvent, DereferenceState, Error, ExceptionDisposition, ExitStatus,
    IntegerValue, PresentedFrame, ResumeScope, ScalarValue, StackFrame, StackFrameId, StepKind,
    StopReason, ThreadId, ValueChildQuery, ValueChildren, Variable, VariableState,
    VariableUnavailableReason, VariableValue, WatchAccess, WatchScope, WatchpointInvalidation,
};
use support::Scenario;

#[test]
fn fixtures_were_built_from_this_checkout() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let checkout = format!("checkout={}", root.display());
    let listed = |directory: &Path| {
        fs::read_dir(directory)
            .expect("run `just build-test-programs`")
            .map(|entry| entry.expect("a directory entry").path())
            .collect::<Vec<_>>()
    };

    let mut stamps = Vec::new();
    let mut directories = vec![root.join("build/test-programs")];

    while let Some(directory) = directories.pop() {
        for path in listed(&directory) {
            if path.is_dir() {
                directories.push(path);
            } else if path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == ".stamps")
                && path.extension().is_some_and(|ext| ext == "stamp")
                && path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| name.starts_with("build__"))
            {
                stamps.push(path);
            }
        }
    }

    stamps.extend(
        listed(&root.join("build/tokio-target"))
            .into_iter()
            .map(|variant| variant.join(".checkout")),
    );

    assert!(stamps.len() > 100, "{stamps:?}");
    let foreign = stamps
        .iter()
        .filter(|stamp| {
            fs::read_to_string(stamp)
                .map_or(true, |text| !text.lines().any(|line| line == checkout))
        })
        .collect::<Vec<_>>();

    assert!(
        foreign.is_empty(),
        "{} of {}: {foreign:?}",
        foreign.len(),
        stamps.len()
    );
}

const VARIANTS: [&str; 5] = ["gcc-o0", "gcc-o2", "gcc-o2-nopie", "clang-o0", "clang-o2"];

fn fixture_line(fixture: &str, needle: &str) -> u64 {
    let source = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture))
        .expect("read fixture source");
    let index = source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{fixture} has no line containing {needle:?}"));
    u64::try_from(index + 1).expect("line fits u64")
}

fn frames_line(needle: &str) -> u64 {
    fixture_line("tests/fixtures/c/frames.c", needle)
}

fn function_name(frame: &StackFrame) -> Option<&str> {
    frame
        .function
        .as_ref()
        .map(|function| function.name.as_ref())
}

async fn backtrace(scenario: &Scenario) -> Vec<StackFrame> {
    scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await
        .frames
        .to_vec()
}

async fn select(scenario: &mut Scenario, level: usize) -> StackFrame {
    let frames = backtrace(scenario).await;
    let frame = frames
        .get(level)
        .unwrap_or_else(|| panic!("no frame {level} in {frames:#?}"));
    let selected = scenario
        .operation("select frame", scenario.handle().select_frame(frame.id))
        .await;
    assert_eq!(&selected, frame, "selection returns the backtrace's frame");
    assert_eq!(
        scenario.snapshot().await.selected_frame,
        Some(frame.id),
        "the snapshot publishes the selection"
    );
    selected
}

fn integer(value: &VariableValue) -> Option<i128> {
    let integer = |value: &IntegerValue| match *value {
        IntegerValue::Signed(value) => Some(value),
        IntegerValue::Unsigned(value) => i128::try_from(value).ok(),
    };

    match value {
        VariableValue::Scalar(ScalarValue::Signed(value)) => Some(*value),
        VariableValue::Scalar(ScalarValue::Unsigned(value)) => i128::try_from(*value).ok(),
        VariableValue::Scalar(ScalarValue::Boolean(value)) => Some(i128::from(*value)),
        VariableValue::Enumeration { value, .. } => integer(value),
        VariableValue::Address(address) => Some(i128::from(address.address.get())),
        _ => None,
    }
}

fn available_integer(variable: &Variable) -> Option<i128> {
    match &variable.state {
        VariableState::Available { value, .. } => Some(
            integer(value)
                .unwrap_or_else(|| panic!("{} is not an integer: {value:?}", variable.name)),
        ),
        _ => None,
    }
}

const fn honestly_unavailable(reason: &VariableUnavailableReason) -> bool {
    matches!(
        reason,
        VariableUnavailableReason::OptimizedOut(_)
            | VariableUnavailableReason::UnavailableAtInstruction
            | VariableUnavailableReason::Unsupported(_)
            | VariableUnavailableReason::RegisterNotSaved(_)
            | VariableUnavailableReason::EntryValue(_)
    )
}

fn truth(function: &str, name: &str, recursion: Option<i128>, argc: i128) -> Option<i128> {
    match (function, name) {
        ("frames_leaf", "token") | ("frames_relay", "value") | ("frames_inlined", "doubled") => {
            Some(12)
        }
        ("frames_leaf", "leaf_local") => Some(120),
        ("frames_inlined", "base") => Some(6),
        ("frames_keep" | "frames_recurse", "seed") => Some(5),
        ("frames_keep", "kept") => Some(16),
        ("frames_recurse", "depth") => recursion,
        ("frames_recurse", "level") => recursion.map(|depth| depth * 100 + 5),
        ("main", "argc") => Some(argc),
        _ => None,
    }
}

fn required(variant: &str) -> &'static [(&'static str, &'static str)] {
    match variant {
        "gcc-o0" | "clang-o0" => &[
            ("frames_leaf", "token"),
            ("frames_leaf", "leaf_local"),
            ("frames_relay", "value"),
            ("frames_inlined", "base"),
            ("frames_inlined", "doubled"),
            ("frames_keep", "seed"),
            ("frames_keep", "kept"),
            ("frames_recurse", "depth"),
            ("frames_recurse", "level"),
            ("frames_recurse", "seed"),
            ("main", "argc"),
        ],
        "gcc-o2" | "gcc-o2-nopie" => &[
            ("frames_leaf", "leaf_local"),
            ("frames_inlined", "base"),
            ("frames_inlined", "doubled"),
            ("frames_keep", "seed"),
            ("frames_keep", "kept"),
        ],
        "clang-o2" => &[
            ("frames_leaf", "leaf_local"),
            ("frames_inlined", "base"),
            ("frames_keep", "seed"),
            ("frames_recurse", "depth"),
            ("frames_recurse", "seed"),
        ],
        _ => unreachable!("unknown variant {variant}"),
    }
}

fn call_line(function: &str, recursion: Option<i128>) -> Option<u64> {
    match (function, recursion) {
        ("frames_relay", _) => Some(frames_line("int64_t result = frames_leaf(value);")),
        ("frames_inlined", _) => Some(frames_line("int64_t result = frames_relay(doubled);")),
        ("frames_keep", _) => Some(frames_line("int64_t result = frames_inlined(seed + 1);")),
        ("frames_recurse", Some(0)) => Some(frames_line("return frames_keep(seed) + level;")),
        ("frames_recurse", Some(_)) => Some(frames_line(
            "int64_t below = frames_recurse(depth - 1, seed);",
        )),
        ("main", _) => Some(frames_line(
            "int64_t total = frames_recurse(3, frames_seed);",
        )),
        _ => None,
    }
}

async fn check_frame_truth(scenario: &mut Scenario, variant: &str, argc: i128) {
    let frames = backtrace(scenario).await;
    let names = frames
        .iter()
        .map(|frame| function_name(frame).unwrap_or("?").to_owned())
        .collect::<Vec<_>>();
    let main = names
        .iter()
        .position(|name| name == "main")
        .unwrap_or_else(|| panic!("{variant}: no main frame in {names:?}"));
    let recursion_frames = names
        .iter()
        .filter(|name| *name == "frames_recurse")
        .count();
    let mut required = required(variant).to_vec();
    let mut compared = 0;

    for level in (0..=main).rev() {
        let frame = select(scenario, level).await;
        let function = names[level].as_str();

        let recursion = (function == "frames_recurse" && recursion_frames == 4).then(|| {
            i128::try_from(
                names[..level]
                    .iter()
                    .filter(|name| *name == "frames_recurse")
                    .count(),
            )
            .expect("depth fits i128")
        });
        let context = format!("{variant} frame {level} ({function})");

        let snapshot = scenario
            .operation("variables", scenario.handle().variables())
            .await;
        assert_eq!(snapshot.stack_frame, frame.id, "{context}");
        assert_eq!(
            snapshot.frame,
            if function == "frames_inlined" {
                PresentedFrame::Inline(frame.code_instance.expect("inline frames name an instance"))
            } else {
                PresentedFrame::Physical
            },
            "{context}"
        );
        for variable in snapshot.variables.iter() {
            let expected = truth(function, &variable.name, recursion, argc);
            match &variable.state {
                VariableState::Available { .. } => {
                    if let Some(expected) = expected {
                        assert_eq!(
                            available_integer(variable),
                            Some(expected),
                            "{context}: {} has another frame's value",
                            variable.name
                        );
                        compared += 1;
                        required.retain(|required| *required != (function, &*variable.name));
                    }
                }
                VariableState::Unavailable(reason) => assert!(
                    honestly_unavailable(reason),
                    "{context}: {} is unavailable for an unexpected reason: {reason}",
                    variable.name
                ),
                state => panic!("{context}: {} is {state:?}", variable.name),
            }
        }

        let location = scenario
            .operation("location", scenario.handle().current_location())
            .await;
        assert_eq!(Some(location.address), frame.instruction, "{context}");
        assert_eq!(location.image.function, frame.function, "{context}");
        assert_eq!(location.image.source, frame.source, "{context}");

        if let Some(line) = call_line(function, recursion) {
            let source = frame
                .source
                .as_ref()
                .unwrap_or_else(|| panic!("{context} has no source"));
            assert_eq!(source.line.get(), line, "{context}");
            let context_lines = scenario
                .operation("source", scenario.handle().source_context(1))
                .await;
            assert_eq!(context_lines.line.get(), line, "{context}");
            assert_eq!(context_lines.lines.len(), 3, "{context}");
        }
    }

    assert!(
        required.is_empty(),
        "{variant}: values that must be available were not: {required:?}"
    );
    assert!(compared >= 5, "{variant}: only {compared} values compared");
}

async fn check_unsaved_register(scenario: &mut Scenario) {
    let frames = backtrace(scenario).await;
    let inlined = frames
        .iter()
        .position(|frame| function_name(frame) == Some("frames_inlined"))
        .expect("frames_inlined frame");
    select(scenario, inlined).await;
    let doubled = scenario
        .operation("doubled", scenario.handle().variable("doubled"))
        .await;
    assert_eq!(
        doubled.state,
        VariableState::Unavailable(VariableUnavailableReason::RegisterNotSaved("rdi".into()))
    );

    let registers = scenario
        .operation("caller registers", scenario.handle().registers())
        .await;
    let register = |name: &str| {
        registers
            .registers
            .iter()
            .find(|register| &*register.register.name == name)
            .unwrap_or_else(|| panic!("no register {name}"))
            .bytes
            .clone()
    };

    assert_eq!(register("rdi"), None);
    assert_eq!(register("orig_rax"), None);
    assert_eq!(
        register("rip").as_deref(),
        Some(
            &frames[inlined]
                .instruction
                .expect("a thread's frame has an instruction")
                .get()
                .to_le_bytes()[..]
        )
    );
    assert!(register("rsp").is_some() && register("fs_base").is_some());

    select(scenario, 0).await;
    let registers = scenario
        .operation("registers", scenario.handle().registers())
        .await;

    let rdi = registers
        .registers
        .iter()
        .find(|register| &*register.register.name == "rdi")
        .expect("rdi");
    assert_eq!(
        rdi.bytes.as_deref(),
        Some(&0x5ca1_ab1e_u64.to_le_bytes()[..])
    );
}

#[tokio::test]
async fn caller_frames_show_their_own_values_live_across_the_compiler_matrix() {
    let line = frames_line("frames_sink = leaf_local;");
    for variant in VARIANTS {
        let mut scenario = Scenario::launch(&format!("frames-{variant}"));
        scenario.add_source_breakpoint("frames.c", line).await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        check_frame_truth(&mut scenario, variant, 1).await;
        if variant == "clang-o2" {
            check_unsaved_register(&mut scenario).await;
        }

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn go_caller_frames_refuse_registers_go_callees_overwrite() {
    let mut scenario = Scenario::launch("frames-go-o2");
    scenario.add_breakpoint("main.leaf").await;
    let mut reason = scenario.run_to_stop().await;

    while matches!(&reason, StopReason::Exception(exception) if exception.code == 23) {
        reason = scenario.resume_to_stop().await;
    }

    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    assert_eq!(integer_variable(&scenario, "y").await, 2000);

    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "main.held", 0)).await;

    for (name, register) in [("a", "rax"), ("b", "rbx")] {
        let variable = scenario
            .operation(name, scenario.handle().variable(name))
            .await;
        assert_eq!(
            variable.state,
            VariableState::Unavailable(VariableUnavailableReason::RegisterNotSaved(
                register.into()
            )),
            "{name}"
        );
    }

    select(&mut scenario, level_of(&frames, "main.spilled", 0)).await;
    assert_eq!(integer_variable(&scenario, "seed").await, 10);
    scenario.shutdown().await;
}

#[tokio::test]
async fn caller_frames_match_live_values_in_core_dumps() {
    for variant in ["gcc-o0", "clang-o2"] {
        let core = Scenario::fixture(&format!("frames-{variant}.core"));
        let mut scenario = Scenario::open_core(
            format!("frames {variant} core"),
            &CoreDumpOptions::new(core),
        );
        check_frame_truth(&mut scenario, variant, 2).await;
        if variant == "clang-o2" {
            check_unsaved_register(&mut scenario).await;
        }

        scenario.shutdown().await;
    }
}

async fn stop_in_leaf(variant: &str) -> Scenario {
    let mut scenario = Scenario::launch(&format!("frames-{variant}"));
    scenario
        .add_source_breakpoint("frames.c", frames_line("frames_sink = leaf_local;"))
        .await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    scenario
}

fn level_of(frames: &[StackFrame], function: &str, nth: usize) -> usize {
    frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| function_name(frame) == Some(function))
        .nth(nth)
        .map_or_else(
            || panic!("no frame {nth} of {function} in {frames:#?}"),
            |(level, _)| level,
        )
}

async fn integer_variable(scenario: &Scenario, name: &str) -> i128 {
    let variable = scenario
        .operation(name, scenario.handle().variable(name))
        .await;
    available_integer(&variable).unwrap_or_else(|| panic!("{name} is {:?}", variable.state))
}

async fn innermost_function(scenario: &Scenario) -> String {
    function_name(&backtrace(scenario).await[0])
        .expect("innermost frame has a function")
        .to_owned()
}

#[tokio::test]
async fn frame_selection_lasts_until_the_next_stop() {
    let mut scenario = stop_in_leaf("gcc-o0").await;
    let snapshot = scenario.snapshot().await;
    assert_eq!(snapshot.selected_frame, Some(StackFrameId::INNERMOST));

    let frames = backtrace(&scenario).await;
    let recursion = level_of(&frames, "frames_recurse", 0);
    select(&mut scenario, recursion).await;

    let selected = scenario.snapshot().await;
    assert!(
        selected.revision > snapshot.revision,
        "selection is a state change"
    );
    assert_eq!(
        selected.stop_id, snapshot.stop_id,
        "selection keeps the stop"
    );
    assert_eq!(integer_variable(&scenario, "depth").await, 0);

    assert_eq!(backtrace(&scenario).await, frames);
    assert_eq!(
        scenario
            .operation("registers", scenario.handle().registers())
            .await
            .registers
            .iter()
            .find(|register| &*register.register.name == "rip")
            .and_then(|register| register.bytes.clone()),
        Some(
            frames[recursion]
                .instruction
                .expect("a thread's frame has an instruction")
                .get()
                .to_le_bytes()
                .into()
        )
    );

    let outermost = frames.last().expect("frames").id;
    scenario
        .add_source_breakpoint("frames.c", frames_line("frames_sink = total;"))
        .await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    assert_eq!(
        scenario.snapshot().await.selected_frame,
        Some(StackFrameId::INNERMOST),
        "a new stop selects the innermost frame"
    );
    assert_eq!(innermost_function(&scenario).await, "main");
    assert_eq!(integer_variable(&scenario, "total").await, 769);

    let shallow = backtrace(&scenario).await;
    assert!(matches!(
        scenario.handle().select_frame(outermost).await,
        Err(Error::FrameNotFound { frame, frames })
            if frame == outermost && frames as usize == shallow.len()
    ));
    assert_eq!(
        scenario.snapshot().await.selected_frame,
        Some(StackFrameId::INNERMOST),
        "a failed selection keeps the selected frame"
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn explicit_contexts_inspect_any_frame_without_selecting_it() {
    use microscope::StopContext;

    let mut scenario = stop_in_leaf("gcc-o0").await;
    let snapshot = scenario.snapshot().await;
    let stop = snapshot.stop_id.expect("stopped");
    let thread = snapshot
        .selected
        .and_then(microscope::ExecutionContext::as_thread)
        .expect("selected thread");
    let frames = backtrace(&scenario).await;
    let recursion = level_of(&frames, "frames_recurse", 0);
    let handle = scenario.handle().clone();
    let view = handle.at(StopContext {
        stop,
        execution: thread.into(),
        frame: frames[recursion].id,
    });

    let location = scenario.operation("location", view.location()).await;
    assert_eq!(
        location
            .image
            .function
            .map(|function| function.name.to_string()),
        Some("frames_recurse".to_owned())
    );
    let depth = scenario
        .operation("variables", view.variables())
        .await
        .variables
        .iter()
        .find(|variable| &*variable.name == "depth")
        .and_then(available_integer);
    assert_eq!(depth, Some(0));
    let registers = scenario.operation("registers", view.registers()).await;
    assert!(registers.registers.iter().any(|register| {
        &*register.register.name == "rip"
            && register.bytes.as_deref()
                == Some(
                    &frames[recursion]
                        .instruction
                        .expect("a thread's frame has an instruction")
                        .get()
                        .to_le_bytes()[..],
                )
    }));
    assert_eq!(
        scenario
            .operation("backtrace", view.backtrace())
            .await
            .frames[..],
        frames[..]
    );

    let source = scenario.operation("source", view.source_context(0)).await;
    assert_eq!(
        source.line.get(),
        frames[recursion]
            .source
            .as_ref()
            .expect("source")
            .line
            .get()
    );

    assert_eq!(
        scenario.snapshot().await.selected_frame,
        Some(StackFrameId::INNERMOST)
    );
    assert_eq!(integer_variable(&scenario, "leaf_local").await, 120);

    assert!(matches!(
        scenario
            .handle()
            .at(StopContext {
                stop,
                execution: ThreadId::new(u64::from(u32::MAX)).into(),
                frame: StackFrameId::INNERMOST,
            })
            .backtrace()
            .await,
        Err(Error::UnknownThread(_))
    ));

    scenario
        .add_source_breakpoint("frames.c", frames_line("frames_sink = total;"))
        .await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    assert!(matches!(view.variables().await, Err(Error::StaleStop)));
    assert!(matches!(view.registers().await, Err(Error::StaleStop)));
    assert!(matches!(view.location().await, Err(Error::StaleStop)));
    scenario.shutdown().await;
}

#[tokio::test]
async fn each_thread_keeps_its_own_selected_frame() {
    let core = Scenario::fixture("crash-gcc-o0-segv.core");
    let mut scenario = Scenario::open_core("crash threads", &CoreDumpOptions::new(core));
    let snapshot = scenario.snapshot().await;
    let crashing = snapshot
        .selected
        .and_then(microscope::ExecutionContext::as_thread)
        .expect("selected thread");
    let worker = snapshot
        .threads
        .iter()
        .map(|thread| thread.id)
        .find(|thread| *thread != crashing)
        .expect("worker thread");

    select(&mut scenario, 1).await;
    assert_eq!(innermost_function(&scenario).await, "crash_segv");
    assert_eq!(
        scenario
            .operation("location", scenario.handle().current_location())
            .await
            .image
            .function
            .map(|function| function.name.to_string()),
        Some("main".to_owned())
    );

    scenario
        .operation("select worker", scenario.handle().select_context(worker))
        .await;
    assert_eq!(
        scenario.snapshot().await.selected_frame,
        Some(StackFrameId::INNERMOST),
        "another thread starts at its innermost frame"
    );

    let worker_frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&worker_frames, "worker_main", 0)).await;
    assert!(matches!(
        scenario.handle().variable("local_id").await,
        Err(Error::VariableNotFound(_))
    ));

    scenario
        .operation(
            "select crashing",
            scenario.handle().select_context(crashing),
        )
        .await;

    let snapshot = scenario.snapshot().await;
    assert_eq!(snapshot.selected_frame.map(StackFrameId::get), Some(1));

    assert!(matches!(
        scenario.handle().variable("depth").await,
        Err(Error::VariableNotFound(_))
    ));
    scenario.shutdown().await;
}

#[tokio::test]
async fn value_capabilities_evaluate_in_the_frame_that_produced_them() {
    let core = Scenario::fixture("frames-gcc-o2.core");
    let mut scenario = Scenario::open_core("gcc-o2", &CoreDumpOptions::new(core));
    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "frames_keep", 0)).await;
    let pointer = scenario
        .operation("kept_pointer", scenario.handle().variable("kept_pointer"))
        .await;
    let VariableState::Available {
        value: VariableValue::ImplicitPointer,
        dereference: DereferenceState::Available(reference),
        ..
    } = pointer.state
    else {
        panic!("kept_pointer is {:?}", pointer.state);
    };

    assert_eq!(integer_variable(&scenario, "kept").await, 16);

    select(&mut scenario, 0).await;
    let target = scenario
        .operation("dereference", scenario.handle().dereference(reference))
        .await;
    let VariableState::Available { value, .. } = &target.state else {
        panic!("*kept_pointer is {:?}", target.state);
    };

    assert_eq!(integer(value), Some(16));
    scenario.shutdown().await;

    let core = Scenario::fixture("frames-gcc-o0.core");
    let mut scenario = Scenario::open_core("gcc-o0", &CoreDumpOptions::new(core));
    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "frames_keep", 0)).await;
    let pair = scenario
        .operation("pair", scenario.handle().variable("pair"))
        .await;
    let VariableState::Available {
        children: ValueChildren::Available(reference),
        ..
    } = pair.state
    else {
        panic!("pair is {:?}", pair.state);
    };

    select(&mut scenario, 0).await;
    let members = scenario
        .operation(
            "pair members",
            scenario
                .handle()
                .value_children(reference, ValueChildQuery::default()),
        )
        .await;

    let values = members
        .children
        .iter()
        .map(|child| match &child.state {
            VariableState::Available { value, .. } => integer(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(values, [Some(5), Some(-5)]);
    scenario.shutdown().await;
}

#[tokio::test]
async fn finish_runs_until_the_selected_frame_returns() {
    for variant in ["gcc-o0", "clang-o2"] {
        let mut scenario = stop_in_leaf(variant).await;
        let frames = backtrace(&scenario).await;
        let depth_one = level_of(&frames, "frames_recurse", 1);
        select(&mut scenario, depth_one).await;
        assert_eq!(integer_variable(&scenario, "depth").await, 1, "{variant}");

        assert_eq!(
            scenario.step_to_stop(StepKind::Out).await,
            StopReason::Step {
                kind: StepKind::Out
            },
            "{variant}"
        );

        let after = backtrace(&scenario).await;
        assert_eq!(
            function_name(&after[0]),
            Some("frames_recurse"),
            "{variant}"
        );
        assert_eq!(
            after.len(),
            frames.len() - depth_one - 1,
            "{variant}: the selected frame and every frame it called returned"
        );
        assert_eq!(integer_variable(&scenario, "depth").await, 2, "{variant}");

        if variant == "gcc-o0" {
            assert_eq!(
                after[0].source.as_ref().map(|source| source.line.get()),
                Some(frames_line(
                    "int64_t below = frames_recurse(depth - 1, seed);"
                )),
            );
        }

        assert_eq!(
            scenario.snapshot().await.selected_frame,
            Some(StackFrameId::INNERMOST)
        );
        scenario.shutdown().await;
    }

    let mut scenario = stop_in_leaf("gcc-o0").await;
    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "frames_keep", 0)).await;

    assert_eq!(
        scenario.step_to_stop(StepKind::Out).await,
        StopReason::Step {
            kind: StepKind::Out
        }
    );
    assert_eq!(innermost_function(&scenario).await, "frames_recurse");
    assert_eq!(integer_variable(&scenario, "depth").await, 0);
    assert_eq!(
        backtrace(&scenario).await[0]
            .source
            .as_ref()
            .map(|source| source.line.get()),
        Some(frames_line("return frames_keep(seed) + level;"))
    );

    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "main", 0)).await;
    assert_eq!(
        scenario.step_to_stop(StepKind::Out).await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn finish_leaves_an_inline_frame_of_the_innermost_activation() {
    for fixture in ["variables-inline-gcc-o1", "variables-inline-clang-o1"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("inline_target").await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        let frames = backtrace(&scenario).await;
        assert_eq!(
            function_name(&frames[0]),
            Some("inline_target"),
            "{fixture}"
        );
        let caller = level_of(&frames, "inline_caller", 0);
        assert_eq!(
            caller, 1,
            "{fixture}: the caller is the inline frame's activation"
        );
        select(&mut scenario, caller).await;
        assert_eq!(
            integer_variable(&scenario, "caller_local").await,
            8,
            "{fixture}"
        );
        assert!(
            matches!(
                scenario.handle().variable("inline_local").await,
                Err(Error::VariableNotFound(_))
            ),
            "{fixture}: the inline callee's locals are out of the caller's scope"
        );

        assert_eq!(
            scenario.step_to_stop(StepKind::Out).await,
            StopReason::Step {
                kind: StepKind::Out
            },
            "{fixture}"
        );
        assert_eq!(innermost_function(&scenario).await, "main", "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn stepping_from_a_selected_outer_frame_is_explicit() {
    let mut scenario = stop_in_leaf("gcc-o0").await;
    let frames = backtrace(&scenario).await;

    let snapshot = scenario.snapshot().await;
    let (stop, thread) = (
        snapshot.stop_id.expect("stopped"),
        snapshot
            .selected
            .and_then(microscope::ExecutionContext::as_thread)
            .expect("selected thread"),
    );
    for kind in [
        StepKind::Instruction,
        StepKind::IntoSource,
        StepKind::OverSource,
    ] {
        assert!(matches!(
            scenario
                .handle()
                .start_step(
                    stop,
                    thread,
                    frames[2].id,
                    kind,
                    ResumeScope::Thread(thread),
                    ExceptionDisposition::Pass
                )
                .await,
            Err(Error::FrameStepUnsupported(_))
        ));
    }

    assert_eq!(scenario.snapshot().await.stop_id, Some(stop), "nothing ran");

    select(&mut scenario, level_of(&frames, "frames_inlined", 0)).await;
    assert!(matches!(
        scenario.handle().step(StepKind::Out).await,
        Err(Error::FrameStepUnsupported(_))
    ));

    select(&mut scenario, level_of(&frames, "frames_recurse", 2)).await;
    assert_eq!(
        scenario.step_to_stop(StepKind::OverSource).await,
        StopReason::Step {
            kind: StepKind::OverSource
        }
    );

    let after = backtrace(&scenario).await;
    assert_eq!(function_name(&after[0]), Some("frames_leaf"));
    assert_eq!(
        after[0].source.as_ref().map(|source| source.line.get()),
        Some(frames_line("if (frames_crash) {"))
    );
    assert_eq!(after.len(), frames.len());
    scenario.shutdown().await;

    let mut scenario = Scenario::launch("module-frames-gcc-o0");
    scenario.add_breakpoint("module_callback").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "dso_apply", 0)).await;
    assert!(matches!(
        scenario.handle().step(StepKind::Out).await,
        Err(Error::FrameStepUnsupported(_))
    ));
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_caller_frames_local_can_be_watched_until_its_activation_ends() {
    let mut scenario = stop_in_leaf("gcc-o0").await;
    let frames = backtrace(&scenario).await;

    assert!(matches!(
        scenario.handle().variable("below").await,
        Err(Error::VariableNotFound(_))
    ));
    let depth_one = level_of(&frames, "frames_recurse", 1);
    select(&mut scenario, depth_one).await;
    let below = microscope::Expression::parse("below").expect("expression");
    let target = scenario
        .operation(
            "resolve below",
            scenario.handle().resolve_watch_target(&below),
        )
        .await;
    let WatchScope::Frame { activation, .. } = *target.scope() else {
        panic!("a local is frame-scoped: {:?}", target.scope());
    };

    assert!(target.address() < activation);

    select(&mut scenario, level_of(&frames, "frames_recurse", 0)).await;
    let inner = scenario
        .operation(
            "resolve inner below",
            scenario.handle().resolve_watch_target(&below),
        )
        .await;
    let WatchScope::Frame {
        activation: inner_activation,
        ..
    } = *inner.scope()
    else {
        panic!("a local is frame-scoped: {:?}", inner.scope());
    };

    assert!(inner.address() < target.address());
    assert!(inner_activation < activation);
    assert!(target.address() > inner_activation);

    select(&mut scenario, depth_one).await;
    let watchpoint = scenario
        .operation(
            "watch below",
            scenario.handle().watch(&below, WatchAccess::Write),
        )
        .await;
    assert_eq!(watchpoint.address, target.address());

    let reason = scenario.resume_to_stop().await;
    let StopReason::Watchpoint { hits } = &reason else {
        panic!("expected the store to below, got {reason:?}");
    };

    assert_eq!(hits.len(), 1, "{reason:?}");
    assert_eq!(
        hits[0].current.as_deref(),
        Some(&154_i64.to_le_bytes()[..]),
        "{reason:?}"
    );
    assert_eq!(innermost_function(&scenario).await, "frames_recurse");
    assert_eq!(integer_variable(&scenario, "depth").await, 1);

    scenario
        .add_source_breakpoint("frames.c", frames_line("frames_sink = total;"))
        .await;

    let mut events = scenario.handle().subscribe();
    let reason = match scenario.resume_to_stop().await {
        StopReason::WatchpointInvalidated { invalidated } => {
            assert_eq!(invalidated.len(), 1, "{invalidated:?}");
            invalidated[0].reason
        }
        StopReason::Breakpoint { .. } => std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => {
                    invalidated.first().map(|entry| entry.reason)
                }
                _ => None,
            })
            .expect("the stop after depth 1 returned invalidated the watchpoint"),
        other => panic!("expected the watchpoint to end, got {other:?}"),
    };

    assert_eq!(reason, WatchpointInvalidation::ScopeExited);
    assert!(scenario.snapshot().await.watchpoints.is_empty());
    scenario.shutdown().await;
}

#[tokio::test]
async fn shared_library_and_c_library_caller_frames_are_selectable() {
    let mut scenario = Scenario::launch("module-frames-gcc-o0");
    scenario.add_breakpoint("compare_values").await;
    scenario.add_breakpoint("module_callback").await;

    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    let frames = backtrace(&scenario).await;
    let sort = level_of(&frames, "sort_values", 0);
    assert!(sort > 1, "{frames:#?}");
    select(&mut scenario, 1).await;
    assert!(matches!(
        scenario.handle().variables().await,
        Err(Error::VariableContextUnsupported)
    ));
    assert!(matches!(
        scenario.handle().current_location().await,
        Ok(location) if location.image.source.is_none()
    ));

    assert_eq!(integer_variable(&scenario, "frames_sink").await, 0);
    select(&mut scenario, sort).await;
    let values = scenario
        .operation("values", scenario.handle().variable("values"))
        .await;
    let VariableState::Available {
        children: ValueChildren::Available(reference),
        ..
    } = values.state
    else {
        panic!("values is {:?}", values.state);
    };

    let page = scenario
        .operation(
            "values elements",
            scenario
                .handle()
                .value_children(reference, ValueChildQuery::default()),
        )
        .await;
    let mut elements = page
        .children
        .iter()
        .map(|child| match &child.state {
            VariableState::Available { value, .. } => integer(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    elements.sort();
    assert_eq!(
        elements,
        [Some(1), Some(2), Some(3)],
        "qsort permutes in place"
    );

    scenario.remove_all_breakpoints().await;
    scenario.add_breakpoint("module_callback").await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    assert_eq!(integer_variable(&scenario, "value").await, 42);

    let frames = backtrace(&scenario).await;
    let library = level_of(&frames, "dso_apply", 0);
    select(&mut scenario, library).await;
    assert_eq!(integer_variable(&scenario, "value").await, 41);
    assert_eq!(integer_variable(&scenario, "adjusted").await, 42);

    let callback = integer_variable(&scenario, "callback").await;
    let module_callback = scenario
        .operation(
            "module_callback",
            scenario.handle().runtime_address("module_callback"),
        )
        .await;
    assert_eq!(callback, i128::from(module_callback.get()));

    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    assert_eq!(Some(location.module), frames[library].module);
    assert_ne!(location.module, frames[0].module.expect("main module"));

    let source = scenario
        .operation("source", scenario.handle().source_context(0))
        .await;
    assert!(
        source.path.ends_with("module-frames/library.c"),
        "{source:?}"
    );
    assert_eq!(
        source.line.get(),
        fixture_line(
            "tests/fixtures/c/module-frames/library.c",
            "return callback(adjusted) + 1;"
        )
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn revealing_an_inline_frame_without_running_selects_the_innermost_frame() {
    let mut scenario = Scenario::launch("inline-gcc-o2");
    scenario.add_breakpoint("caller").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    let stop = scenario.snapshot().await.stop_id;
    let frames = backtrace(&scenario).await;
    select(&mut scenario, level_of(&frames, "main", 0)).await;

    assert_eq!(
        scenario.step_to_stop(StepKind::IntoSource).await,
        StopReason::Step {
            kind: StepKind::IntoSource
        }
    );

    let snapshot = scenario.snapshot().await;
    assert_ne!(snapshot.stop_id, stop);
    assert_eq!(snapshot.selected_frame, Some(StackFrameId::INNERMOST));

    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    assert_eq!(
        location
            .image
            .function
            .map(|function| function.name.to_string()),
        Some("middle".to_owned())
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn both_threads_of_glibcs_clone_unwind_whole_from_its_system_call() {
    both_threads_of_clone_unwind_whole("threads", "clone3").await;
}

#[tokio::test]
async fn both_threads_of_musls_clone_unwind_whole_from_its_system_call() {
    both_threads_of_clone_unwind_whole("threads-musl", "clone").await;
}

#[tokio::test]
async fn both_threads_of_a_static_musls_clone_unwind_whole_from_its_system_call() {
    both_threads_of_clone_unwind_whole("threads-musl-static", "clone").await;
}

async fn both_threads_of_clone_unwind_whole(fixture: &str, call: &str) {
    use microscope::syscalls::{Abi, SyscallId};
    use microscope::{BreakpointSpec, CatchPhase, InferiorState, StopContext, UnwindTermination};

    let mut scenario = Scenario::launch(fixture);
    let id = SyscallId::named(Abi::X86_64, call).expect("x86-64 names the call");
    let catchpoint = scenario
        .operation(
            "catch the call",
            scenario
                .handle()
                .add_catchpoint([id].into(), CatchPhase::Exit, None),
        )
        .await;
    scenario.add_breakpoint("worker_breakpoint").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Syscall(_)
    ));
    let tail = backtrace(&scenario).await[0]
        .instruction
        .expect("a thread's frame has an instruction");

    let (mut parent, mut child, mut workers) = (0, 0, 0);
    let mut caught = false;
    loop {
        let snapshot = scenario.snapshot().await;
        let InferiorState::Stopped { stop_id, .. } = snapshot.inferior else {
            panic!("not stopped: {:?}", snapshot.inferior);
        };
        for thread in snapshot.threads.iter() {
            let view = scenario.handle().at(StopContext {
                stop: stop_id,
                execution: thread.id.into(),
                frame: StackFrameId::INNERMOST,
            });
            let trace = scenario.operation("backtrace", view.backtrace()).await;
            if function_name(&trace.frames[0]) == Some("worker_breakpoint") {
                assert_eq!(trace.termination, UnwindTermination::Complete, "{trace:#?}");
                assert!(
                    trace
                        .frames
                        .iter()
                        .any(|frame| function_name(frame) == Some("worker")),
                    "{trace:#?}"
                );
                workers += 1;
                continue;
            }
            if trace.frames[0].instruction != Some(tail) {
                continue;
            }
            let registers = scenario.operation("registers", view.registers()).await;
            let rax = registers
                .registers
                .iter()
                .find(|value| &*value.register.name == "rax")
                .and_then(|value| value.bytes.as_deref())
                .and_then(|bytes| bytes.try_into().ok())
                .map(u64::from_le_bytes)
                .expect("rax");

            assert_eq!(trace.termination, UnwindTermination::Complete, "{trace:#?}");
            if rax == 0 {
                assert_eq!(trace.frames.len(), 1, "{trace:#?}");
                child += 1;
            } else {
                assert!(
                    trace
                        .frames
                        .iter()
                        .any(|frame| function_name(frame) == Some("main")),
                    "{trace:#?}"
                );
                parent += 1;
            }
        }
        if child > 0 && workers > 0 {
            break;
        }

        if !caught {
            caught = true;
            scenario
                .operation(
                    "remove the catchpoint",
                    scenario.handle().remove_catchpoint(catchpoint.id),
                )
                .await;
            scenario
                .add_breakpoint_spec(BreakpointSpec::Address(tail))
                .await;
        }
        let reason = scenario.resume_to_stop().await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{reason:?}"
        );
    }
    assert!(parent > 0, "no caller stopped there");
    scenario.shutdown().await;
}
