mod spans_and_calls;

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::capture::Capture;
use crate::capture::builder::{CaptureBuilder, InterpretedPlace, LineInput};
use crate::capture::fixture::CaptureFixture;
use crate::capture::records::{FrameKind, NONE, Truncation};
use crate::model::{Pid, Tid};

const FUNCTIONS: [&str; 5] = ["a", "b", "c", "d", "e"];

const UNNAMED: u32 = 3;

fn task_row(choice: u32) -> u32 {
    if choice == UNNAMED { NONE } else { choice }
}

fn group_name(choice: u32) -> String {
    match choice {
        UNNAMED => "[no task known]".to_owned(),
        1 => "goroutine 2 {phase=spin}".to_owned(),
        _ => format!("goroutine {}", choice + 1),
    }
}

fn capture(
    stacks: &[(Vec<usize>, bool)],
    samples: &[(u32, i64, u64, usize, u32)],
    waits: &[(i64, u64, usize, u32)],
) -> Capture {
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", None, [0; 16], 0);
    let at = |function, number| LineInput {
        line: number,
        ..line(function)
    };

    let mut frames = Vec::new();
    for (index, name) in (0..).zip(FUNCTIONS) {
        let frame = builder.frame(FrameKind::Native, module, 0x10 * u64::from(index), 0);
        builder.symbolize(frame, module, &[at(name, index + 1)]);
        frames.push(frame);
    }

    frames.push(builder.frame(FrameKind::Native, module, 0x500, 0));
    for (address, lines) in [
        (0x600, [at("b", 7), at("a", 8)]),
        (0x700, [at("a", 1), at("c", 9)]),
    ] {
        let frame = builder.frame(FrameKind::Native, module, address, 0);
        builder.symbolize(frame, module, &lines);
        frames.push(frame);
    }

    let remade = builder.module("/bin/app", None, [1; 16], 0);
    let other = builder.module("/lib/libz.so", None, [2; 16], 0);
    for (module, address) in [(remade, 0x800), (other, 0x10)] {
        let frame = builder.frame(FrameKind::Native, module, address, 0);
        builder.symbolize(frame, module, &[at("a", 1)]);
        frames.push(frame);
    }

    let truncation = builder.truncation(Truncation::FramePointerNotKept, NONE);
    let stacks: Vec<u32> = stacks
        .iter()
        .map(|(choices, truncated)| {
            let mut stack: Vec<u32> = choices.iter().map(|choice| frames[*choice]).collect();
            if *truncated {
                stack.push(truncation);
            }

            builder.stack(&stack)
        })
        .collect();

    let threads = [
        builder.thread(Pid::new(1), Tid::new(1), 0),
        builder.thread(Pid::new(1), Tid::new(2), 0),
        builder.thread(Pid::new(1), Tid::new(3), 0),
    ];

    let tasks: Vec<u32> = (1..=3)
        .map(|number| builder.task("goroutine", number, 0))
        .collect();
    builder.describe_task(tasks[1], NONE, Some("phase=spin"));

    for &(thread, time, weight, stack, task) in samples {
        builder.sample(
            threads[thread as usize],
            time,
            weight,
            stacks[stack],
            task_row(task),
        );
    }

    for &(time, weight, stack, task) in waits {
        builder.task_wait(task_row(task), time, weight, stacks[stack], "chan receive");
    }

    builder.finish()
}

fn line(function: &str) -> LineInput<'_> {
    LineInput {
        function,
        file: Some("app.c"),
        line: 1,
        column: 0,
        declared: None,
        role: 0,
    }
}

#[derive(Debug, Clone)]
enum Named {
    Focus(String),
    Merge(String),
    Drop(String),
    Collapse(String),
    Cycles,
}

fn loop_erased(path: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for step in path {
        match kept.iter().position(|earlier| earlier == step) {
            Some(at) => kept.truncate(at + 1),
            None => kept.push(step.clone()),
        }
    }

    kept
}

fn shown(keys: &Keys<'_>, key: u32) -> String {
    format!(
        "{} [{}]",
        keys.name(key),
        keys.module(key).unwrap_or_default()
    )
}

fn naive_frame(capture: &Capture, frame: u32, granularity: Granularity) -> Vec<String> {
    let record = capture.frames.row(frame as usize);
    if record.kind == FrameKind::Truncated as u8 {
        return vec!["[frame pointer not kept] []".to_owned()];
    }

    let module = |module: u32| {
        let path = capture.string(capture.modules.path[module as usize]);
        path.rsplit('/').next().unwrap_or(path)
    };

    let lines = capture.frame_lines(frame);
    let lines = match granularity {
        Granularity::Address => lines.slice(0..0),
        Granularity::PhysicalFunction => lines.slice(lines.len().saturating_sub(1)..lines.len()),
        Granularity::Function | Granularity::Line => lines,
    };

    if lines.is_empty() {
        let module = module(record.module);
        return vec![format!("{module}+{:#x} [{module}]", record.address)];
    }

    lines
        .iter()
        .map(|line| {
            let function = capture.functions.row(line.function as usize);
            let name = capture.string(function.name);
            let module = module(function.module);
            if granularity == Granularity::Line {
                let file = capture.string(line.file);
                format!("{name} {file}:{} [{module}]", line.number)
            } else {
                format!("{name} [{module}]")
            }
        })
        .collect()
}

fn naive_path(
    capture: &Capture,
    (stack, granularity): (u32, Granularity),
    invert: bool,
    transforms: &[Named],
) -> Option<Vec<String>> {
    let mut path: Vec<String> = capture
        .stack_frames(stack)
        .flat_map(|frame| naive_frame(capture, frame, granularity))
        .collect();

    if !invert {
        path.reverse();
    }

    for transform in transforms {
        match transform {
            Named::Focus(name) => {
                let first = path.iter().position(|step| step == name)?;
                path = path.split_off(first);
            }
            Named::Merge(name) => path.retain(|step| step != name),
            Named::Drop(name) => {
                if path.iter().any(|step| step == name) {
                    return None;
                }
            }
            Named::Collapse(name) => {
                let mut collapsed: Vec<String> = Vec::new();
                for step in path {
                    if !(step == *name && collapsed.last() == Some(&step)) {
                        collapsed.push(step);
                    }
                }

                path = collapsed;
            }
            Named::Cycles if invert => {
                path.reverse();
                path = loop_erased(&path);
                path.reverse();
            }
            Named::Cycles => path = loop_erased(&path),
        }
    }

    Some(path)
}

fn key_named(keys: &Keys<'_>, name: &str) -> Option<u32> {
    (0..index(keys.count())).find(|key| keys.name(*key) == name)
}

type Stacks = Vec<(Vec<usize>, bool)>;
type Samples = Vec<(u32, i64, u64, usize, u32)>;
type Waits = Vec<(i64, u64, usize, u32)>;

type Selection = (
    (
        Option<(i64, i64)>,
        Option<Vec<u32>>,
        Vec<(u8, prop::sample::Index)>,
        bool,
    ),
    (bool, Option<Vec<u32>>, bool),
    Granularity,
);

const FRAMES: usize = 10;

fn strategy() -> impl Strategy<Value = (Stacks, (Samples, Waits), Selection)> {
    let stacks = prop::collection::vec(
        (prop::collection::vec(0..FRAMES, 1..7), any::<bool>()),
        1..6,
    );
    stacks.prop_flat_map(|stacks| {
        let count = stacks.len();
        let samples = prop::collection::vec(
            (0..3_u32, 0..100_i64, 1..5_u64, 0..count, 0..=UNNAMED),
            0..40,
        );
        let waits = prop::collection::vec((0..100_i64, 1..5_u64, 0..count, 0..UNNAMED), 0..10);
        let range = prop::option::of((0..100_i64, 1..=100_i64))
            .prop_map(|range| range.map(|(start, length)| (start, start + length)));
        let threads = prop::option::of(prop::collection::vec(0..3_u32, 0..3));
        let transforms = prop::collection::vec((0..5_u8, any::<prop::sample::Index>()), 0..3);
        let tasks = prop::option::of(prop::collection::vec(0..=UNNAMED, 0..3));
        let granularity = prop::sample::select(vec![
            Granularity::Function,
            Granularity::PhysicalFunction,
            Granularity::Line,
            Granularity::Address,
        ]);
        (
            Just(stacks),
            (samples, waits),
            (
                (range, threads, transforms, any::<bool>()),
                (any::<bool>(), tasks, any::<bool>()),
                granularity,
            ),
        )
    })
}

fn selected(
    capture: &Capture,
    range: Option<(i64, i64)>,
    threads: Option<&Vec<u32>>,
    (waits, tasks): (bool, Option<&Vec<u32>>),
) -> Vec<(u32, u32, u64)> {
    let in_range = |time: i64| range.is_none_or(|(start, end)| start <= time && time < end);
    let task_kept =
        |task: u32| tasks.is_none_or(|tasks| tasks.iter().any(|choice| task_row(*choice) == task));
    let mut chosen = Vec::new();

    if waits {
        for wait in &capture.task_waits {
            if in_range(wait.time) && task_kept(wait.task) {
                chosen.push((wait.task, wait.stack, wait.weight));
            }
        }

        return chosen;
    }

    for range_row in &capture.sample_ranges {
        if threads.is_some_and(|threads| !threads.contains(&range_row.thread)) {
            continue;
        }

        for sample in capture.thread_samples(range_row) {
            if in_range(sample.time) && task_kept(sample.task) {
                chosen.push((sample.task, sample.stack, sample.weight));
            }
        }
    }

    chosen
}

proptest! {
    /// The engine agrees with a naive oracle that follows each sample
    /// alone: the same weight reaches every path of the tree and every
    /// key, under any selection and transforms of the keys the capture
    /// has, at any granularity, inverted or not.
    #[test]
    fn aggregation_agrees_with_a_sample_by_sample_oracle(
        (stacks, (samples, waits), ((range, threads, transforms, invert), (of_waits, tasks, by_task), granularity)) in strategy()
    ) {
        let capture = capture(&stacks, &samples, &waits);
        prop_assert_eq!(capture.validate(), Ok(()));
        let keys = Keys::new(&capture, granularity);

        let mut shown_keys: BTreeMap<String, u32> = BTreeMap::new();
        for frame in 0..index(capture.frames.len()) {
            for &key in keys.frame(frame) {
                let earlier = shown_keys.insert(shown(&keys, key), key);
                prop_assert!(earlier.is_none_or(|earlier| earlier == key), "{} is two keys", shown(&keys, key));
            }
        }

        let shown_keys: Vec<(String, u32)> = shown_keys.into_iter().collect();
        let mut query = Query {
            source: if of_waits { Source::Waits } else { Source::Samples },
            range,
            threads: threads.clone(),
            tasks: tasks.as_ref().map(|tasks| tasks.iter().map(|choice| task_row(*choice)).collect()),
            invert,
            by_task,
            ..Query::default()
        };

        let mut naive_transforms = Vec::new();

        for (kind, chosen) in &transforms {
            let (name, key) = chosen.get(&shown_keys).clone();
            let (named, transform) = match kind {
                0 => (Named::Focus(name), Transform::Focus(vec![key])),
                1 => (Named::Merge(name), Transform::Merge(key)),
                2 => (Named::Drop(name), Transform::Drop(key)),
                3 => (Named::Collapse(name), Transform::CollapseRecursion(vec![key])),
                _ => (Named::Cycles, Transform::CollapseCycles),
            };
            naive_transforms.push(named);
            query.transforms.push(transform);
        }

        let mut expected_totals: BTreeMap<Vec<String>, u64> = BTreeMap::new();
        let mut expected_functions: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut expected_weight = 0;

        for (task, stack, weight) in selected(&capture, range, threads.as_ref(), (of_waits, tasks.as_ref())) {
            let Some(mut path) = naive_path(&capture, (stack, granularity), invert, &naive_transforms) else {
                continue;
            };

            if by_task {
                let choice = if task == NONE { UNNAMED } else { task };
                let group = format!("{} []", group_name(choice));
                if invert {
                    path.push(group);
                } else {
                    path.insert(0, group);
                }
            }

            expected_weight += weight;
            for depth in 1..=path.len() {
                *expected_totals.entry(path[..depth].to_vec()).or_default() += weight;
            }

            let innermost = if invert { path.first() } else { path.last() };
            if let Some(innermost) = innermost {
                expected_functions.entry(innermost.clone()).or_default().0 += weight;
            }

            let mut seen: Vec<&String> = Vec::new();
            for step in &path {
                if !seen.contains(&step) {
                    seen.push(step);
                    expected_functions.entry(step.clone()).or_default().1 += weight;
                }
            }
        }

        let tree = aggregate(&capture, &keys, &query);
        prop_assert_eq!(tree.weight, expected_weight);
        let mut totals: BTreeMap<Vec<String>, u64> = BTreeMap::new();

        for node in 0..tree.len() {
            let mut path = Vec::new();
            let mut at = index(node);
            while at != NONE {
                path.push(shown(&keys, tree.key[at as usize]));
                at = tree.parent[at as usize];
            }

            path.reverse();
            let earlier = totals.insert(path.clone(), tree.total[node]);
            prop_assert!(earlier.is_none(), "{:?} is two nodes", path);

            let end = tree.end[node] as usize;
            prop_assert!(end > node && end <= tree.len());
            prop_assert!((node + 1..end).all(|inner| tree.depth[inner] > tree.depth[node]));
            prop_assert!(end == tree.len() || tree.depth[end] <= tree.depth[node]);
        }

        prop_assert_eq!(totals, expected_totals);

        let costs = functions(&capture, &keys, &query);
        prop_assert_eq!(costs.weight, expected_weight);
        let costs: BTreeMap<String, (u64, u64)> = costs
            .rows
            .into_iter()
            .map(|cost| (shown(&keys, cost.key), (cost.own, cost.total)))
            .collect();
        let expected_functions: BTreeMap<String, (u64, u64)> = expected_functions
            .into_iter()
            .filter(|(_, (_, total))| *total > 0)
            .collect();
        prop_assert_eq!(costs, expected_functions);
    }
}

#[test]
fn density_buckets_kept_samples_by_lane_and_time() {
    let capture = capture(
        &[(vec![0], false), (vec![1], false)],
        &[
            (0, 0, 1, 0, 0),
            (0, 9, 2, 0, UNNAMED),
            (1, 5, 4, 1, 0),
            (1, 10, 8, 1, 0),
        ],
        &[(3, 7, 0, 1)],
    );
    let keys = Keys::new(&capture, Granularity::Function);
    let all = Query {
        range: Some((0, 10)),
        ..Query::default()
    };

    assert_eq!(
        density(&capture, &keys, &all, 2, Lanes::Threads),
        [(0, vec![1, 2]), (1, vec![0, 4])]
    );
    assert_eq!(
        density(&capture, &keys, &all, 2, Lanes::Tasks),
        [(0, vec![1, 4]), (NONE, vec![0, 2])]
    );
    let waits = Query {
        source: Source::Waits,
        ..all.clone()
    };

    assert_eq!(
        density(&capture, &keys, &waits, 2, Lanes::Threads),
        [(1, vec![7, 0])]
    );
    let without_b = Query {
        transforms: vec![Transform::Drop(key_named(&keys, "b").expect("b"))],
        ..all
    };

    assert_eq!(
        density(&capture, &keys, &without_b, 2, Lanes::Threads),
        [(0, vec![1, 2])]
    );
}

#[test]
fn off_cpu_time_falls_in_each_slice_it_overlaps() {
    let mut builder = CaptureBuilder::new();
    let (a, b) = (
        builder.thread(Pid::new(1), Tid::new(1), 0),
        builder.thread(Pid::new(1), Tid::new(2), 0),
    );
    builder.off_cpu(a, 5, 20, false, 0);
    builder.off_cpu(a, 30, 4, true, 0);
    builder.off_cpu(a, 45, 10, false, 0);
    builder.off_cpu(b, -5, 100, false, 0);

    let capture = builder.finish();
    let query = Query {
        range: Some((0, 40)),
        ..Query::default()
    };

    assert_eq!(
        off_cpu(&capture, &query, 4),
        [
            OffCpuLane {
                thread: a,
                blocked: vec![5, 10, 5, 0],
                preempted: vec![0, 0, 0, 4],
            },
            OffCpuLane {
                thread: b,
                blocked: vec![10; 4],
                preempted: vec![0; 4],
            },
        ]
    );

    let uneven = Query {
        range: Some((0, 10)),
        threads: Some(vec![b]),
        ..Query::default()
    };

    let lanes = off_cpu(&capture, &uneven, 3);
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].blocked.iter().sum::<u64>(), 10, "{lanes:?}");
}

#[test]
fn off_cpu_merges_duplicate_ranges_for_the_same_thread() {
    let mut builder = CaptureBuilder::new();
    let t = builder.thread(Pid::new(1), Tid::new(1), 0);
    builder.off_cpu(t, 0, 10, false, 0);
    builder.off_cpu(t, 20, 10, true, 0);
    let mut capture = builder.finish();
    assert_eq!(capture.off_cpu_ranges.len(), 1);
    assert_eq!(capture.off_cpu.len(), 2);
    capture.off_cpu_ranges = [
        crate::capture::records::ThreadRange {
            thread: t,
            start: 0,
            count: 1,
        },
        crate::capture::records::ThreadRange {
            thread: t,
            start: 1,
            count: 1,
        },
    ]
    .into_iter()
    .collect();

    let query = Query {
        range: Some((0, 40)),
        ..Query::default()
    };
    let lanes = off_cpu(&capture, &query, 4);
    assert_eq!(
        lanes,
        [OffCpuLane {
            thread: t,
            blocked: vec![10, 0, 0, 0],
            preempted: vec![0, 0, 10, 0],
        }]
    );
}

#[test]
fn the_analysis_stays_pure() {
    const FORBIDDEN: [&str; 11] = [
        "crate::backend",
        "crate::debug_info",
        "crate::profiler",
        "crate::sim",
        "nix::",
        "tokio",
        "std::fs",
        "std::env",
        "std::process",
        "std::thread",
        "std::time",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/analysis");
    let mut checked = 0;

    for entry in std::fs::read_dir(&root).expect("read the analysis's sources") {
        let path = entry.expect("a directory entry").path();
        if path
            .file_name()
            .is_some_and(|name| name == "tests" || name == "tests.rs")
            || path.is_dir()
        {
            continue;
        }

        let source = std::fs::read_to_string(&path).expect("read a source file");
        let source = source.split("#[cfg(test)]").next().unwrap_or_default();

        for forbidden in FORBIDDEN {
            assert!(
                !source.contains(forbidden),
                "{} uses `{forbidden}`",
                path.display()
            );
        }

        checked += 1;
    }

    assert!(checked >= 3, "the analysis's sources were found");
}

fn ending_paths(tree: &CallTree, keys: &Keys<'_>) -> BTreeMap<Vec<String>, u64> {
    (0..tree.len())
        .filter(|node| tree.own[*node] > 0)
        .map(|node| {
            let mut path = Vec::new();
            let mut at = index(node);
            while at != NONE {
                path.push(keys.name(tree.key[at as usize]));
                at = tree.parent[at as usize];
            }

            path.reverse();
            (path, tree.own[node])
        })
        .collect()
}

#[test]
fn a_logical_stack_is_a_tasks_own_under_its_dispatch() {
    use crate::CodeRole::{Dispatch, Library, Ordinary, Outermost, RuntimeInternal, Wrapper};
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/server", None, [0; 16], 0);
    let mut frame = |name: &str, role: crate::CodeRole| {
        let address = 0x100 * (builder.frames().len() as u64 + 1);
        let frame = builder.frame(FrameKind::Native, module, address, 0);
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                role: crate::capture::records::role_number(role),
                ..line(name)
            }],
        );
        frame
    };

    let leaf = frame("decode", Ordinary);
    let pinned = frame("<Pin<Box<F>> as Future>::poll", Wrapper);
    let handler = frame("handler::{closure#0}", Ordinary);
    let library = frame("LocalKey::with", Library);
    let core = frame("Core::poll", RuntimeInternal);
    let harness = frame("Harness::poll", Dispatch);
    let run = frame("run_task", RuntimeInternal);
    let start = frame("thread_start", Outermost);
    let park = frame("park", RuntimeInternal);
    let coop = frame("coop::budget", RuntimeInternal);
    let stacks = [
        builder.stack(&[leaf, pinned, handler, library, core, harness, run, start]),
        builder.stack(&[park, run, start]),
        builder.stack(&[coop, harness, run, start]),
    ];

    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    for (time, stack) in stacks.into_iter().enumerate() {
        builder.sample(
            thread,
            i64::try_from(time).expect("a time"),
            1 << time,
            stack,
            NONE,
        );
    }

    let capture = builder.finish();
    let keys = Keys::new(&capture, Granularity::Function);
    let names = |path: &[&str]| {
        path.iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    };

    let logical = aggregate(
        &capture,
        &keys,
        &Query {
            look: Look::Tasks,
            ..Query::default()
        },
    );
    assert_eq!(
        ending_paths(&logical, &keys),
        BTreeMap::from([
            (
                names(&[
                    "Harness::poll",
                    "[task] handler::{closure#0}",
                    "handler::{closure#0}",
                    "decode"
                ]),
                1
            ),
            (names(&["thread_start", "run_task", "park"]), 2),
            (names(&["Harness::poll", "coop::budget"]), 4),
        ])
    );

    let native = aggregate(&capture, &keys, &Query::default());
    assert_eq!(
        ending_paths(&native, &keys)[&names(&[
            "thread_start",
            "run_task",
            "Harness::poll",
            "Core::poll",
            "LocalKey::with",
            "handler::{closure#0}",
            "<Pin<Box<F>> as Future>::poll",
            "decode",
        ])],
        1
    );
}

fn python_capture() -> (Capture, u32, u32) {
    use crate::CodeRole::{Interpreter, Ordinary};
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/python3", None, [0; 16], 0);
    let mut native = |name: &str, role: crate::CodeRole| {
        let address = 0x100 * (builder.frames().len() as u64 + 1);
        let frame = builder.frame(FrameKind::Native, module, address, 0);
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                role: crate::capture::records::role_number(role),
                ..line(name)
            }],
        );
        frame
    };

    let decode = native("decode", Ordinary);
    let call = native("cfunction_vectorcall_O", Interpreter);
    let evaluate = native("_PyEval_EvalFrameDefault", Interpreter);
    let vectorcall = native("PyObject_Vectorcall", Interpreter);
    let run = native("Py_RunMain", Interpreter);
    let main = native("main", Ordinary);
    let start = native("start_thread", Ordinary);
    let work = native("work", Ordinary);

    let mut python = |function: &str, line: u32, declared: u32| {
        builder.interpreted(&InterpretedPlace {
            function,
            file: Some("/srv/server.py"),
            line,
            declared: Some(("/srv/server.py", declared)),
        })
    };

    let handle = python("Server.handle", 12, 10);
    let serve = python("serve", 30, 28);
    let module_code = python("<module>", 40, 1);
    let mixed = builder.stack(&[
        decode,
        call,
        handle,
        serve,
        evaluate,
        vectorcall,
        module_code,
        evaluate,
        run,
        main,
    ]);
    let plain = builder.stack(&[work, start]);
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    builder.sample(thread, 0, 1, mixed, NONE);
    builder.sample(thread, 1, 2, plain, NONE);

    (builder.finish(), handle, decode)
}

#[test]
fn python_mixed_and_native_looks_of_one_stack() {
    let (capture, handle, decode) = python_capture();
    let names = |path: &[&str]| {
        path.iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    };

    let keys = Keys::new(&capture, Granularity::Function);
    let look = |look: Look| {
        let query = Query {
            look,
            ..Query::default()
        };
        ending_paths(&aggregate(&capture, &keys, &query), &keys)
    };

    let plain = (names(&["start_thread", "work"]), 2);
    assert_eq!(
        look(Look::Code),
        BTreeMap::from([
            (names(&["<module>", "serve", "Server.handle", "decode"]), 1),
            plain.clone(),
        ])
    );
    assert_eq!(
        look(Look::Tasks),
        BTreeMap::from([
            (
                names(&[
                    "main",
                    "Py_RunMain",
                    "_PyEval_EvalFrameDefault",
                    "<module>",
                    "PyObject_Vectorcall",
                    "_PyEval_EvalFrameDefault",
                    "serve",
                    "Server.handle",
                    "cfunction_vectorcall_O",
                    "decode",
                ]),
                1
            ),
            plain.clone(),
        ])
    );
    assert_eq!(
        look(Look::Native),
        BTreeMap::from([
            (
                names(&[
                    "main",
                    "Py_RunMain",
                    "_PyEval_EvalFrameDefault",
                    "PyObject_Vectorcall",
                    "_PyEval_EvalFrameDefault",
                    "cfunction_vectorcall_O",
                    "decode",
                ]),
                1
            ),
            plain,
        ])
    );

    let keys = Keys::new(&capture, Granularity::Address);
    let shown: Vec<String> = keys
        .frame(handle)
        .iter()
        .map(|key| keys.name(*key))
        .collect();
    assert_eq!(shown, ["Server.handle server.py:12"]);
    assert!(keys.interpreted(keys.frame(handle)[0]));
    assert!(!keys.interpreted(keys.frame(decode)[0]));
}

type Anonymous<'a> = (Option<&'a str>, Option<(&'a str, u32)>, u64);

fn anonymous(places: &[Anonymous<'_>]) -> (Capture, Vec<u32>) {
    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let frames: Vec<u32> = places
        .iter()
        .map(|&(file, declared, _)| {
            builder.interpreted(&InterpretedPlace {
                function: "",
                file,
                line: file.map_or(0, |_| declared.map_or(1, |(_, line)| line + 3)),
                declared,
            })
        })
        .collect();
    for ((time, &frame), &(.., weight)) in (0..).zip(&frames).zip(places) {
        let stack = builder.stack(&[frame]);
        builder.sample(thread, time, weight, stack, NONE);
    }

    (builder.finish(), frames)
}

#[test]
fn a_function_of_a_remade_module_is_one_key() {
    let mut f = CaptureFixture::empty();
    let thread = f.thread(1, 1, None, 0);
    let mut frame = |path: &str, digest: u8| {
        let module = f.module(path, None, [digest; 16], 0x1000);
        f.frame_in(module, "JS:*lint", None, 0, None)
    };
    let first = frame("[V8 code 0x7f0000000000]", 1);
    let again = frame("[V8 code 0x7f0000000000]", 2);
    let other = frame("[V8 code 0x7e0000000000]", 3);
    for (time, frame) in (0..).zip([first, again, other]) {
        let stack = f.stack(&[frame]);
        f.sample(thread, time, 1, stack);
    }
    let capture = f.finish();
    let keys = Keys::new(&capture, Granularity::Function);
    let key = |frame: u32| keys.frame(frame)[0];

    assert_eq!(key(first), key(again));
    assert_ne!(key(first), key(other));
    assert_eq!(keys.named("JS:*lint").len(), 2);
}

#[test]
fn functions_that_share_a_name_each_have_an_exact_name() {
    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let mut function = |name, file, line| {
        builder.interpreted(&InterpretedPlace {
            function: name,
            file: Some(file),
            line: line + 1,
            declared: Some((file, line)),
        })
    };
    let lint = function("lint", "/app/linter.js", 10);
    let first = function("create", "/app/rules/first.js", 3);
    let second = function("create", "/app/rules/second.js", 7);
    for (time, frame) in (0..).zip([first, second]) {
        let stack = builder.stack(&[frame, lint]);
        builder.sample(thread, time, 1, stack, NONE);
    }
    let capture = builder.finish();
    let keys = Keys::new(&capture, Granularity::Function);
    let key = |frame: u32| keys.frame(frame)[0];

    assert_eq!(keys.named("create").len(), 2);
    assert_eq!(keys.exact_name(key(lint)), "lint");
    for (frame, exact) in [
        (first, "create [/app/rules/first.js:3]"),
        (second, "create [/app/rules/second.js:7]"),
    ] {
        assert_eq!(keys.exact_name(key(frame)), exact);
        assert_eq!(keys.named(exact), [key(frame)], "{exact}");
    }
}

#[test]
fn an_anonymous_function_is_named_for_where_it_is_declared() {
    let linter = Some(("/app/lib/linter.js", 557));
    let loader = "node:internal/modules/cjs/loader";
    let (current, frames) = anonymous(&[
        (Some("/app/lib/linter.js"), linter, 4),
        (Some(loader), Some((loader, 1490)), 1),
        (Some("/app/x.js"), Some(("/app/x.js", 0)), 1),
        (None, None, 1),
        (None, linter, 1),
    ]);
    let keys = Keys::new(&current, Granularity::Function);
    let key = |frame: u32| keys.frame(frame)[0];
    let shown: Vec<String> = frames.iter().map(|&frame| keys.name(key(frame))).collect();
    assert_eq!(
        shown,
        [
            "<anonymous linter.js:557>",
            "<anonymous node:internal/modules/cjs/loader:1490>",
            "<anonymous x.js>",
            "<anonymous>",
            "<anonymous linter.js:557>",
        ]
    );
    assert_eq!(
        key(frames[0]),
        key(frames[4]),
        "compiled code is its function's"
    );
    assert_eq!(keys.named(""), Vec::<u32>::new());
    assert_eq!(keys.named("<anonymous linter.js:557>"), [key(frames[0])]);
    let root = keys.task(key(frames[0])).expect("a task root");
    assert_eq!(keys.name(root), "[task] <anonymous linter.js:557>");

    let lines = Keys::new(&current, Granularity::Line);
    assert_eq!(
        lines.name(lines.frame(frames[0])[0]),
        "<anonymous linter.js:557> linter.js:560"
    );

    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", None, [0; 16], 0);
    let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
    builder.symbolize(frame, module, &[line("")]);
    let native = builder.finish();
    let native_keys = Keys::new(&native, Granularity::Function);
    assert_eq!(native_keys.name(native_keys.frame(frame)[0]), "");

    let (base, _) = anonymous(&[
        (Some("/app/lib/other.js"), Some(("/app/lib/other.js", 7)), 2),
        (Some("/app/lib/linter.js"), linter, 3),
    ]);
    let base_keys = Keys::new(&base, Granularity::Function);
    let everything = Query {
        look: Look::Tasks,
        ..Query::default()
    };
    let mut paired: Vec<(String, u64, u64)> = diff_costs(
        (&keys, &keys.functions(&everything)),
        (&base_keys, &base_keys.functions(&everything)),
    )
    .into_iter()
    .map(|cost| {
        let name = match cost.side {
            Side::Current => keys.name(cost.key),
            Side::Base => base_keys.name(cost.key),
        };
        (name, cost.own, cost.base_own)
    })
    .collect();
    paired.sort();
    let expected = [
        ("<anonymous linter.js:557>", 5, 3),
        ("<anonymous node:internal/modules/cjs/loader:1490>", 1, 0),
        ("<anonymous other.js:7>", 0, 2),
        ("<anonymous x.js>", 1, 0),
        ("<anonymous>", 1, 0),
    ]
    .map(|(name, own, base_own)| (name.to_owned(), own, base_own));
    assert_eq!(paired, expected);
}

fn named_stacks(stacks: &[(&[&str], u64)]) -> Capture {
    let mut f = CaptureFixture::empty();
    let module = f.module("/bin/app", None, [0; 16], 0);
    let thread = f.thread(1, 1, None, 0);
    let mut frames: BTreeMap<String, u32> = BTreeMap::new();
    for (time, &(names, weight)) in (0..).zip(stacks) {
        let innermost_first: Vec<u32> = names
            .iter()
            .rev()
            .map(|name| {
                *frames
                    .entry((*name).to_owned())
                    .or_insert_with(|| f.frame_in(module, name, None, 0, None))
            })
            .collect();
        let stack = f.stack(&innermost_first);
        f.sample(thread, time, weight, stack);
    }

    f.finish()
}

#[test]
fn collapsing_cycles_cuts_each_path_back_to_the_first_call() {
    let capture = named_stacks(&[
        (&["main", "self", "self", "self", "work"], 1),
        (
            &["main", "visit", "children", "visit", "children", "work"],
            2,
        ),
        (&["a", "b", "c", "a", "b", "c", "work"], 4),
        (&["a", "b", "a", "c", "a"], 8),
        (&["main", "visit", "children", "visit"], 16),
    ]);
    let keys = Keys::new(&capture, Granularity::Function);
    let path = |names: &[&str]| {
        names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    };
    let paths = |transforms: Vec<Transform>, invert: bool| {
        let query = Query {
            transforms,
            invert,
            ..Query::default()
        };
        ending_paths(&aggregate(&capture, &keys, &query), &keys)
    };

    assert_eq!(
        paths(vec![Transform::CollapseCycles], false),
        BTreeMap::from([
            (path(&["main", "self", "work"]), 1),
            (path(&["main", "visit", "children", "work"]), 2),
            (path(&["a", "b", "c", "work"]), 4),
            (path(&["a"]), 8),
            (path(&["main", "visit"]), 16),
        ])
    );

    let costs = |transforms: Vec<Transform>| {
        let query = Query {
            transforms,
            ..Query::default()
        };
        functions(&capture, &keys, &query)
            .rows
            .into_iter()
            .map(|cost| (keys.name(cost.key), (cost.own, cost.total)))
            .collect::<BTreeMap<_, _>>()
    };
    let collapsed = costs(vec![Transform::CollapseCycles]);
    let plain = costs(Vec::new());
    assert_eq!(collapsed["main"], (0, 19));
    assert_eq!(collapsed["visit"], (16, 18));
    assert_eq!(collapsed["a"], (8, 12));
    for root in ["main", "a"] {
        assert_eq!(collapsed[root].1, plain[root].1, "{root}");
    }
    assert_eq!((plain["b"].1, collapsed["b"].1), (12, 4));

    assert_eq!(
        paths(vec![Transform::CollapseCycles], true)[&path(&["work", "c", "b", "a"])],
        4
    );

    let self_key = keys.named("self")[0];
    let one = paths(vec![Transform::CollapseRecursion(vec![self_key])], false);
    assert_eq!(one[&path(&["main", "self", "work"])], 1);
    assert_eq!(
        one[&path(&["main", "visit", "children", "visit", "children", "work"])],
        2
    );
}

#[test]
fn a_name_without_its_parameters_finds_the_function() {
    let capture = named_stacks(&[(
        &[
            "main",
            "content::RendererMain(content::MainFunctionParams)",
            "blink::Paint(int) const",
            "blink::Paint(float) const",
            "blink::PaintLayer::Update()",
            "operator()",
        ],
        1,
    )]);
    let keys = Keys::new(&capture, Granularity::Function);
    let name = |key: u32| keys.name(key);

    let renderer = keys.named("content::RendererMain");
    assert_eq!(
        renderer.iter().map(|&key| name(key)).collect::<Vec<_>>(),
        ["content::RendererMain(content::MainFunctionParams)"]
    );
    let mut paints: Vec<String> = keys.named("blink::Paint").into_iter().map(name).collect();
    paints.sort();
    assert_eq!(
        paints,
        ["blink::Paint(float) const", "blink::Paint(int) const"]
    );

    assert_eq!(keys.named("operator()").len(), 1);
    assert!(keys.named("blink::PaintLayer").is_empty());
    assert!(keys.named("content::Renderer").is_empty());

    let similar: Vec<String> = keys
        .similar("paintlayer", 5)
        .into_iter()
        .map(name)
        .collect();
    assert_eq!(similar, ["blink::PaintLayer::Update()"]);
    assert!(keys.similar("nothing like it", 5).is_empty());
}

mod frame_visibility_props {
    use super::*;
    use crate::CodeRole;
    use crate::analysis::{FrameMeta, StackStep, filter_callee_to_caller, filter_stack_frames};
    use crate::capture::records::role_number;

    fn role_strategy() -> impl Strategy<Value = CodeRole> {
        prop_oneof![
            Just(CodeRole::Ordinary),
            Just(CodeRole::Interpreter),
            Just(CodeRole::Dispatch),
            Just(CodeRole::RuntimeInternal),
            Just(CodeRole::Library),
            Just(CodeRole::Wrapper),
        ]
    }

    fn stack_strategy() -> impl Strategy<Value = Vec<(bool, CodeRole)>> {
        prop::collection::vec(
            prop_oneof![
                Just((true, CodeRole::Ordinary)),
                role_strategy().prop_map(|role| (false, role)),
            ],
            1..14,
        )
    }

    proptest! {
        #[test]
        fn filter_stack_frames_invariants_and_capture_parity(
            spec in stack_strategy(),
            look_idx in 0_usize..3,
        ) {
            let look = [Look::Code, Look::Tasks, Look::Native][look_idx];
            let indices: Vec<usize> = (0..spec.len()).collect();
            let meta = |i: usize| FrameMeta {
                interpreted: spec[i].0,
                role: spec[i].1,
            };

            let filtered = filter_stack_frames(look, &indices, meta);

            // 1. Non-empty input never produces an empty stack.
            prop_assert!(!filtered.is_empty());

            // 2. Idempotence: applying filter_callee_to_caller a second time with the same
            // FrameMeta / task_frame rules yields the exact same stack.
            let mut second: Vec<StackStep<usize>> = filtered.iter().rev().copied().collect();
            filter_callee_to_caller(
                look,
                &mut second,
                |step| match step {
                    StackStep::Frame(i) => meta(i),
                    StackStep::TaskOf(_) => FrameMeta {
                        interpreted: false,
                        role: CodeRole::Ordinary,
                    },
                },
                |step| match step {
                    StackStep::Frame(i) => Some(StackStep::TaskOf(i)),
                    StackStep::TaskOf(_) => None,
                },
            );
            if second.is_empty() {
                second = filtered.iter().rev().copied().collect();
            }
            second.reverse();
            prop_assert_eq!(&second, &filtered);

            // 3. Safety invariant: native-only stacks without async roles stay untouched.
            let has_interp = spec.iter().any(|(i, _)| *i);
            let has_async = spec
                .iter()
                .any(|(_, r)| matches!(r, CodeRole::Dispatch | CodeRole::Wrapper));
            if !has_interp && !has_async {
                let expected: Vec<StackStep<usize>> =
                    indices.iter().copied().map(StackStep::Frame).collect();
                prop_assert_eq!(&filtered, &expected);
            }

            // 4. Under Look::Code with interpreted frames and non-empty result without fallback,
            // no frame precedes the outermost kept interpreted frame unless it is a fallback.
            if look == Look::Code && has_interp && !has_async {
                let first_interp = spec.iter().position(|(i, _)| *i).unwrap();
                let expected: Vec<StackStep<usize>> = (first_interp..spec.len())
                    .filter(|&i| spec[i].1 != CodeRole::Interpreter)
                    .map(StackStep::Frame)
                    .collect();
                if !expected.is_empty() {
                    prop_assert_eq!(&filtered, &expected);
                }
            }

            // 5. Parity with Capture + Keys::new + aggregate() when all frames survive
            // without triggering the empty-stack fallback.
            let has_non_interp = spec.iter().any(|(i, _)| !*i);
            let has_non_wrapper = spec.iter().any(|(_, r)| *r != CodeRole::Wrapper);
            if (look != Look::Native || has_non_interp) && (look == Look::Native || has_non_wrapper) {
                let mut builder = CaptureBuilder::new();
                let module = builder.module("/app/bin", None, [0; 16], 0);
                let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
                let mut frame_ids = Vec::with_capacity(spec.len());
                for (i, &(interpreted, role)) in spec.iter().enumerate() {
                    let name = format!("f{i}");
                    let f = if interpreted {
                        builder.interpreted(&InterpretedPlace {
                            function: &name,
                            file: Some("/app/script.py"),
                            line: u32::try_from(i + 1).unwrap_or(1),
                            declared: None,
                        })
                    } else {
                        let frame = builder.frame(
                            FrameKind::Native,
                            module,
                            (i as u64 + 1) * 0x10,
                            role_number(role),
                        );
                        builder.symbolize(
                            frame,
                            module,
                            &[LineInput {
                                function: &name,
                                file: None,
                                line: 0,
                                column: 0,
                                declared: None,
                                role: role_number(role),
                            }],
                        );
                        frame
                    };
                    frame_ids.push(f);
                }
                // CaptureBuilder::stack takes callee-to-caller (leaf-first).
                let leaf_first: Vec<u32> = frame_ids.into_iter().rev().collect();
                let stack = builder.stack(&leaf_first);
                builder.sample(thread, 100, 1, stack, NONE);
                let capture = builder.finish();
                let keys = Keys::new(&capture, Granularity::Function);
                let tree = aggregate(
                    &capture,
                    &keys,
                    &Query {
                        look,
                        ..Query::default()
                    },
                );
                let capture_paths = ending_paths(&tree, &keys);
                let expected_names: Vec<String> = filtered
                    .iter()
                    .map(|step| match step {
                        StackStep::Frame(i) => format!("f{i}"),
                        StackStep::TaskOf(i) => format!("[task] f{i}"),
                    })
                    .collect();
                if let Some((only_path, _)) = capture_paths.into_iter().next() {
                    prop_assert_eq!(only_path, expected_names);
                }
            }
        }
    }
}
