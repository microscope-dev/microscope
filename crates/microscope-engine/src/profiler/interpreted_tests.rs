use super::*;

#[test]
fn walked_frames_go_before_their_native_frames_in_order() {
    let at = VirtualAddress::new;
    let natives = [
        (at(0x10), Some(0x100)),
        (at(0x20), None),
        (at(0x20), None),
        (at(0x30), Some(0x400)),
    ];
    assert_eq!(
        positions(
            &natives,
            &[(0x200, at(0x20)), (0x300, at(0x20)), (0x500, at(0x40))]
        ),
        [1, 2, 4]
    );
    assert_eq!(positions(&natives, &[(0x999, at(0x30))]), [4]);
    assert_eq!(positions(&natives, &[(0x400, at(0x30))]), [3]);
}

#[test]
fn only_a_stack_in_the_loop_can_lack_interpreted_frames() {
    assert!(unknown_cuts(&[(1, false), (2, true), (3, false)]));
    assert!(!unknown_cuts(&[(1, false), (3, false)]));
    assert!(!unknown_cuts(&[]));
}

#[test]
fn segments_go_before_their_activations_in_order() {
    let native = [(1, false), (2, true), (3, false), (4, true), (5, false)];
    let segments = [vec![10, 11], vec![20]];
    assert_eq!(
        splice(&native, &segments, true),
        (vec![1, 10, 11, 2, 3, 20, 4, 5], true)
    );
    // Fewer segments than activations (e.g. greenlet hiding parent frames):
    // pair from the innermost end so the leaf Python frame stays innermost.
    assert_eq!(
        splice(&native, &segments[..1], true),
        (vec![1, 10, 11, 2, 3, 4, 5], false)
    );
    // More segments than activations on a truncated native stack (e.g. deep C
    // recursion): pair from the innermost end, append outer callers past the cut.
    let deep_segments = [vec![10, 11], vec![20], vec![30, 31]];
    assert_eq!(
        splice(&native, &deep_segments, false),
        (vec![1, 10, 11, 2, 3, 20, 4, 5, 30, 31], false)
    );
    // More segments than activations on a complete native stack (e.g. transient
    // entry/exit wrapper): extra innermost segments sit at the leaf, outer
    // segments stay under the outermost activation (never above `_start`).
    assert_eq!(
        splice(&native, &deep_segments, true),
        (vec![10, 11, 1, 20, 2, 3, 30, 31, 4, 5], false)
    );
    assert_eq!(splice(&[(1, false)], &[], true), (vec![1], true));
    assert_eq!(splice(&[(1, true)], &[vec![]], true), (vec![1], true));
}

#[test]
fn isolates_are_numbered_by_first_sight_while_a_thread_holds_them() {
    let mut numbers = IsolateNumbers::default();
    let (main, worker, helper) = (Tid::new(10), Tid::new(11), Tid::new(12));
    assert_eq!(numbers.number(main, 0xa000), Some(1));
    assert_eq!(numbers.number(main, 0xa000), Some(1));
    assert_eq!(numbers.number(worker, 0xb000), Some(2));
    assert_eq!(numbers.number(helper, 0xa000), Some(1));
    assert_eq!(numbers.number(helper, 0), None);
    assert_eq!(numbers.number(main, 0xa000), Some(1));

    assert_eq!(numbers.number(worker, 0), None);
    assert_eq!(numbers.number(worker, 0xb000), Some(2));

    numbers.exited(worker);
    assert_eq!(numbers.number(helper, 0xb000), Some(3));

    assert_eq!(numbers.number(helper, 0), None);
    let late = Tid::new(14);
    assert_eq!(numbers.number(late, 0xb000), Some(4));
    assert_eq!(numbers.number(helper, 0xb000), Some(4));

    numbers.exited(main);
    assert_eq!(numbers.number(Tid::new(13), 0xa000), Some(5));
}

fn walked(pc: u64, shared: u64, at_instruction: bool) -> sampler::RawV8Frame {
    sampler::RawV8Frame {
        fp: pc << 4,
        pc,
        function: shared + 1,
        shared,
        script: 0x50,
        script_id: 3,
        bytecode: 0,
        bytecode_offset: 0,
        literal_id: 1,
        at_instruction: u32::from(at_instruction),
    }
}

fn names(sampled: &Sampled) -> Vec<String> {
    let Sampled::Placed { frames, .. } = sampled else {
        return vec![format!("{sampled:?}")];
    };
    frames
        .iter()
        .flat_map(|frame| frame.functions.iter())
        .map(|function| function.function.to_string())
        .collect()
}

fn named(frame: &SampledCodeFrame) -> Vec<crate::RecordedFrame> {
    let how = match (frame.generated, frame.after_call) {
        (true, _) => "compiled",
        (false, false) => "innermost",
        (false, true) => "called",
    };
    vec![crate::RecordedFrame {
        function: format!("{:#x} {how}", frame.shared).into(),
        language: crate::SourceLanguage::JavaScript,
        place: None,
        generated: None,
        first_line: None,
        declared_in: None,
        problem: None,
    }]
}

fn native_frame(address: u64, frame_pointer: Option<u64>) -> crate::unwind::sample::SampledFrame {
    crate::unwind::sample::SampledFrame {
        address: VirtualAddress::new(address),
        module: None,
        role: crate::CodeRole::Ordinary,
        frame_pointer,
        cfa: None,
    }
}

#[test]
fn a_frame_in_code_its_drain_has_not_mapped_is_kept_once_its_mapping_is() {
    let frames = [
        walked(0x1000, 0xa0, true),
        walked(0x2001, 0xb0, false),
        walked(0x3001, 0xc0, false),
    ];
    let stack = sampler::V8Stack {
        end: V8End::Complete,
        isolate: V8Isolate::NotRead,
        frames: &frames,
    };
    let drained_owner = |address| match address {
        0x1000 => Some(Owner::Unknown),
        0x2000 => Some(Owner::Builtins),
        _ => None,
    };
    let drain =
        || drain_v8(&stack, &drained_owner, &mut |frame| Some(named(frame))).expect("a layout");

    let mapped = drain().settle(
        &|address| match address {
            0x1000 => Some(Owner::Generated),
            other => drained_owner(other),
        },
        &[],
    );
    assert_eq!(names(&mapped), ["0xa0 compiled", "0xb0 called"]);

    let unmapped = drain().settle(&drained_owner, &[]);
    assert_eq!(names(&unmapped), ["0xb0 innermost"]);

    let known = drain_v8(
        &stack,
        &|address| match address {
            0x1000 => Some(Owner::Builtins),
            other => drained_owner(other),
        },
        &mut |frame| Some(named(frame)),
    )
    .expect("a layout")
    .settle(&|_| None, &[]);
    assert_eq!(names(&known), ["0xa0 innermost", "0xb0 called"]);
}

#[test]
fn a_frameless_native_leaf_borrowing_a_v8_frame_pointer_places_its_caller() {
    let at = VirtualAddress::new;
    let frames = [walked(0x9000, 0xa0, true), walked(0x2001, 0xb0, false)];
    let stack = sampler::V8Stack {
        end: V8End::Complete,
        isolate: V8Isolate::NotRead,
        frames: &frames,
    };
    let owner_fn = |address| match address {
        0x2000 => Some(Owner::Builtins),
        0x7f00_1608 => Some(Owner::Generated),
        // `0x9000` is a mapped `-fomit-frame-pointer` native C leaf (`None`).
        _ => None,
    };
    let native_stack = [
        native_frame(0x9000, None),
        native_frame(0x8800, None),
        native_frame(0x7f00_1608, Some(0x9000 << 4)),
        native_frame(0x2000, Some(0x2001 << 4)),
    ];
    let settled = drain_v8(&stack, &owner_fn, &mut |frame| Some(named(frame)))
        .expect("a layout")
        .settle(&owner_fn, &native_stack);
    assert_eq!(names(&settled), ["0xa0 compiled", "0xb0 called"]);
    let Sampled::Placed { frames: placed, .. } = settled else {
        panic!("expected Placed");
    };
    let walked_pos: Vec<_> = placed
        .iter()
        .map(|f| (f.frame_pointer, f.address))
        .collect();
    let natives = [
        (at(0x9000), None),
        (at(0x8800), None),
        (at(0x7f00_1608), Some(0x9000 << 4)),
        (at(0x2000), Some(0x2001 << 4)),
    ];
    assert_eq!(positions(&natives, &walked_pos), [2, 3]);
}

#[test]
fn a_cpp_frame_with_spilled_js_function_is_not_mistaken_for_a_borrowed_v8_caller() {
    // Models a sample inside V8 C++ (`0x9000`, e.g. `String::ToCString` called from
    // `DebugNameCStr` at `0x8800`) whose C++ frame pointer (`0x1_8000`) happens to
    // pass the BPF walker's `JSFunction` heuristic while the real Ignition frame sits
    // below a bytecode handler at `0x2000`.
    let leaf = sampler::RawV8Frame {
        fp: 0x1_8000,
        ..walked(0x9000, 0xa0, true)
    };
    let frames = [leaf, walked(0x2001, 0xb0, false)];
    let stack = sampler::V8Stack {
        end: V8End::Complete,
        isolate: V8Isolate::NotRead,
        frames: &frames,
    };
    let owner_fn = |address| match address {
        0x2000 => Some(Owner::Builtins),
        _ => None,
    };
    let native_stack = [
        native_frame(0x9000, Some(0x1_8000)),
        native_frame(0x8800, Some(0x1_8000)),
        native_frame(0x2000, Some(0x2001 << 4)),
    ];
    let settled = drain_v8(&stack, &owner_fn, &mut |frame| Some(named(frame)))
        .expect("a layout")
        .settle(&owner_fn, &native_stack);
    // The C++ frame must be dropped and must not flip `called` to true for `0xb0`.
    assert_eq!(names(&settled), ["0xb0 innermost"]);

    // Likewise when no native frame matches the C++ frame pointer at all.
    let unmatched = drain_v8(&stack, &owner_fn, &mut |frame| Some(named(frame)))
        .expect("a layout")
        .settle(&owner_fn, &[native_frame(0x2000, Some(0x2001 << 4))]);
    assert_eq!(names(&unmatched), ["0xb0 innermost"]);
}

/// `0x1000` to `0x4fff` is V8's own code, and anything else is C++.
fn v8_code(address: u64) -> Option<Owner> {
    (0x1000..0x5000)
        .contains(&address)
        .then_some(Owner::Builtins)
}

fn settled(frames: &[sampler::RawV8Frame], natives: &[(u64, u64)]) -> Vec<String> {
    let stack = sampler::V8Stack {
        end: V8End::Complete,
        isolate: V8Isolate::NotRead,
        frames,
    };
    let natives: Vec<_> = natives
        .iter()
        .map(|&(address, frame_pointer)| native_frame(address, Some(frame_pointer)))
        .collect();
    let settled = drain_v8(&stack, &v8_code, &mut |frame| {
        let mut named = named(frame);
        named[0].first_line = Some(1);
        named[0].place = frame.after_call.then(|| crate::RecordedPlace {
            path: "busy.js".into(),
            line: 68,
            column: 1,
        });
        named[0].declared_in = (!frame.after_call).then(|| "busy.js".into());
        Some(named)
    })
    .expect("a layout")
    .settle(&v8_code, &natives);
    let Sampled::Placed { frames, .. } = settled else {
        panic!("expected Placed");
    };
    frames
        .iter()
        .flat_map(|frame| &frame.functions)
        .map(|function| {
            let line = function.place.as_ref().map(|place| place.line);
            let shared = function.function.split(' ').next().expect("a name");
            format!("{shared} {line:?} {:?}", function.declared_in)
        })
        .collect()
}

#[test]
fn a_javascript_frame_has_a_line_only_where_it_called_another() {
    let (inner, outer) = (walked(0x1000, 0xa0, true), walked(0x2001, 0xb0, false));
    assert_eq!(
        settled(
            &[inner, outer],
            &[(0x1000, 0x1000 << 4), (0x2000, 0x2001 << 4)]
        ),
        ["0xa0 None Some(\"busy.js\")", "0xb0 Some(68) None"]
    );

    // The handler running a loop in `0xb0` called V8's C++, which is no JavaScript.
    assert_eq!(
        settled(&[outer], &[(0x9000, 0x1_8000), (0x2000, 0x2001 << 4)]),
        ["0xb0 None Some(\"busy.js\")"]
    );
}

#[test]
fn missing_javascript_frames_cut_a_stack_that_runs_v8() {
    use crate::capture::records::Truncation;
    use crate::process_atlas::NativeV8;
    let placed = |ended, unreadable| Sampled::Placed {
        frames: Vec::new(),
        ended,
        unreadable,
    };
    let active_native = [(
        VirtualAddress::new(0x1000),
        Some(0x1_0000),
        NativeV8::Active,
    )];
    let no_v8_native = [(VirtualAddress::new(0x9000), Some(0x9_0000), NativeV8::None)];
    for (sampled, runs, cut) in [
        (Sampled::Unknown, true, Some(Truncation::InterpretedUnknown)),
        (Sampled::Unknown, false, None),
        (
            placed(false, true),
            true,
            Some(Truncation::InterpretedEnded),
        ),
        (placed(false, true), false, None),
        (
            placed(true, false),
            false,
            Some(Truncation::InterpretedEnded),
        ),
        (placed(false, false), true, None),
        (Sampled::None, true, None),
    ] {
        let natives: &[_] = if runs { &active_native } else { &no_v8_native };
        assert_eq!(
            v8_cut(&sampled, true, natives),
            cut,
            "{sampled:?}, runs V8: {runs}"
        );
    }
}

#[test]
fn unreadable_v8_walk_in_no_fp_libc_above_complete_js_stack_is_not_truncated() {
    use crate::capture::records::Truncation;
    use crate::process_atlas::{NativeV8, PlacedFrame};

    let js_frame = |fp, addr| PlacedFrame {
        frame_pointer: fp,
        address: VirtualAddress::new(addr),
        functions: Vec::new(),
    };

    // Debian/Alpine stack: JS_inner -> JS_outer -> Builtins_JSEntryTrampoline ->
    // Builtins_JSEntry -> node C++ -> no-FP libc -> _start (StackEnd::Complete).
    let natives = [
        (
            VirtualAddress::new(0x1000),
            Some(0x10_0000),
            NativeV8::Active,
        ),
        (
            VirtualAddress::new(0x2000),
            Some(0x10_0080),
            NativeV8::Active,
        ),
        (
            VirtualAddress::new(0x3000),
            Some(0x10_0100),
            NativeV8::Entry,
        ),
        (
            VirtualAddress::new(0x3100),
            Some(0x10_0180),
            NativeV8::Entry,
        ),
        (VirtualAddress::new(0x4000), Some(0x10_0200), NativeV8::None),
        (VirtualAddress::new(0x5000), None, NativeV8::None),
        (VirtualAddress::new(0x6000), None, NativeV8::None),
    ];

    // (a) Complete JS walk hitting V8_END_UNREADABLE in no-FP libc -> NOT truncated.
    let complete_js = Sampled::Placed {
        frames: vec![js_frame(0x10_0000, 0x1000), js_frame(0x10_0080, 0x2000)],
        ended: false,
        unreadable: true,
    };
    assert_eq!(v8_cut(&complete_js, true, &natives), None);

    // (b) Same walk when native DWARF stack itself was incomplete -> STILL truncated.
    assert_eq!(
        v8_cut(&complete_js, false, &natives),
        Some(Truncation::InterpretedEnded)
    );

    // (c) Genuine mid-JS truncation: stopped at 0x10_0000 with active JS frame 0x2000 still above.
    let mid_js = Sampled::Placed {
        frames: vec![js_frame(0x10_0000, 0x1000)],
        ended: false,
        unreadable: true,
    };
    assert_eq!(
        v8_cut(&mid_js, true, &natives),
        Some(Truncation::InterpretedEnded)
    );

    // (d) Re-entrant JS -> no-FP C++ -> JS where v8_walk broke in the middle C++ frame.
    let reentrant = [
        (
            VirtualAddress::new(0x1000),
            Some(0x10_0000),
            NativeV8::Active,
        ),
        (
            VirtualAddress::new(0x3000),
            Some(0x10_0080),
            NativeV8::Entry,
        ),
        (VirtualAddress::new(0x4000), None, NativeV8::None),
        (
            VirtualAddress::new(0x2000),
            Some(0x10_0200),
            NativeV8::Active,
        ),
        (
            VirtualAddress::new(0x3100),
            Some(0x10_0280),
            NativeV8::Entry,
        ),
        (VirtualAddress::new(0x6000), None, NativeV8::None),
    ];
    assert_eq!(
        v8_cut(&mid_js, true, &reentrant),
        Some(Truncation::InterpretedEnded)
    );

    // (e) INTERRUPTED_ENTERING (0 frames walked, V8_END_UNREADABLE) -> STILL truncated.
    let interrupted = Sampled::Placed {
        frames: Vec::new(),
        ended: false,
        unreadable: true,
    };
    assert_eq!(
        v8_cut(&interrupted, true, &natives),
        Some(Truncation::InterpretedEnded)
    );

    // (f) V8_END_BOUNDED (ended = true) -> ALWAYS truncated even if no active V8 above.
    let bounded = Sampled::Placed {
        frames: vec![js_frame(0x10_0000, 0x1000), js_frame(0x10_0080, 0x2000)],
        ended: true,
        unreadable: false,
    };
    assert_eq!(
        v8_cut(&bounded, true, &natives),
        Some(Truncation::InterpretedEnded)
    );
}

#[test]
fn transient_v8_naming_errors_are_not_cached_across_samples() {
    let mut cache = HashMap::default();
    let pid = Pid::new(42);
    let frame = SampledCodeFrame {
        frame_pointer: 0x1000,
        instruction: VirtualAddress::new(0x2000),
        after_call: false,
        generated: true,
        function: 0x3001,
        shared: 0x4001,
        script: 0x5001,
        script_id: 7,
        literal_id: 3,
        bytecode: 0,
        bytecode_offset: 0,
    };

    let problem_frame = crate::RecordedFrame {
        function: "<unknown>".into(),
        language: crate::SourceLanguage::JavaScript,
        place: None,
        generated: None,
        first_line: None,
        declared_in: None,
        problem: Some("transient read error".into()),
    };
    let mut calls = 0;
    let first = cache_named(&mut cache, pid, &frame, || {
        calls += 1;
        Some(vec![problem_frame.clone()])
    });
    assert_eq!(first.as_deref(), Some(&[problem_frame][..]));
    assert!(cache.is_empty(), "transient problem must not be cached");

    let resolved_frame = crate::RecordedFrame {
        function: "framelessSpins".into(),
        language: crate::SourceLanguage::JavaScript,
        place: None,
        generated: None,
        first_line: None,
        declared_in: None,
        problem: None,
    };
    let second = cache_named(&mut cache, pid, &frame, || {
        calls += 1;
        Some(vec![resolved_frame.clone()])
    });
    assert_eq!(second.as_deref(), Some(&[resolved_frame.clone()][..]));
    assert_eq!(calls, 2);

    let third = cache_named(&mut cache, pid, &frame, || {
        calls += 1;
        None
    });
    assert_eq!(third.as_deref(), Some(&[resolved_frame][..]));
    assert_eq!(calls, 2, "clean resolved frame should hit the cache");
}

#[test]
fn each_run_of_samples_in_one_isolate_is_one_span() {
    let mut interpreted = Interpreted::new(Vec::new());
    let mut builder = CaptureBuilder::new();
    let (pid, tid) = (Pid::new(10), Tid::new(10));
    let thread = builder.thread(pid, tid, 0);
    for (time, isolate) in [
        (10, V8Isolate::Read(0xa000)),
        (20, V8Isolate::Read(0xa000)),
        (30, V8Isolate::Unreadable),
        (40, V8Isolate::Read(0xa000)),
        (50, V8Isolate::Read(0)),
        (60, V8Isolate::Read(0xb000)),
        (70, V8Isolate::NotRead),
    ] {
        interpreted.isolate(&mut builder, (pid, tid, thread), (time, 10), isolate);
    }
    interpreted.close(&mut builder);
    let capture = builder.finish();
    let mut spans: Vec<(i64, i64, String)> = capture
        .zones
        .iter()
        .map(|zone| (zone.start, zone.end, capture.string(zone.value).to_owned()))
        .collect();
    spans.sort();
    assert_eq!(
        spans,
        [
            (0, 20, "1".to_owned()),
            (30, 40, "1".to_owned()),
            (50, 60, "2".to_owned()),
        ]
    );
}

#[test]
fn each_run_of_one_gil_label_is_one_span() {
    let mut interpreted = Interpreted::new(Vec::new());
    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), crate::model::Tid::new(1), 0);

    for (time, gil) in [
        (10, Gil::Held),
        (20, Gil::Held),
        (30, Gil::Waiting),
        (40, Gil::Released),
        (50, Gil::Held),
        (90, Gil::Held),
    ] {
        interpreted.label(&mut builder, thread, (time, 10), gil);
    }

    interpreted.close(&mut builder);
    let capture = builder.finish();
    let mut spans: Vec<(i64, i64, String)> = capture
        .zones
        .iter()
        .map(|zone| (zone.start, zone.end, capture.string(zone.value).to_owned()))
        .collect();
    spans.sort();
    assert_eq!(
        spans,
        [
            (0, 20, "held".to_owned()),
            (20, 30, "waiting".to_owned()),
            (40, 50, "held".to_owned()),
            (80, 90, "held".to_owned()),
        ]
    );
}

#[test]
fn proven_namespace_ids_preserve_good_states_and_report_missing_ones() {
    let host = crate::ThreadId::new(5000);
    let collision = crate::ThreadId::new(7);
    let hosts = ThreadIds::read(vec![host, collision], |_| {
        vec![
            (host, runtime_model::TargetThreadId::new(7).unwrap()),
            (collision, runtime_model::TargetThreadId::new(8).unwrap()),
        ]
    })
    .unwrap();
    let mut walked = runtime_model::Partial {
        value: [(7, 0x1000), (8, 0x2000), (9, 0x3000)]
            .map(|(native, state)| runtime_model::WalkedThread {
                native,
                state: VirtualAddress::new(state),
            })
            .to_vec(),
        gaps: vec!["existing runtime gap".into()],
    };
    assert_eq!(
        mapped_threads(&mut walked, &hosts),
        [(7, 0x2000, 8), (5000, 0x1000, 7)]
    );
    assert_eq!(walked.gaps.len(), 2);
    assert_eq!(&*walked.gaps[0], "existing runtime gap");
    assert!(walked.gaps[1].contains('9') && walked.gaps[1].contains("no proven"));
}

#[test]
fn ambiguous_namespace_ids_and_host_ids_outside_the_kernel_range_are_visible() {
    for ambiguous in [false, true] {
        let first = crate::ThreadId::new(if ambiguous {
            5000
        } else {
            u64::from(u32::MAX) + 1
        });
        let second = crate::ThreadId::new(5001);
        let hosts = ThreadIds::read(vec![first, second], |_| {
            let mut pairs = vec![(first, runtime_model::TargetThreadId::new(7).unwrap())];
            if ambiguous {
                pairs.push((second, runtime_model::TargetThreadId::new(7).unwrap()));
            }
            pairs
        })
        .unwrap();
        let mut walked = runtime_model::Partial {
            value: vec![runtime_model::WalkedThread {
                native: 7,
                state: VirtualAddress::new(0x1000),
            }],
            gaps: Vec::new(),
        };
        assert!(mapped_threads(&mut walked, &hosts).is_empty());
        assert_eq!(walked.gaps.len(), 1);
        assert!(walked.gaps[0].contains(if ambiguous { "ambiguous" } else { "TID range" }));
    }
}

#[test]
fn mapping_diagnostics_are_bounded_without_losing_later_proven_states() {
    let host = crate::ThreadId::new(5000);
    let hosts = ThreadIds::read(vec![host], |_| {
        vec![(host, runtime_model::TargetThreadId::new(7).unwrap())]
    })
    .unwrap();
    let mut walked = runtime_model::Partial {
        value: (10..10010)
            .map(|native| runtime_model::WalkedThread {
                native,
                state: VirtualAddress::new(native * 8),
            })
            .collect::<Vec<_>>(),
        gaps: vec!["existing runtime gap".into()],
    };
    walked.value.push(runtime_model::WalkedThread {
        native: 7,
        state: VirtualAddress::new(0x7777),
    });
    assert_eq!(mapped_threads(&mut walked, &hosts), [(5000, 0x7777, 7)]);
    assert!(
        walked.gaps.len() <= 10,
        "{} mapping diagnostics",
        walked.gaps.len()
    );
    assert!(walked.gaps.last().unwrap().contains("10000"));
    assert_eq!(&*walked.gaps[0], "existing runtime gap");
}

#[test]
fn multiple_python_states_on_one_host_thread_are_not_chosen_arbitrarily() {
    let mut walked = runtime_model::Partial {
        value: vec![
            runtime_model::WalkedThread {
                native: 7,
                state: VirtualAddress::new(0x1000),
            },
            runtime_model::WalkedThread {
                native: 7,
                state: VirtualAddress::new(0x2000),
            },
        ],
        gaps: Vec::new(),
    };
    let hosts = ThreadIds::read(vec![crate::ThreadId::new(5000)], |_| {
        vec![(
            crate::ThreadId::new(5000),
            runtime_model::TargetThreadId::new(7).unwrap(),
        )]
    })
    .unwrap();
    let mapped = mapped_threads(&mut walked, &hosts);
    assert!(
        mapped.is_empty(),
        "one kernel key cannot select between interpreter states: {mapped:?}"
    );
    assert!(!walked.gaps.is_empty());
}
