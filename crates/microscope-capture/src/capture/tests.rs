use super::builder::{InterpretedPlace, LineInput};
use super::*;
use crate::model::{Pid, Tid};

fn sample_capture(offset: i64) -> Capture {
    let mut builder = CaptureBuilder::new();
    builder.setting("start", &offset.to_string());
    builder.setting("end", &(offset + 100).to_string());
    let module = builder.module("/bin/app", Some("abcd"), [7; 16], 4096);
    let main_thread = builder.thread(Pid::new(10), Tid::new(10), offset);
    let worker = builder.thread(Pid::new(10), Tid::new(11), offset + 1);
    builder.thread_name(worker, "worker");
    let main = builder.frame(FrameKind::Native, module, 0x1000, 0);
    let work = builder.frame(FrameKind::Native, module, 0x2000, 0);
    let cut = builder.truncation(Truncation::FramePointerNotKept, module);

    builder.symbolize(
        main,
        module,
        &[LineInput {
            function: "main",
            file: Some("app.c"),
            line: 3,
            column: 1,
            declared: Some(("app.c", 1)),
            role: 0,
        }],
    );

    let handle = builder.interpreted(&InterpretedPlace {
        function: "Server.handle",
        file: Some("server.py"),
        line: 12,
        declared: Some(("server.py", 10)),
    });

    let deep = builder.stack(&[work, main]);
    let shallow = builder.stack(&[main]);
    let broken = builder.stack(&[work, cut]);
    let python = builder.stack(&[handle, work, main]);

    builder.sample(main_thread, offset + 5, 1000, deep, NONE);
    builder.sample(main_thread, offset + 2, 1000, shallow, NONE);
    builder.sample(worker, offset + 3, 1000, broken, NONE);
    builder.sample(worker, offset + 4, 1000, python, NONE);
    builder.off_cpu(worker, offset + 4, 2, false, OFF_CPU_ENDED_UNSEEN);
    builder.off_cpu(worker, offset + 1, 1, true, 0);

    builder.count(AccountKind::LostSamples as u32, 2);
    builder.gap(offset + 6, offset + 7, GapReason::Behind);

    builder.marker(
        offset + 6,
        MarkerKind::Budget,
        "sampling half of each second",
    );

    let site = builder.site("handle", "app.rs", 9, module, 1);
    builder.zone(
        worker,
        Zone {
            start: offset + 3,
            end: offset + 9,
            site,
            flags: 0,
            value: NONE,
        },
    );

    let mut captured = vec![1, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0];
    captured.extend_from_slice(b"abc");

    builder.syscall_note(
        SyscallNote {
            time: offset + 7,
            value: 10,
            extra: 0,
            thread: worker,
            process: 0,
            text: NONE,
            stack: deep,
            blob: NONE,
            blob_len: 0,
            calls: 0,
            kind: NoteKind::Signal as u8,
            flags: 0,
        },
        &[0; 128],
    );

    builder.syscall(
        Syscall {
            entered: offset + 7,
            exited: offset + 8,
            ret: 3,
            args: [3, 0x1000, 16, 0, 0, 0],
            thread: worker,
            number: 0,
            stack: deep,
            captures: NONE,
            captures_len: 0,
            abi: 0,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &captured,
    );

    builder.finish()
}

#[test]
fn chunks_of_one_recording_merge_by_identity() {
    let capture = sample_capture(0);
    let times = |capture: &Capture| {
        capture
            .thread_samples(capture.sample_ranges.row(0))
            .iter()
            .map(|sample| sample.time)
            .collect::<Vec<_>>()
    };
    assert_eq!(times(&capture), [2, 5]);

    let mut bytes = Vec::new();
    let mut writer = file::Writer::new(&mut bytes).expect("header");
    writer.chunk(&capture).expect("chunk");

    let later = {
        let mut capture = sample_capture(0);
        for time in &mut capture.samples.time {
            *time += 50;
        }

        for start in &mut capture.zones.start {
            *start += 50;
        }
        for end in &mut capture.zones.end {
            *end += 50;
        }

        for start in &mut capture.gaps.start {
            *start += 50;
        }
        for end in &mut capture.gaps.end {
            *end += 50;
        }

        capture
    };

    writer.chunk(&later).expect("chunk");
    writer.finish().expect("index");
    let read = file::read(&bytes).expect("read the file");
    assert_eq!((read.chunks, read.truncated), (2, false));
    let merged = read.capture;
    assert_eq!(merged.validate(), Ok(()));
    assert_eq!(merged.frames.len(), capture.frames.len());
    assert_eq!(merged.stacks.len(), capture.stacks.len());
    assert_eq!(merged.threads.len(), 2);
    assert_eq!(merged.samples.len(), 8);
    assert_eq!(times(&merged), [2, 5, 52, 55]);
    assert_eq!(merged.zones.len(), 2);
    assert_eq!(merged.gaps.len(), 2);
    assert_eq!(merged.account(AccountKind::LostSamples as u32), 4);
    assert_eq!(merged.frame_lines(0).len(), 1);
}

#[test]
fn interpreted_frames_keep_their_functions_apart_through_a_merge() {
    let places = [
        ("handle", Some("a.py"), 12, Some(("a.py", 10))),
        ("handle", Some("a.py"), 14, Some(("a.py", 10))),
        ("handle", Some("b.py"), 12, Some(("b.py", 10))),
        ("handle", Some("a.py"), 31, Some(("a.py", 30))),
        ("handle", None, 0, None),
        ("handle", None, 0, Some(("a.py", 10))),
        ("handle", None, 0, Some(("b.py", 10))),
    ];

    let build = |padding: &str| {
        let mut builder = CaptureBuilder::new();

        builder.string(padding);
        let frames: Vec<u32> = places
            .iter()
            .map(|&(function, file, line, declared)| {
                builder.interpreted(&InterpretedPlace {
                    function,
                    file,
                    line,
                    declared,
                })
            })
            .collect();
        let again = builder.interpreted(&InterpretedPlace {
            function: "handle",
            file: Some("a.py"),
            line: 12,
            declared: Some(("a.py", 10)),
        });
        assert_eq!(again, frames[0], "one place is one frame");
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        let stack = builder.stack(&frames);
        builder.sample(thread, 1, 1, stack, NONE);
        builder.finish()
    };

    let shown = |capture: &Capture| {
        assert_eq!(capture.validate(), Ok(()));
        capture
            .frames
            .iter()
            .enumerate()
            .map(|(frame, record)| {
                assert_eq!(record.kind, FrameKind::Interpreted as u8);
                assert_eq!(record.module, NONE);
                let lines = capture.frame_lines(u32::try_from(frame).expect("a frame"));
                assert_eq!(lines.len(), 1, "frame {frame} has one line");
                let line = lines.row(0);
                let function = capture.functions.row(line.function as usize);
                (
                    line.function,
                    capture.string(function.name).to_owned(),
                    capture.string(line.file).to_owned(),
                    line.number,
                    capture.string(function.file).to_owned(),
                    function.line,
                )
            })
            .collect::<Vec<_>>()
    };

    let capture = build("");
    let rows = shown(&capture);
    assert_eq!(
        rows.iter()
            .map(|row| (row.1.as_str(), row.2.as_str(), row.3, row.4.as_str(), row.5))
            .collect::<Vec<_>>(),
        [
            ("handle", "a.py", 12, "a.py", 10),
            ("handle", "a.py", 14, "a.py", 10),
            ("handle", "b.py", 12, "b.py", 10),
            ("handle", "a.py", 31, "a.py", 30),
            ("handle", "", 0, "", 0),
            ("handle", "", 0, "a.py", 10),
            ("handle", "", 0, "b.py", 10),
        ]
    );
    let functions: Vec<u32> = rows.iter().map(|row| row.0).collect();
    assert_eq!(functions[0], functions[1], "one function's two lines");
    assert_eq!(functions[0], functions[5], "a line of it no one knows");
    assert_eq!(functions[2], functions[6], "and of the other file's");
    let distinct: std::collections::BTreeSet<u32> = functions.iter().copied().collect();
    assert_eq!(distinct.len(), 4, "four functions: {functions:?}");

    let mut merged = CaptureBuilder::new();
    merged.absorb(&capture);
    merged.absorb(&build("a string that moves the rest"));
    let merged = merged.finish();
    assert_eq!(shown(&merged), rows);
    assert_eq!(merged.samples.len(), 2);
    assert_eq!(merged.stacks.len(), capture.stacks.len());
}

#[test]
fn merged_chunks_keep_each_tasks_labels() {
    let mut first = CaptureBuilder::new();
    let task = first.task("goroutine", 1, 0);
    first.describe_task(task, NONE, Some("phase=spin"));
    let first = first.finish();
    let mut second = CaptureBuilder::new();
    second.task("goroutine", 1, 10);
    let second = second.finish();

    let mut merged = CaptureBuilder::new();
    merged.absorb(&first);
    merged.absorb(&second);
    let merged = merged.finish();
    assert_eq!(merged.validate(), Ok(()));
    assert_eq!(merged.tasks.len(), 1);
    assert_ne!(merged.tasks.labels[0], NONE, "the labels were lost");
    assert_eq!(merged.string(merged.tasks.labels[0]), "phase=spin");
}

#[test]
fn validation_rejects_every_out_of_bounds_reference() {
    let valid = sample_capture(0);

    let mut broken = valid.clone();
    broken.stacks.parent[0] = 5;
    assert!(broken.validate().is_err(), "a parent after its child");

    let mut broken = valid.clone();
    broken.samples.stack[0] = 99;
    assert!(broken.validate().is_err(), "a sample of no stack");

    let mut broken = valid.clone();
    broken.samples.swap(0, 1);
    assert!(broken.validate().is_err(), "samples out of order");

    let mut broken = valid.clone();
    broken.off_cpu.swap(0, 1);
    assert!(broken.validate().is_err(), "off-CPU intervals out of order");

    let mut broken = valid.clone();
    broken.off_cpu.preempted[0] = 2;
    assert!(
        broken.validate().is_err(),
        "an off-CPU interval of no cause"
    );

    let mut broken = valid.clone();
    broken.off_cpu.flags[0] = 4;
    assert!(
        broken.validate().is_err(),
        "an off-CPU interval of unknown flags"
    );

    let mut broken = valid.clone();
    broken.gaps.end[0] = -1;
    assert!(broken.validate().is_err(), "a gap ending before it begins");

    let mut broken = valid.clone();
    broken.frames.module[0] = 9;
    assert!(broken.validate().is_err(), "a frame of no module");

    let mut newer = valid.clone();
    newer.frames.role[0] = u8::MAX;
    newer.functions.role[0] = u8::MAX;
    assert_eq!(newer.validate(), Ok(()), "roles that a newer version added");

    let mut broken = valid.clone();
    broken.zones.end[0] = -1;
    assert!(broken.validate().is_err(), "a zone ending before it starts");

    let mut broken = valid.clone();
    broken.syscall_notes.calls[0] = 2;
    assert!(broken.validate().is_err(), "a note after calls not there");

    let mut broken = valid.clone();
    broken.syscalls.captures_len[0] = 14;
    assert!(broken.validate().is_err(), "captured bytes cut short");

    let mut broken = valid.clone();
    broken.syscall_notes.kind[0] = 0;
    assert!(broken.validate().is_err(), "a note of no kind");

    let mut broken = valid.clone();
    let named = broken
        .frames
        .iter()
        .position(|frame| frame.kind == FrameKind::Interpreted as u8)
        .expect("an interpreted frame");
    broken.frames.address[named] = u64::MAX;
    assert!(broken.validate().is_err(), "an interpreted frame of no key");

    let mut broken = valid.clone();
    broken.frames.kind[named] = u8::MAX;
    assert!(broken.validate().is_err(), "a frame of no kind");

    let mut broken = valid;
    broken.strings.pop();
    assert!(broken.validate().is_err(), "an unterminated string pool");
}

#[test]
fn validation_rejects_a_missing_owner_the_recorder_always_writes() {
    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let process = builder.process(Pid::new(1), 0);
    let site = builder.site("work", "app.rs", 1, NONE, 1);
    builder.zone(
        thread,
        Zone {
            start: 1,
            end: 2,
            site,
            flags: 0,
            value: NONE,
        },
    );
    builder.mapping(Mapping {
        process,
        module: NONE,
        start: 0x1000,
        end: 0x2000,
        file_offset: 0,
        bias: 0,
        time: 0,
    });
    let task = builder.task("goroutine", 1, 0);
    builder.task_wait(task, 3, 1, NONE, "parked");
    let valid = builder.finish();
    assert_eq!(valid.validate(), Ok(()));

    let mut broken = valid.clone();
    broken.threads.process[0] = NONE;
    assert!(broken.validate().is_err(), "a thread of no process");

    let mut broken = valid.clone();
    broken.mappings.process[0] = NONE;
    assert!(broken.validate().is_err(), "a mapping of no process");

    let mut broken = valid.clone();
    broken.zone_ranges.thread[0] = NONE;
    assert!(broken.validate().is_err(), "a zone range of no thread");

    let mut broken = valid;
    broken.task_waits.task[0] = NONE;
    assert!(broken.validate().is_err(), "a wait of no task");
}

#[test]
fn a_tid_reused_as_its_thread_ends_is_that_thread() {
    for (reused, threads) in [(40, 1), (41, 2)] {
        let mut builder = CaptureBuilder::new();
        let first = builder.thread(Pid::new(1), Tid::new(7), 0);
        builder.thread_exit(Tid::new(7), 40);
        let again = builder.thread(Pid::new(1), Tid::new(7), reused);
        assert_eq!(first == again, threads == 1, "reused at {reused}");

        let frame = builder.frame(FrameKind::Native, NONE, 0x10, 0);
        let stack = builder.stack(&[frame]);
        builder.sample(first, 30, 1, stack, NONE);
        builder.sample(again, reused, 1, stack, NONE);

        let mut before = builder.clone();
        before.forget_from(reused);
        builder.forget_before(reused);
        let mut merged = CaptureBuilder::new();
        merged.absorb(&before.finish());
        merged.absorb(&builder.finish());
        let merged = merged.finish();
        assert_eq!(merged.threads.len(), threads, "reused at {reused}");
        assert_eq!(merged.sample_ranges.len(), threads, "reused at {reused}");
    }
}

fn weighing(weight: u64, padding: usize) -> Capture {
    let mut builder = CaptureBuilder::new();
    builder.string(&"p".repeat(padding));
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let frame = builder.frame(FrameKind::Native, NONE, 0x10, 0);
    let stack = builder.stack(&[frame]);
    builder.sample(thread, 1, weight, stack, NONE);
    builder.finish()
}

fn file_of(captures: &[Capture]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = file::Writer::new(&mut bytes).expect("header");
    for capture in captures {
        writer.chunk(capture).expect("chunk");
    }

    writer.finish().expect("index");
    bytes
}

#[test]
fn chunks_whose_weights_add_up_past_a_count_are_refused() {
    let half = weighing(u64::MAX / 2 + 1, 0);
    let bytes = file_of(&[half.clone(), half]);
    assert!(
        matches!(file::read(&bytes), Err(file::FileError::Object(_))),
        "the merged weight overflows"
    );
}

#[test]
fn a_truncated_tail_recovers_earlier_checkpointed_chunks() {
    let captures: Vec<Capture> = (1..=3).map(|weight| weighing(weight, 0)).collect();
    let bytes = file_of(&captures);
    let whole = file::read(&bytes).expect("the file");
    assert_eq!((whole.chunks, whole.truncated), (3, false));

    let mut partial = bytes;
    partial.extend_from_slice(&[0xaa; 37]);
    let read = file::read(&partial).expect("the chunks, found via checkpoint recovery");
    assert_eq!((read.chunks, read.truncated), (3, true));
    assert_eq!(read.capture, whole.capture);
}

#[test]
fn the_fuzzers_seed_is_a_capture_of_this_revision() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus/capture/two-threads");
    let mut expected = Vec::new();
    file::write(&sample_capture(0), &mut expected).expect("write");

    if std::env::var_os("MICROSCOPE_UPDATE_SEED").is_some() {
        std::fs::write(&path, &expected).expect("write the seed");
    }

    let seed = std::fs::read(&path).expect("read the seed");
    assert!(
        seed == expected,
        "the seed is stale: rerun with MICROSCOPE_UPDATE_SEED=1"
    );
}

proptest::proptest! {
    /// The fuzz target's oracle on damaged copies of its corpus, resealed
    /// so the damage reaches validation.
    #[test]
    fn damaged_files_are_refused_or_read_back_as_written(
        data in crate::test_strategies::damaged_corpus("capture"),
    ) {
        file::fuzz(&data);
    }
}

#[test]
fn multi_event_samples_round_trip_and_filter_by_event() {
    use crate::analysis::{Granularity, Keys, Query};
    use crate::capture::builder::LineInput;

    let mut builder = CaptureBuilder::new();
    builder.setting("weight", "cycles");
    builder.setting("events", "cycles,branch-misses,cache-misses");
    let thread = builder.thread(Pid::new(10), Tid::new(10), 0);
    let f_branch = builder.frame(FrameKind::Native, NONE, 0x1000, 0);
    let f_cache = builder.frame(FrameKind::Native, NONE, 0x2000, 0);
    builder.symbolize(
        f_branch,
        NONE,
        &[LineInput {
            function: "branch_bound",
            file: None,
            line: 0,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    builder.symbolize(
        f_cache,
        NONE,
        &[LineInput {
            function: "cache_bound",
            file: None,
            line: 0,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    let s_branch = builder.stack(&[f_branch]);
    let s_cache = builder.stack(&[f_cache]);

    builder.sample_with_event(thread, 100, 500, s_branch, NONE, 0);
    builder.sample_with_event(thread, 110, 95, s_branch, NONE, 1);
    builder.sample_with_event(thread, 120, 5, s_cache, NONE, 1);
    builder.sample_with_event(thread, 130, 500, s_cache, NONE, 0);
    builder.sample_with_event(thread, 140, 92, s_cache, NONE, 2);
    builder.sample_with_event(thread, 150, 8, s_branch, NONE, 2);

    let capture = builder.finish();
    assert_eq!(capture.sample_events, vec![0, 1, 1, 0, 2, 2]);
    let mut bytes = Vec::new();
    file::write(&capture, &mut bytes).expect("encode multi-event capture");
    let read = file::read(&bytes).expect("decode multi-event capture");
    assert_eq!(read.capture.sample_events, capture.sample_events);

    let keys = Keys::new(&read.capture, Granularity::Function);
    let q0 = keys.functions(&Query {
        event: Some(0),
        ..Query::default()
    });
    assert_eq!(q0.weight, 1000);
    let q1 = keys.functions(&Query {
        event: Some(1),
        ..Query::default()
    });
    assert_eq!(q1.weight, 100);
    assert_eq!(keys.name(q1.rows[0].key), "branch_bound");
    assert_eq!(q1.rows[0].own, 95);

    let q2 = keys.functions(&Query {
        event: Some(2),
        ..Query::default()
    });
    assert_eq!(q2.weight, 100);
    assert_eq!(keys.name(q2.rows[0].key), "cache_bound");
    assert_eq!(q2.rows[0].own, 92);
}

#[test]
fn absorb_remaps_indexed_process_settings_and_preserves_unindexed() {
    let mut first = CaptureBuilder::new();
    let p0 = first.process(Pid::new(100), 10);
    first.setting("program", "/bin/first");
    first.setting("command", "/bin/first --a");
    first.setting(&format!("command {p0}"), "/bin/first --a");
    first.setting(&format!("arguments {p0}"), "--a");
    first.setting(&format!("argv {p0}"), "[\"/bin/first\",\"--a\"]");
    let first = first.finish();

    let mut second = CaptureBuilder::new();
    let q0 = second.process(Pid::new(200), 20);
    second.setting("program", "/bin/second");
    second.setting("command", "/bin/second --b");
    second.setting(&format!("command {q0}"), "/bin/second --b");
    second.setting(&format!("arguments {q0}"), "--b");
    second.setting(&format!("argv {q0}"), "[\"/bin/second\",\"--b\"]");
    let second = second.finish();

    let mut merged = CaptureBuilder::new();
    merged.absorb(&first);
    merged.absorb(&second);
    let merged = merged.finish();

    assert_eq!(merged.processes.len(), 2);
    assert_eq!(merged.setting("program"), Some("/bin/first"));
    assert_eq!(merged.setting("command"), Some("/bin/first --a"));
    assert_eq!(merged.setting("command 0"), Some("/bin/first --a"));
    assert_eq!(merged.setting("arguments 0"), Some("--a"));
    assert_eq!(merged.setting("argv 0"), Some("[\"/bin/first\",\"--a\"]"));
    assert_eq!(merged.setting("command 1"), Some("/bin/second --b"));
    assert_eq!(merged.setting("arguments 1"), Some("--b"));
    assert_eq!(merged.setting("argv 1"), Some("[\"/bin/second\",\"--b\"]"));
}

#[test]
fn compact_remaps_and_drops_indexed_process_settings() {
    let mut builder = CaptureBuilder::new();
    let p0 = builder.process(Pid::new(100), 10);
    builder.process_exit(Pid::new(100), 20);
    let p1 = builder.process(Pid::new(200), 50);
    builder.setting("program", "/bin/root");
    builder.setting(&format!("command {p0}"), "/bin/pruned");
    builder.setting(&format!("command {p1}"), "/bin/kept");
    builder.setting(&format!("arguments {p1}"), "--kept");
    let capture = builder.finish();

    let compacted = capture.compact((40, 100));
    assert_eq!(compacted.processes.len(), 1);
    assert_eq!(compacted.processes.pid[0], 200);
    assert_eq!(compacted.setting("program"), Some("/bin/root"));
    assert_eq!(compacted.setting("command 0"), Some("/bin/kept"));
    assert_eq!(compacted.setting("arguments 0"), Some("--kept"));
    assert_eq!(compacted.setting("command 1"), None);
}

#[test]
fn attribute_unsampled_attributes_missing_cycles_to_synthetic_kernel_frame() {
    let mut builder = CaptureBuilder::new();
    builder.setting("weight", "cycles");
    let module = builder.module("/bin/app", None, [0; 16], 4096);
    let thread = builder.thread(Pid::new(10), Tid::new(10), 0);
    let compute = builder.frame(FrameKind::Native, module, 0x1000, 0);
    builder.symbolize(
        compute,
        module,
        &[LineInput {
            function: "compute",
            file: None,
            line: 0,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    let stack = builder.stack(&[compute]);
    builder.sample(thread, 100, 300, stack, NONE);

    let sampled = builder.attribute_unsampled(1_000, "[kernel, not sampled]");
    assert_eq!(sampled, Some(300));

    let capture = builder.finish();
    assert_eq!(capture.samples.len(), 2);
    assert_eq!(capture.samples.weight[0], 300);
    assert_eq!(capture.samples.weight[1], 700);
    let synthetic_stack = capture.samples.stack[1];
    let frame = capture
        .stack_frames(synthetic_stack)
        .next()
        .expect("synthetic frame");
    let name = capture
        .frame_lines(frame)
        .first()
        .map(|line| capture.string(capture.functions.name[line.function as usize]));
    assert_eq!(name, Some("[kernel, not sampled]"));
}

#[test]
fn attribute_unsampled_skips_non_cpu_weight_units() {
    let mut builder = CaptureBuilder::new();
    builder.setting("weight", "bytes");
    let module = builder.module("/bin/app", None, [0; 16], 4096);
    let thread = builder.thread(Pid::new(10), Tid::new(10), 0);
    let frame = builder.frame(FrameKind::Native, module, 0x1000, 0);
    let stack = builder.stack(&[frame]);
    builder.sample(thread, 100, 300, stack, NONE);

    assert_eq!(
        builder.attribute_unsampled(1_000, "[kernel, not sampled]"),
        None
    );
    assert_eq!(builder.finish().samples.len(), 1);
}
