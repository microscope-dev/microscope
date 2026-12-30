use crate::support;

use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use microscope::profiler::{
    CallNode, CommandIdentity, DEEP_STACK_COPY, Preset, Profile, Query, RecordOptions,
    SMALL_STACK_COPY, SampleSource, SampledStack, StackCopy, StackEnding, StackView, Watch, record,
    record_watched,
};
use support::Scenario;

const VARIANTS: [(&str, bool); 4] = [
    ("gcc-o0", true),
    ("gcc-o2-nofp", false),
    ("clang-o2", true),
    ("clang-o2-nofp", false),
];

const OTHER_VARIANTS: [(&str, [&str; 3]); 5] = [
    ("gcc-mold", ["middle", "outer", "descend"]),
    (
        "cpp-gcc-o2-nofp",
        ["stacks::middle", "stacks::outer", "main"],
    ),
    ("cpp-clang-o0", ["stacks::middle", "stacks::outer", "main"]),
    (
        "rust-o0",
        [
            "profile_stacks::middle",
            "profile_stacks::outer",
            "profile_stacks::main",
        ],
    ),
    (
        "rust-o2-nofp",
        [
            "profile_stacks::middle",
            "profile_stacks::outer",
            "profile_stacks::main",
        ],
    ),
];

fn copy_for(variant: &str) -> StackCopy {
    StackCopy::Bytes(if variant.ends_with("nofp") {
        DEEP_STACK_COPY
    } else {
        SMALL_STACK_COPY
    })
}

fn command(variant: &str, iterations: u64) -> Command {
    let mut command = Command::new(Scenario::fixture(&format!("profile-stacks-{variant}")));
    command
        .arg(iterations.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub fn calls_of(symbol: &str) -> RecordOptions {
    RecordOptions {
        source: SampleSource::Function {
            symbol: symbol.into(),
        },
        function_period: 1,
        off_cpu: false,
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    }
}

#[test]
fn smaller_perf_rings_keep_their_size_and_limit_remedy_in_the_profile() {
    let options = RecordOptions {
        ring_pages: 1024,
        ..RecordOptions::default()
    };
    let profile = record(Command::new("/bin/true"), &options)
        .expect("record")
        .profile;
    let pages: usize = profile.setting("ring pages").unwrap().parse().unwrap();
    assert_eq!(profile.setting("requested ring pages"), Some("1024"));
    if pages < 1024 {
        let warning = profile
            .setting("ring warning")
            .expect("explain smaller rings");
        assert!(
            warning.contains(&format!("to {pages} pages per CPU")),
            "{warning}"
        );
        assert!(
            warning.contains("KiB") && warning.contains("ulimit -l"),
            "{warning}"
        );
        assert!(warning.contains("kernel.perf_event_mlock_kb"), "{warning}");
    } else {
        assert!(profile.setting("ring warning").is_none());
    }
    let read = Profile::from_bytes(&profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    assert_eq!(
        read.setting("ring warning"),
        profile.setting("ring warning")
    );
}

fn expected(stack: &SampledStack) -> Vec<&'static str> {
    let mut expected = vec!["leaf", "middle", "outer"];
    if stack.functions.get(3).map(String::as_str) == Some("worker") {
        expected.extend(["worker", "start_thread", "__GI___clone3"]);
    } else {
        expected.extend(["descend"; 5]);
        expected.extend([
            "main",
            "__libc_start_call_main",
            "__libc_start_main",
            "_start",
        ]);
    }

    expected
}

#[test]
fn a_function_breakpoint_records_its_exact_callers_in_every_build() {
    for (variant, frame_pointers) in VARIANTS {
        for copy in [DEEP_STACK_COPY, 64] {
            let options = RecordOptions {
                stack: StackCopy::Bytes(copy),
                ..calls_of("leaf")
            };

            let recording = record(command(variant, 1), &options).expect("record");
            assert!(recording.status.success());
            let stacks = support::profile::accounted(&recording.profile, 6);
            for stack in &stacks {
                let expected = expected(stack);
                let context = format!("{variant} {copy}: {stack:?}");

                match &stack.ending {
                    StackEnding::Complete => assert_eq!(stack.functions, expected, "{context}"),
                    StackEnding::Truncated(reason) => {
                        assert!(
                            stack.functions.len() <= expected.len()
                                && stack.functions.iter().zip(&expected).all(|(a, b)| a == b),
                            "{context}: not a prefix"
                        );
                        assert!(
                            reason == "stack copy exhausted"
                                || reason == "unwinding could not read the stack",
                            "{context}"
                        );
                    }
                }

                if copy == DEEP_STACK_COPY || frame_pointers {
                    assert_eq!(stack.ending, StackEnding::Complete, "{context}");
                } else if expected.contains(&"main") {
                    assert_ne!(stack.ending, StackEnding::Complete, "{context}");
                }
            }
        }
    }
}

#[test]
fn code_without_call_frame_information_unwinds_by_its_proved_frames() {
    let options = RecordOptions {
        off_cpu: false,
        ..RecordOptions::default()
    };
    let allowed =
        nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).expect("read allowed CPUs");
    let cpu = (0..nix::sched::CpuSet::count())
        .find(|&cpu| allowed.is_set(cpu).unwrap_or(false))
        .expect("an allowed CPU");
    let fixture = command("clang-o2-nocfi", 200_000_000);
    let mut pinned = Command::new("taskset");
    pinned
        .args(["-c", &cpu.to_string()])
        .arg(fixture.get_program())
        .args(fixture.get_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let recording = record(pinned, &options).expect("record");
    assert!(recording.status.success());
    let stacks = recording.profile.stacks();
    assert!(stacks.len() > 100, "{} stacks", stacks.len());
    let complete = || {
        stacks
            .iter()
            .filter(|stack| stack.ending == StackEnding::Complete)
    };
    let deep = complete()
        .filter(|stack| stack.functions.len() >= 6)
        .count();
    let shallow = complete().find(|stack| {
        stack.functions.len() < 6
            && stack
                .functions
                .first()
                .is_some_and(|leaf| leaf.starts_with("profile-stacks-clang-o2-nocfi+"))
    });
    assert!(
        deep * 100 >= stacks.len() * 95 && shallow.is_none(),
        "{deep} of {} stacks complete and deep; shallow in the program: {shallow:?}; first incomplete: {:?}",
        stacks.len(),
        stacks
            .iter()
            .find(|stack| stack.ending != StackEnding::Complete)
    );
}

#[test]
fn auto_mode_copies_a_small_stack_only_where_the_chain_carries_every_stack() {
    for (variant, bytes, why) in [
        (
            "musl",
            SMALL_STACK_COPY,
            "auto: the program keeps the frame-pointer chain where it calls",
        ),
        (
            "musl-nofp",
            DEEP_STACK_COPY,
            "auto: main calls without keeping the frame-pointer chain",
        ),
        (
            "gcc-o0",
            DEEP_STACK_COPY,
            "auto: the program loads libraries, which are known only once it runs",
        ),
    ] {
        let options = RecordOptions {
            stack: StackCopy::Auto,
            ..calls_of("leaf")
        };

        let recording = record(command(variant, 1), &options).expect("record");
        assert!(recording.status.success());
        let profile = &recording.profile;
        assert_eq!(
            profile.setting("stack bytes"),
            Some(bytes.to_string().as_str()),
            "{variant}"
        );
        assert_eq!(profile.setting("stack copy"), Some(why), "{variant}");

        let deep = RecordOptions {
            stack: StackCopy::Bytes(DEEP_STACK_COPY),
            ..options
        };

        let deep = record(command(variant, 1), &deep).expect("record");
        let shapes = |stacks: Vec<SampledStack>| {
            let mut shapes: Vec<_> = stacks
                .into_iter()
                .map(|stack| (stack.functions, stack.ending))
                .collect();
            shapes.sort();
            shapes
        };

        let stacks = shapes(support::profile::accounted(profile, 6));
        let deep_stacks = shapes(support::profile::accounted(&deep.profile, 6));
        if deep.profile.lost_samples() == 0 {
            assert!(
                stacks.iter().all(|shape| deep_stacks.contains(shape)),
                "{variant}: {stacks:#?} beside {deep_stacks:#?}"
            );
            if profile.lost_samples() == 0 {
                assert_eq!(stacks, deep_stacks, "{variant}");
            }
        }

        for (functions, ending) in &stacks {
            assert_eq!(functions[..3], ["leaf", "middle", "outer"], "{variant}");
            assert_eq!(*ending, StackEnding::Complete, "{variant}: {functions:?}");
        }
    }
}

fn fixture_chain(functions: &[String]) -> Option<bool> {
    let ours = ["leaf", "middle", "outer", "descend", "worker", "main"];
    if !ours.contains(&functions.first()?.as_str()) {
        return None;
    }

    let names: Vec<&str> = functions.iter().map(String::as_str).collect();
    let main = [
        "main",
        "__libc_start_call_main",
        "__libc_start_main",
        "_start",
    ];
    let worker = ["worker", "start_thread", "__GI___clone3"];

    if names.first() == Some(&"worker") {
        return Some(worker.starts_with(&names));
    }

    let mut rest = &names[..];
    for prefix in ["leaf", "middle"] {
        if rest.first() == Some(&prefix) {
            rest = &rest[1..];
        }
    }

    if rest.first() == Some(&"outer") {
        rest = &rest[1..];
        if rest.first() == Some(&"worker") {
            return Some(worker.starts_with(rest));
        }

        if !rest.starts_with(&["descend"; 5]) {
            return Some(false);
        }
    }

    let descents = rest.iter().take_while(|name| **name == "descend").count();
    Some(descents <= 5 && main.starts_with(&rest[descents..]))
}

#[test]
fn a_sample_in_the_worker_itself_is_one_of_the_fixtures_chains() {
    let chain = |names: &[&str]| {
        fixture_chain(
            &names
                .iter()
                .map(|&name| name.to_owned())
                .collect::<Vec<_>>(),
        )
    };

    assert_eq!(
        chain(&["worker", "start_thread", "__GI___clone3"]),
        Some(true)
    );
    assert_eq!(
        chain(&[
            "leaf",
            "middle",
            "outer",
            "worker",
            "start_thread",
            "__GI___clone3"
        ]),
        Some(true)
    );

    assert_eq!(
        chain(&["leaf", "worker", "start_thread", "__GI___clone3"]),
        Some(false)
    );
    assert_eq!(chain(&["worker", "main"]), Some(false));
}

#[test]
fn function_breakpoints_name_every_language_and_layout_exactly() {
    for (variant, [middle, outer, main]) in OTHER_VARIANTS {
        let options = RecordOptions {
            stack: copy_for(variant),
            ..calls_of("leaf")
        };
        let recording = record(command(variant, 1), &options).expect("record");
        assert!(recording.status.success());
        let stacks = support::profile::accounted(&recording.profile, 6);
        let mut main_thread = 0;

        for stack in &stacks {
            let context = format!("{variant}: {stack:?}");

            let leaf = stack.functions.iter().position(|name| name == "leaf");
            let own = &stack.functions[leaf.expect(&context)..];
            assert_eq!(own[..3], ["leaf", middle, outer], "{context}");
            main_thread += usize::from(own[3..].iter().any(|name| name == main));
            assert_eq!(stack.ending, StackEnding::Complete, "{context}");
            let outermost = stack.functions.last().map(String::as_str);
            assert!(
                matches!(outermost, Some("_start" | "__GI___clone3")),
                "{context}"
            );
        }

        assert!(
            main_thread <= 3 && stacks.len() - main_thread <= 3,
            "{variant}: {main_thread} of {} calls name {main}",
            stacks.len()
        );
    }
}

fn ending_paths(tree: &[CallNode]) -> Vec<(Vec<&str>, u64)> {
    (0..tree.len())
        .filter(|node| tree[*node].own > 0)
        .map(|node| {
            let mut path = Vec::new();
            let mut at = Some(node);
            while let Some(node) = at {
                path.push(tree[node].name.as_str());
                at = tree[node].parent;
            }

            path.reverse();
            (path, tree[node].own)
        })
        .collect()
}

#[test]
fn an_async_tasks_samples_show_its_own_stack_of_awaits() {
    for variant in ["o0", "o3"] {
        let mut command = Command::new(Scenario::fixture(&format!("tokio-profile-{variant}")));
        command.stdout(Stdio::null());

        let options = RecordOptions {
            ring_pages: 1,
            stack: StackCopy::Bytes(DEEP_STACK_COPY),
            ..calls_of("profile::work")
        };

        let recording = record(command, &options).expect("record");
        assert!(recording.status.success());
        let profile = &recording.profile;

        let recorded = profile.total_weight();
        assert!(recorded > 0, "{variant}");
        assert_eq!(recorded + profile.lost_samples(), 20, "{variant}");

        let logical_tree = profile.call_tree(StackView::Tasks);
        let logical = ending_paths(&logical_tree);
        assert_eq!(logical.len(), 1, "{variant}: {logical:?}");
        let (path, weight) = &logical[0];
        assert_eq!(*weight, recorded);
        let context = format!("{variant}: {path:?}");
        assert!(
            path[0]
                .starts_with("<tokio::runtime::task::harness::Harness<profile::task::{closure#0}"),
            "{context}"
        );

        let work = path[1..].iter().position(|name| *name == "profile::work");
        let (own, inlined) = path[1..].split_at(work.expect(&context));
        assert_eq!(
            own,
            [
                "[task] profile::task",
                "profile::task",
                "profile::outer",
                "profile::inner",
            ],
            "{context}"
        );

        assert!(
            inlined[1..]
                .iter()
                .all(|name| name.starts_with("core::hint::")),
            "{context}"
        );

        let native_tree = profile.call_tree(StackView::Native);
        let native = ending_paths(&native_tree);
        assert!(
            native.iter().all(|(path, _)| path[0] == "__GI___clone3"),
            "{variant}: {native:?}"
        );
    }
}

fn go_command(variant: &str, rounds: u32) -> Command {
    let mut command = Command::new(Scenario::fixture(&format!("profile-go-{variant}")));
    command
        .arg(rounds.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[test]
fn a_goroutines_calls_name_its_exact_stack_in_every_build() {
    for variant in ["o0", "o2"] {
        let options = RecordOptions {
            stack: StackCopy::Bytes(SMALL_STACK_COPY),
            ..calls_of("main.work")
        };

        let recording = record(go_command(variant, 5), &options).expect("record");
        assert!(recording.status.success());
        let profile = &recording.profile;
        let stacks = profile.stacks();

        assert!(!stacks.is_empty(), "{variant}");
        assert_eq!(
            stacks.len() as u64 + profile.lost_samples(),
            20,
            "{variant}: lost {}, counted {}, repeats {}",
            profile.lost_samples(),
            profile.counted(),
            profile.repeats()
        );

        assert_eq!(profile.counted(), 20 + profile.repeats(), "{variant}");

        for stack in &stacks {
            assert_eq!(
                stack.functions,
                [
                    "main.work",
                    "main.outer",
                    "main.worker",
                    "main.main.gowrap1",
                    "runtime.goexit"
                ],
                "{variant}"
            );
            assert_eq!(stack.ending, StackEnding::Complete, "{variant}");
        }
    }
}

#[test]
fn a_stack_on_the_system_stack_goes_on_into_the_goroutine_that_switched() {
    for variant in ["o0", "o2"] {
        let options = calls_of("runtime.stopTheWorldWithSema");
        let recording = record(go_command(variant, 32), &options).expect("record");
        assert!(recording.status.success());
        let mut ours = 0;
        for stack in recording.profile.stacks() {
            let context = format!("{variant}: {stack:?}");
            let names = &stack.functions;
            let switch = names.iter().position(|name| name == "runtime.systemstack");
            let switch = switch.expect(&context);

            if switch + 1 == names.len() {
                assert_eq!(
                    stack.ending,
                    StackEnding::Truncated("frames before a stack switch not captured".into()),
                    "{context}"
                );
                continue;
            }

            let (closure, switcher) = (&names[switch - 1], &names[switch + 1]);
            assert!(
                closure.starts_with(&format!("{switcher}.func")),
                "{context}"
            );
            assert_eq!(stack.ending, StackEnding::Complete, "{context}");
            assert_eq!(
                names.last().map(String::as_str),
                Some("runtime.goexit"),
                "{context}"
            );

            if switcher == "runtime.gcStart" && names.iter().any(|name| name == "main.worker") {
                assert_eq!(
                    names[names.len() - 4..],
                    [
                        "main.outer",
                        "main.worker",
                        "main.main.gowrap1",
                        "runtime.goexit"
                    ],
                    "{context}"
                );
                ours += 1;
            }
        }

        assert!(ours > 0, "{variant}");
    }
}

#[test]
fn a_go_programs_complete_stacks_all_end_where_stacks_begin() {
    let options = RecordOptions::preset(Preset::Maximum);
    let recording = record(go_command("o2", 400), &options).expect("record");
    assert!(recording.status.success());
    let stacks = recording.profile.stacks();
    let in_main = stacks
        .iter()
        .filter(|stack| {
            stack
                .functions
                .first()
                .is_some_and(|function| function.starts_with("main."))
        })
        .collect::<Vec<_>>();
    assert!(
        in_main.len() >= 10,
        "{} of {} in main",
        in_main.len(),
        stacks.len()
    );
    for stack in &in_main {
        assert_eq!(stack.ending, StackEnding::Complete, "{:?}", stack.functions);
    }
    for stack in &stacks {
        if stack.ending == StackEnding::Complete {
            let outermost = stack.functions.last().map(String::as_str);
            assert!(
                matches!(
                    outermost,
                    Some(
                        "runtime.goexit"
                            | "runtime.mstart"
                            | "runtime.rt0_go"
                            | "[kernel, not sampled]"
                    )
                ),
                "{stack:?}"
            );
        }
    }
}

#[test]
fn a_signal_handlers_stack_goes_on_through_what_the_signal_interrupted() {
    for variant in ["gcc-o0", "clang-o2-nofp"] {
        let mut command = Command::new(Scenario::fixture(&format!("profile-signals-{variant}")));
        command.arg("3").stdout(Stdio::null());
        let options = RecordOptions {
            stack: copy_for(variant),
            ..calls_of("on_signal")
        };
        let recording = record(command, &options).expect("record");
        assert!(recording.status.success(), "{variant}");
        let stacks = support::profile::accounted(&recording.profile, 3);
        for stack in &stacks {
            assert_eq!(
                stack.functions,
                [
                    "on_signal",
                    "__restore_rt",
                    "__pthread_kill_implementation",
                    "raise",
                    "interrupted",
                    "main",
                    "__libc_start_call_main",
                    "__libc_start_main",
                    "_start"
                ],
                "{variant}"
            );
            assert_eq!(stack.ending, StackEnding::Complete, "{variant}");
        }
    }
}

#[test]
fn a_signal_handlers_stack_keeps_to_its_frame_limit() {
    let mut command = Command::new(Scenario::fixture("profile-signals-gcc-o0"));
    command.arg("3").stdout(Stdio::null());
    let options = RecordOptions {
        max_frames: 2,
        ..calls_of("on_signal")
    };

    let recording = record(command, &options).expect("record");
    assert!(recording.status.success());
    for stack in &support::profile::accounted(&recording.profile, 3) {
        assert_eq!(stack.functions, ["on_signal", "__restore_rt"]);
    }
}

#[test]
fn a_stack_past_the_kernels_chain_limit_says_so() {
    for (copy, expected) in [
        (
            SMALL_STACK_COPY,
            StackEnding::Truncated("kernel call chain limit".into()),
        ),
        (DEEP_STACK_COPY, StackEnding::Complete),
    ] {
        let options = RecordOptions {
            stack: StackCopy::Bytes(copy),
            ..calls_of("leaf")
        };
        let mut command = Command::new(Scenario::fixture("c-profile-o2"));
        command.arg("deep").stdout(Stdio::null());
        let recording = record(command, &options).expect("record");
        assert!(recording.status.success(), "{}", recording.status);
        for stack in support::profile::accounted(&recording.profile, 1) {
            assert_eq!(stack.ending, expected, "{copy}: {stack:?}");
            assert!(stack.functions.len() >= 127, "{copy}: {stack:?}");
        }
    }
}

#[test]
fn line_tables_only_functions_keep_their_qualified_names() {
    let mut command = Command::new(Scenario::fixture("profile-names-cpp-clang-g1"));
    command.arg("5000000").stdout(Stdio::null());
    let recording = record(command, &RecordOptions::default()).expect("record");
    assert!(recording.status.success(), "{}", recording.status);
    let stacks = recording.profile.stacks();
    let named = |name: &str| {
        stacks
            .iter()
            .filter(|stack| stack.functions.iter().any(|function| function == name))
            .count()
    };

    let spin = named("names::Worker::spin");
    assert!(
        spin * 10 >= stacks.len() * 9,
        "{spin} of {} stacks in names::Worker::spin: {:?}",
        stacks.len(),
        stacks.first()
    );
    assert_eq!(named("spin"), 0);
    assert!(named("next") > 0, "{:?}", stacks.first());
    assert!(recording.profile.has_line_tables_only());

    let mut full = Command::new(Scenario::fixture("profile-inline"));
    full.arg("300").stdout(Stdio::null());
    let recording = record(full, &RecordOptions::default()).expect("record");
    assert!(!recording.profile.has_line_tables_only());
}

#[test]
fn split_dwarf_inlines_are_read_from_the_dwo_file() {
    let scratch = support::ScratchDir::new("profile-split-dwarf-alone");
    microscope::cache::configure(Some(microscope::cache::Setting::Directory(
        scratch.path().join("images"),
    )))
    .expect("an image cache");
    let inlined = |program: &std::path::Path, iterations: u64, options: &RecordOptions| {
        let mut command = Command::new(program);
        command.arg(iterations.to_string()).stdout(Stdio::null());
        let recording = record(command, options).expect("record");
        assert!(recording.status.success(), "{}", recording.status);
        let stacks = recording.profile.stacks();
        let inside = stacks
            .iter()
            .filter(|stack| {
                stack
                    .functions
                    .starts_with(&["step".to_owned(), "scan".to_owned()])
            })
            .count();
        let incomplete: Vec<String> = recording
            .profile
            .settings()
            .into_iter()
            .filter(|(key, _)| key.starts_with("debug information "))
            .map(|(key, value)| format!("{key}: {value}"))
            .collect();
        let context = format!(
            "samples={}, counted={}, lost_samples={}, lost_records={}, stacks={stacks:?}, settings={:?}",
            recording.profile.samples(),
            recording.profile.counted(),
            recording.profile.lost_samples(),
            recording.profile.lost_records(),
            recording.profile.settings(),
        );
        (inside, incomplete, recording.profile, context)
    };

    let program = Scenario::fixture("profile-inline-clang-split");
    let (inside, incomplete, profile, context) = inlined(&program, 20, &RecordOptions::default());
    let total = profile.samples();
    assert!(
        inside > 0 && inside * 2 >= total,
        "{inside} of {total} stacks in step inside scan; {context}"
    );
    assert_eq!(incomplete, Vec::<String>::new(), "{context}");

    let alone = scratch.path().join("profile-inline-clang-split");
    std::fs::copy(&program, &alone).expect("copy the program");
    let (inside, incomplete, profile, context) = inlined(&alone, 1, &calls_of("scan"));
    let kept = support::profile::accounted(&profile, 1);
    assert_eq!(inside, 0, "{context}");
    if !kept.is_empty() {
        assert!(
            matches!(&incomplete[..], [one] if one.contains("profile-inline-clang-split-profile-inline.dwo that was not found")),
            "{context}"
        );
    }
}

#[test]
fn counting_a_function_inlined_everywhere_says_where_it_went() {
    let mut command = Command::new(Scenario::fixture("profile-inline"));
    command.arg("1").stdout(Stdio::null());
    let error = record(command, &calls_of("step")).expect_err("step has no code of its own");
    let message = error.to_string();
    assert!(
        message.contains("'step' has no code of its own: every call of it was inlined"),
        "{message}"
    );
    assert!(message.contains(" into scan"), "{message}");

    let mut command = Command::new(Scenario::fixture("profile-inline"));
    command.arg("1").stdout(Stdio::null());
    let error = record(command, &calls_of("no_such_function")).expect_err("no such function");
    assert_eq!(
        error.to_string(),
        "the program has no function named 'no_such_function'"
    );
}

#[test]
fn a_stack_through_the_vdso_goes_on_to_its_callers() {
    let mut command = Command::new(Scenario::fixture("c-profile-o2"));
    command.args(["vdso", "2000000"]);
    let recording = record(command, &RecordOptions::preset(Preset::Maximum)).expect("record");
    assert!(recording.status.success());
    let stacks = recording.profile.stacks();
    let mut through = 0;

    for stack in &stacks {
        let context = format!("{stack:?}");
        assert_ne!(
            stack.ending,
            StackEnding::Truncated("unmapped return address".into()),
            "{context}"
        );

        assert!(!stack.functions[0].starts_with("[vdso]+"), "{context}");
        let in_vdso = stack.functions[0].starts_with("<unnamed [vdso]+0x")
            || stack.functions[0] == "__vdso_clock_gettime"
            || (stack.functions[0] == "clock_gettime"
                && stack
                    .functions
                    .get(1)
                    .is_some_and(|caller| caller.ends_with("clock_gettime")));
        if in_vdso {
            let main = [
                "read_clock",
                "main",
                "__libc_start_call_main",
                "__libc_start_main",
                "_start",
            ];
            let tail = &stack.functions[stack.functions.len().saturating_sub(main.len())..];
            assert_eq!(tail, main, "{context}");
            assert_eq!(stack.ending, StackEnding::Complete, "{context}");
            through += 1;
        }
    }

    assert!(
        through > 0,
        "{} samples, {} lost",
        stacks.len(),
        recording.profile.lost_samples()
    );
}

struct PerfMap(Option<u32>);

impl Drop for PerfMap {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = std::fs::remove_file(format!("/tmp/perf-{pid}.map"));
        }
    }
}

const PERF_MAP_LEAF_SAMPLES: usize = 32;

#[test]
fn a_stack_through_code_whose_mapping_no_record_reports_goes_on_to_its_callers() {
    let leaf = |stack: &SampledStack| stack.functions.first().is_some_and(|name| name == "spin");
    let mut command = Command::new(Scenario::fixture("c-profile-o0"));
    command
        .arg("moved-jit")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let stop = AtomicBool::new(false);
    let recording = record_watched(
        command,
        &RecordOptions::preset(Preset::Maximum),
        &mut Watch {
            every: Duration::from_millis(50),
            publish: &mut |profile| {
                let spun = profile.stacks().iter().filter(|stack| leaf(stack)).count();
                if spun >= PERF_MAP_LEAF_SAMPLES || std::time::Instant::now() >= deadline {
                    stop.store(true, Ordering::Relaxed);
                }
            },
            stop: &stop,
            save: None,
        },
    )
    .expect("record");
    let stacks = recording.profile.stacks();
    let _map = PerfMap(stacks.first().map(|stack| stack.pid));
    assert_eq!(recording.status.signal(), Some(nix::libc::SIGTERM));
    assert_eq!(
        recording
            .profile
            .setting(&format!("perf map {}", stacks[0].pid)),
        None
    );

    let mut spun = 0;
    for stack in &stacks {
        assert_ne!(
            stack.ending,
            StackEnding::Truncated("unmapped return address".into()),
            "{stack:?}"
        );
        if !leaf(stack) {
            continue;
        }

        spun += 1;
        assert_eq!(
            stack.functions[..3],
            ["spin", "jitted_call", "main"],
            "{stack:?}"
        );
        assert_eq!(stack.ending, StackEnding::Complete, "{stack:?}");
    }

    assert!(
        spun >= PERF_MAP_LEAF_SAMPLES,
        "{spun} of {} samples in spin",
        stacks.len()
    );
}

#[test]
fn clock_samples_are_valid_stacks_and_survive_a_file() {
    let scratch = support::ScratchDir::new("profiler-clock");
    for (variant, frame_pointers) in VARIANTS {
        let mut options = RecordOptions::preset(Preset::Maximum);

        options.stack = StackCopy::Bytes(if frame_pointers { 512 } else { 4096 });
        let recording = record(command(variant, 2_000_000), &options).expect("record");
        assert!(recording.status.success());
        let profile = recording.profile;
        let stacks = profile.stacks();
        let mut ours = 0;

        for stack in &stacks {
            let context = format!("{variant}: {stack:?}");
            if let Some(valid) = fixture_chain(&stack.functions) {
                ours += 1;
                assert!(valid, "{context}");
            }

            if stack.ending == StackEnding::Complete {
                let outermost = stack.functions.last().map(String::as_str);
                assert!(
                    matches!(
                        outermost,
                        Some("_start" | "__GI___clone3" | "[kernel, not sampled]")
                    ),
                    "{context}"
                );
            }
        }

        assert!(
            ours > 0,
            "{variant}: none of {} samples in the fixture, {} lost",
            stacks.len(),
            profile.lost_samples()
        );

        let path = scratch.path().join(format!("{variant}.usprof"));
        profile.write(&path).expect("write");
        let read = microscope::profiler::Profile::read(&path).expect("read");
        assert!(!read.truncated);
        assert_eq!(
            read.profile.samples(),
            profile.samples(),
            "{variant}: sample count survives file round-trip"
        );
        assert_eq!(
            read.profile.lost_samples(),
            profile.lost_samples(),
            "{variant}: lost sample count survives file round-trip"
        );
        assert_eq!(
            read.profile.stacks(),
            stacks,
            "{variant}: every sampled stack survives file round-trip"
        );
        assert_eq!(
            read.profile.truncations(),
            profile.truncations(),
            "{variant}: truncations survive file round-trip"
        );
        let path2 = scratch.path().join(format!("{variant}-again.usprof"));
        read.profile.write(&path2).expect("rewrite");
        let again = microscope::profiler::Profile::read(&path2).expect("reread");
        assert_eq!(
            again.profile, read.profile,
            "{variant}: USCOPEOB v2 round-trip is byte-exact idempotent"
        );
    }
}

#[test]
fn a_functions_samples_land_on_its_lines_and_its_instructions() {
    let scratch = support::ScratchDir::new("annotate");
    let program = scratch.path().join("stacks");
    std::fs::copy(Scenario::fixture("profile-stacks-gcc-o0"), &program).expect("copy");
    let mut command = Command::new(&program);
    command.arg("1").stdout(Stdio::null());
    let recording = record(command, &calls_of("leaf")).expect("record");
    assert!(recording.status.success(), "{}", recording.status);
    let profile = recording.profile;
    let everything = Query::default();

    let expected = support::profile::accounted(&profile, 6).len() as u64;
    assert!(expected > 0, "every call was lost");
    let lines = profile.line_costs(&everything, "leaf").lines;
    assert_eq!(
        lines.iter().map(|line| line.own).sum::<u64>(),
        expected,
        "{lines:?}; stacks={:?}",
        profile.stacks(),
    );
    assert_eq!(
        lines.iter().filter(|line| line.own > 0).count(),
        1,
        "{lines:?}"
    );

    let code = profile
        .disassemble(&everything, "leaf")
        .expect("leaf's code");
    let [leaf] = code.blocks.as_slice() else {
        panic!("one block of leaf: {code:?}");
    };

    assert_eq!(leaf.symbol, "leaf");
    assert_eq!(leaf.instructions[0].own, expected, "{leaf:?}");
    assert!(
        leaf.instructions[1..]
            .iter()
            .all(|instruction| instruction.total == 0)
    );
    assert!(code.unplaced.is_empty());

    let middle = profile
        .disassemble(&everything, "middle")
        .expect("middle's code");

    let calls: Vec<_> = middle.blocks[0]
        .instructions
        .iter()
        .filter(|instruction| instruction.total > 0)
        .collect();
    assert!(
        calls
            .iter()
            .all(|instruction| instruction.text().starts_with("call")
                && instruction.target.as_deref() == Some("leaf")),
        "{calls:?}"
    );
    for call in &calls {
        let kinds: Vec<_> = call
            .tokens
            .iter()
            .filter(|token| token.kind != microscope::InstructionTokenKind::Text)
            .map(|token| token.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                microscope::InstructionTokenKind::Mnemonic,
                microscope::InstructionTokenKind::Address
            ],
            "{call:?}"
        );
    }
    assert_eq!(
        calls
            .iter()
            .map(|instruction| instruction.total)
            .sum::<u64>(),
        expected
    );

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&program)
        .expect("open");
    file.write_all(b"\0").expect("change the program");
    let changed = profile
        .disassemble(&everything, "leaf")
        .expect_err("a changed file");
    assert!(
        changed.contains("has changed since it was recorded"),
        "{changed}"
    );
}

#[test]
fn a_functions_instructions_carry_the_lines_they_were_inlined_through() {
    let mut command = Command::new(Scenario::fixture("profile-inline"));
    command.arg("4").stdout(Stdio::null());
    let recording = record(command, &RecordOptions::preset(Preset::Maximum)).expect("record");
    assert!(recording.status.success(), "{}", recording.status);
    let code = recording
        .profile
        .disassemble(&Query::default(), "scan")
        .expect("scan's code");
    assert_eq!(code.unlined, None);

    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/c/profile-inline.c"
    ))
    .expect("the fixture's source");
    let line_of = |text: &str| {
        u32::try_from(
            1 + source
                .lines()
                .position(|line| line.contains(text))
                .expect(text),
        )
        .expect("a line number")
    };
    let step_line = line_of("return sum * 31 + i * i;");
    let call_line = line_of("sum = step(sum, i);");

    let instructions: Vec<_> = code
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .collect();
    assert!(
        instructions.iter().all(|instruction| instruction
            .lines
            .last()
            .is_some_and(|line| line.function == "scan")),
        "every instruction belongs to scan: {instructions:#?}"
    );
    let inlined: Vec<_> = instructions
        .iter()
        .filter(|instruction| instruction.lines.len() > 1)
        .collect();
    assert!(!inlined.is_empty(), "step is inlined: {instructions:#?}");
    for instruction in &inlined {
        let [step, scan] = instruction.lines.as_slice() else {
            panic!("only step is inlined into scan: {instruction:#?}");
        };
        assert_eq!(
            (step.function.as_str(), scan.function.as_str()),
            ("step", "scan")
        );
        assert_eq!(scan.line, call_line, "{instruction:#?}");
        assert!(
            step.file
                .as_deref()
                .is_some_and(|file| file.ends_with("/profile-inline.c")),
            "{instruction:#?}"
        );
    }
    assert!(
        inlined
            .iter()
            .any(|instruction| instruction.lines[0].line == step_line),
        "{inlined:#?}"
    );

    let own: u64 = instructions
        .iter()
        .filter(|instruction| instruction.lines.iter().any(|line| line.line > 0))
        .map(|instruction| instruction.own)
        .sum();
    assert!(own > 0, "scan ran: {instructions:#?}");
    let costs = code.line_costs();
    assert_eq!(
        costs.iter().map(|line| line.own).sum::<u64>(),
        own,
        "{costs:#?}"
    );

    let total_at = |line: u32| {
        costs
            .iter()
            .find(|cost| cost.line == line)
            .map_or(0, |cost| cost.total)
    };
    let inlined_total: u64 = inlined.iter().map(|instruction| instruction.total).sum();
    assert!(total_at(call_line) >= inlined_total, "{costs:#?}");
    assert!(total_at(call_line) >= total_at(step_line), "{costs:#?}");

    let step = recording
        .profile
        .disassemble(&Query::default(), "step")
        .expect("step's code, inlined into scan");
    assert_eq!(step.inlined_into.as_deref(), Some("scan"));
    assert_eq!(code.inlined_into, None);
    assert_eq!(step.blocks, code.blocks);
}

#[test]
fn a_program_that_cannot_start_fails_the_recording() {
    let missing = Command::new("/nonexistent/program");
    let error = record(missing, &RecordOptions::default()).expect_err("no program");
    assert!(
        matches!(&error, microscope::profiler::RecordError::Start(error) if error.kind() == std::io::ErrorKind::NotFound),
        "{error:?}"
    );
}

#[test]
fn a_forked_child_is_sampled_through_the_mappings_it_inherits() {
    let options = calls_of("shared_work");
    let mut command = Command::new(Scenario::fixture("fork"));
    command.stdout(Stdio::null());
    let recording = record(command, &options).expect("record");
    assert!(recording.status.success());
    let stacks = recording.profile.stacks();
    let pids: std::collections::BTreeSet<u32> = stacks.iter().map(|stack| stack.pid).collect();
    assert_eq!(pids.len(), 2, "the parent and its child: {stacks:?}");

    for stack in &stacks {
        assert_eq!(
            stack.functions,
            [
                "shared_work",
                "main",
                "__libc_start_call_main",
                "__libc_start_main",
                "_start"
            ],
            "{stack:?}"
        );
        assert_eq!(stack.ending, StackEnding::Complete);
    }

    let profile = Profile::from_bytes(&recording.profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    for pid in pids {
        let threads = profile.threads();
        let threads: Vec<_> = threads.iter().filter(|thread| thread.pid == pid).collect();
        let names: Vec<_> = threads.iter().map(|thread| thread.name.clone()).collect();
        assert_eq!(names, [Some("fork".to_owned())], "process {pid}");
        let process = threads[0].process;
        match profile.command_identity(process).expect("command identity") {
            CommandIdentity::Argv(argv) => {
                assert_eq!(profile.command(process), Some(argv));
                assert_eq!(std::path::Path::new(argv).file_name().unwrap(), "fork");
            }
            CommandIdentity::Comm(comm) => {
                assert_eq!(profile.command(process), None);
                assert_eq!(comm, "fork");
            }
        }
    }
}

#[test]
fn a_program_killed_by_a_signal_keeps_its_profile() {
    let options = calls_of("fault");
    let recording =
        record(Command::new(Scenario::fixture("fatal-signal")), &options).expect("record");
    assert_eq!(recording.status.signal(), Some(nix::libc::SIGSEGV));
    for stack in support::profile::accounted(&recording.profile, 1) {
        assert_eq!(stack.functions[..2], ["fault", "main"]);
    }
}

#[test]
fn symbols_left_for_later_come_from_a_debug_file_with_the_build_id() {
    let scratch = support::ScratchDir::new("profiler-symbols-later");
    let program = scratch.path().join("basic");
    std::fs::copy(Scenario::fixture("split/basic-build-id.full"), &program)
        .expect("copy the program");
    let options = RecordOptions {
        symbols_later: true,
        ..calls_of("breakpoint_target")
    };

    let mut command = Command::new(&program);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    let mut profile = record(command, &options).expect("record").profile;
    std::fs::remove_file(&program).expect("delete the program");
    let named = |profile: &Profile| {
        profile
            .stacks()
            .into_iter()
            .map(|stack| stack.functions.into_iter().take(2).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };

    assert!(profile.symbols_later());
    assert!(
        named(&profile).iter().flatten().all(|name| name != "main"),
        "{:?}",
        named(&profile)
    );

    let basic = |found: &[microscope::profiler::ModuleSymbols]| {
        found
            .iter()
            .find(|module| module.module.ends_with("/basic"))
            .cloned()
            .expect("the program's module")
    };

    let found = profile.symbolize(&microscope::DebugFileOptions::default());
    assert_eq!(
        basic(&found).source,
        Err("its file is gone, and no debug directory or server has its build id".to_owned())
    );

    let root = Scenario::fixture("split/debug-root");
    let found = profile.symbolize(&microscope::DebugFileOptions {
        directories: vec![root.clone()],
        ..microscope::DebugFileOptions::default()
    });

    let module = basic(&found);
    assert!(
        module
            .source
            .as_ref()
            .is_ok_and(|file| file.starts_with(&root)),
        "{module:?}"
    );

    assert_eq!(module.frames, 4, "{module:?}");
    assert_eq!(
        named(&profile),
        vec![vec!["breakpoint_target".to_owned(), "main".to_owned()]; 2]
    );

    assert!(!profile.symbols_later());
}

#[test]
fn the_recorded_command_keeps_each_argument_whole() {
    let mut fixture = command("gcc-o0", 1);
    fixture.args(["two words", "", "--last"]);
    let recording = record(fixture, &RecordOptions::default()).expect("record");
    assert!(recording.status.success());

    let profile = Profile::from_bytes(&recording.profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    let command = profile.inspect().command.expect("the command");
    let program = Scenario::fixture("profile-stacks-gcc-o0");
    let program = program.to_str().unwrap();
    assert_eq!(
        command.arguments,
        Some(vec![
            program.to_owned(),
            "1".to_owned(),
            "two words".to_owned(),
            String::new(),
            "--last".to_owned(),
        ])
    );
    assert_eq!(command.text, format!("{program} 1 two words  --last"));
}

#[test]
fn rusts_small_std_functions_count_for_their_caller() {
    let command = Command::new(Scenario::fixture("wrapped-rust"));
    let options = RecordOptions {
        off_cpu: false,
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    };
    let recording = record(command, &options).expect("record");
    assert!(recording.status.success(), "{}", recording.status);

    let user_own = |view: StackView| {
        let top = recording.profile.top(view);
        let all: u64 = top
            .iter()
            .filter(|cost| cost.name != "[kernel, not sampled]")
            .map(|cost| cost.own)
            .sum();
        let mixed = top
            .iter()
            .find(|cost| cost.name == "wrapped::mixed")
            .map_or(0, |cost| cost.own);
        (top, mixed, all)
    };

    // Without wrapper folding, most sampled user time sits in the inlined
    // std/core helpers (`<u64>::*`, `core::intrinsics::*`), not `wrapped::mixed`.
    let (native_top, native_mixed, native_all) = user_own(StackView::Native);
    assert!(
        native_all > 0,
        "{:?}",
        &native_top[..native_top.len().min(5)]
    );
    assert!(
        native_mixed * 2 < native_all,
        "expected native own time in std wrappers, not wrapped::mixed ({native_mixed} of {native_all}): {:?}",
        &native_top[..native_top.len().min(5)]
    );

    // With wrapper folding (`StackView::Code`), those helpers roll up into
    // `wrapped::mixed`.
    let (code_top, code_mixed, code_all) = user_own(StackView::Code);
    assert_eq!(
        code_top[0].name,
        "wrapped::mixed",
        "{:?}",
        &code_top[..code_top.len().min(5)]
    );
    assert!(
        code_mixed * 10 >= code_all * 9,
        "{code_mixed} of {code_all}: {:?}",
        &code_top[..code_top.len().min(5)]
    );
}
