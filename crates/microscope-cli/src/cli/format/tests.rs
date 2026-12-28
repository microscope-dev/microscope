use super::elide_arguments;

#[test]
fn long_generic_arguments_are_elided() {
    for (name, shown) in [
        ("poll", "poll"),
        ("new<u32>", "new<u32>"),
        (
            "run<alloc::sync::Arc<tokio::runtime::Handle, alloc::alloc::Global>>",
            "run<…>",
        ),
        (
            "{closure#0}<tokio::runtime::blocking::task::BlockingTask<F>, S>",
            "{closure#0}<…>",
        ),
        ("call<fn(u32) -> u32>", "call<fn(u32) -> u32>"),
        (
            "unbalanced<a::b::c::d::e::f::g::h::i",
            "unbalanced<a::b::c::d::e::f::g::h::i",
        ),
    ] {
        assert_eq!(elide_arguments(name), shown, "{name}");
    }
}

use microscope_engine::{ByteOrder, MemoryRead, MemoryReadCompletion, VirtualAddress};

use super::views::view_cause;
use super::*;
use microscope_engine::PointerWidth;

fn missing_view_member(name: &str) -> String {
    format!("line 3: `buf`: `buf` is neither a member of `{name}` nor a name the view declares")
}

fn view_check_examples() -> microscope_engine::ViewCheck {
    use microscope_engine::{ModuleImageId, RecordKind, TypeId, TypeInfo, TypeKind, TypeReference};

    let reference = TypeReference {
        image: ModuleImageId::new(1),
        id: TypeId::new(1),
    };

    let view = Arc::new(microscope_engine::ViewName {
        source: "app.views".into(),
        line: 2,
        header: "rust app::Vec<T>".into(),
        extend: false,
    });
    let record = |incomplete| TypeKind::Record {
        kind: RecordKind::Struct,
        members: Arc::from([]),
        bases: Arc::from([]),
        incomplete,
    };
    let entry = |name: &str, kind, rejection: Option<String>| microscope_engine::TypeViews {
        type_info: TypeInfo {
            reference,
            name: name.into(),
            byte_size: None,
            kind,
            identity: None,
        },
        module: Path::new("program").into(),
        candidates: Arc::from([microscope_engine::ViewCandidate {
            view: Arc::clone(&view),
            rejection: rejection.map(Into::into),
        }]),
        visualizers: Arc::from([]),
    };
    let types = vec![
        entry("Vec<u8>", record(false), None),
        entry("Vec<u16>", record(false), None),
        entry(
            "Vec<i8>",
            record(true),
            Some(missing_view_member("Vec<i8>")),
        ),
        entry(
            "Vec<i16>",
            record(false),
            Some(missing_view_member("Vec<i16>")),
        ),
        entry(
            "Vec<i32>",
            record(false),
            Some(missing_view_member("Vec<i32>")),
        ),
        entry(
            "Vec<i64>",
            TypeKind::Opaque {
                description: "unsupported encoding".into(),
            },
            Some(missing_view_member("Vec<i64>")),
        ),
    ];
    microscope_engine::ViewCheck {
        types: types.into(),
        unused: Arc::from([]),
        kernels: Arc::from([]),
        renderers: Arc::from([]),
    }
}

#[test]
fn view_check_groups_causes_and_keeps_incomplete_types_separate() {
    let check = view_check_examples();
    let types = &check.types;
    let (report, failed) = view_check(&check, Renderer::new(false));
    assert!(failed, "custom binding failures must still fail: {report}");
    assert!(report.contains("2 types by app.views:2"), "{report}");
    assert!(
        report.contains("incomplete debug types (not a layout verdict):"),
        "{report}"
    );
    assert!(
        report.contains("unsupported type representations:"),
        "{report}"
    );
    assert!(report.contains("binding failures:"), "{report}");
    assert_eq!(
        report.matches("`buf` is neither a member").count(),
        3,
        "{report}"
    );
    assert!(report.contains("2 types; example: Vec<i16>"), "{report}");
    assert!(report.contains("views explain"), "{report}");

    let explained = type_views("Vec<i32>", &types[4..5], Renderer::new(false));
    assert!(
        explained.contains(&missing_view_member("Vec<i32>")),
        "{explained}"
    );
    let explained = type_views("Vec<i8>", &types[2..3], Renderer::new(false));
    assert!(explained.contains("incomplete debug type"), "{explained}");
    assert!(
        explained.contains(&missing_view_member("Vec<i8>")),
        "{explained}"
    );
}

#[test]
fn built_in_view_rejections_remain_informational() {
    let built_in = microscope_engine::built_in_views()
        .into_iter()
        .next()
        .expect("a built-in view");
    let mut check = view_check_examples();
    for ty in Arc::make_mut(&mut check.types) {
        for candidate in Arc::make_mut(&mut ty.candidates) {
            candidate.view = Arc::clone(&built_in);
        }
    }
    assert!(!view_check(&check, Renderer::new(false)).1);
}

#[test]
fn view_cause_groups_type_operands_but_keeps_expressions_and_targets() {
    for message in [
        "line 4: `shared`: `shared` is not a pointer; its type is `*const Inner<T>`",
        "line 4: `let chan`: `chan`: record type 'Env<T>' has no member named 'chan'",
        "line 4: `shared as usize`: `*const Inner<T>` cannot be converted to `u64` by value",
    ] {
        let key = view_cause(message, "Root<T>");
        assert_eq!(key, view_cause(&message.replace("<T>", "<U>"), "Root<U>"));
        assert_ne!(
            key,
            view_cause(
                &message.replace("shared", "other").replace("chan", "other"),
                "Root<T>"
            )
        );
    }
    assert_ne!(
        view_cause(
            "line 4: `p`: `A` cannot be converted to `u64` by value",
            "A"
        ),
        view_cause(
            "line 4: `p`: `B` cannot be converted to `i64` by value",
            "B"
        )
    );
}

fn memory_read(address: u64, bytes: Vec<u8>, requested: u64, width: PointerWidth) -> MemoryRead {
    let next_address = address + bytes.len() as u64;
    MemoryRead {
        revision: 4,
        stop_id: microscope_engine::StopId::new(3),
        target: microscope_engine::TargetDescription {
            architecture: microscope_engine::Architecture::X86_64,
            os: microscope_engine::TargetOs::Linux,
            byte_order: ByteOrder::Little,
            pointer_width: width,
        },
        address: microscope_engine::VirtualAddress::new(address),
        requested,
        completion: if bytes.len() as u64 == requested {
            MemoryReadCompletion::Complete
        } else {
            MemoryReadCompletion::Incomplete {
                next_address: microscope_engine::VirtualAddress::new(next_address),
                reason: microscope_engine::MemoryReadUnavailableReason::Inaccessible,
            }
        },
        bytes: bytes.into(),
    }
}

#[test]
fn runtime_breakpoint_waits_show_their_reason_and_partial_native_placement() {
    let location = BreakpointLocation::Managed(microscope_engine::ManagedLocation {
        runtime: microscope_engine::RuntimeId::new(1),
        place: ManagedPlace::Line {
            path: "app.scripted".into(),
            line: 3,
        },
    });
    let mut breakpoint = Breakpoint {
        id: microscope_engine::BreakpointId::new(1),
        spec: microscope_engine::BreakpointSpec::Source {
            path: "app.scripted".into(),
            line: LineNumber::new(3).expect("line"),
        },
        locations: Arc::from([microscope_engine::ResolvedBreakpointLocation {
            location: location.clone(),
            code_instances: Arc::from([]),
            library: None,
        }]),
        pending_locations: Arc::from([microscope_engine::PendingBreakpointLocation {
            location,
            reason: "the runtime's tool IDs are occupied".into(),
        }]),
        pending_reason: None,
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    };
    let renderer = Renderer::new(false);
    let shown = super::breakpoint(&breakpoint, &[], renderer);
    assert!(shown.contains("tool IDs are occupied"), "{shown}");
    assert!(!shown.contains("until a module"), "{shown}");
    let table = super::breakpoints(&[(&breakpoint, Vec::new())], renderer);
    assert!(table.contains("tool IDs are occupied"), "{table}");

    let reason_only = microscope_engine::Breakpoint {
        locations: Arc::from([]),
        pending_locations: Arc::from([]),
        pending_reason: Some(
            "the Python frames cannot be read: CPython 3.16.0 is not supported".into(),
        ),
        ..breakpoint.clone()
    };
    let shown_reason = super::breakpoint(&reason_only, &[], renderer);
    assert!(
        shown_reason.contains("CPython 3.16.0 is not supported"),
        "{shown_reason}"
    );
    assert!(!shown_reason.contains("until a module"), "{shown_reason}");

    let location = BreakpointLocation::Virtual(VirtualAddress::new(0x1234));
    let native = microscope_engine::ResolvedBreakpointLocation {
        location: location.clone(),
        code_instances: Arc::from([]),
        library: None,
    };
    let mut locations = breakpoint.locations.to_vec();
    locations.push(native);
    breakpoint.locations = locations.into();
    let placed = Placed {
        location,
        function: None,
        source: None,
        module: None,
    };
    let shown = super::breakpoint(&breakpoint, &[placed], renderer);
    assert!(
        shown.contains("0x1234") && shown.contains("tool IDs are occupied"),
        "{shown}"
    );
}

#[test]
fn generated_help_lists_every_command_and_shows_usage_only_for_arguments() {
    let renderer = Renderer::new(false);
    let overview = help(&BTreeMap::new(), renderer, |_| true);
    for command in COMMANDS {
        let row = overview
            .lines()
            .find(|line| line.split_whitespace().next() == Some(command.name))
            .unwrap_or_else(|| panic!("missing {}:\n{overview}", command.name));
        assert!(row.ends_with(command.summary), "{row}");
        let words = row
            .split_whitespace()
            .map(|word| word.trim_end_matches(','))
            .collect::<Vec<_>>();
        for alias in aliases(command) {
            assert!(words.contains(&alias), "{alias} in {row}");
        }

        let detail = command_help(command, renderer);
        assert!(detail.contains(command.summary));
        assert_eq!(detail.contains("\n  usage:"), command.takes_arguments());
    }
}

#[test]
fn memory_reads_render_canonical_hex_ascii_rows_and_partial_outcomes() {
    let bytes = vec![
        0x20, 0x21, 0x7e, 0x7f, 0x41, 0x00, 0xff, 0x5a, 8, 9, 10, 11, 12, 13, 14, 15, 0x61, 0x62,
        0x63,
    ];
    assert_eq!(
        super::memory_read(
            &memory_read(0x1003, bytes, 20, PointerWidth::Bits64),
            Renderer::new(false)
        ),
        concat!(
            "0x0000000000001003: 20 21 7e 7f 41 00 ff 5a  08 09 0a 0b 0c 0d 0e 0f  | !~.A..Z........|\n",
            "0x0000000000001013: 61 62 63                                          |abc             |\n",
            "<incomplete: memory inaccessible at 0x0000000000001016; read 19 of 20 bytes>"
        )
    );
    assert_eq!(
        super::memory_read(
            &memory_read(1, Vec::new(), 8, PointerWidth::Bits32),
            Renderer::new(false)
        ),
        "<incomplete: memory inaccessible at 0x00000001; read 0 of 8 bytes>"
    );
}

#[test]
fn largest_cli_memory_read_fits_the_output_budget_with_color() {
    let size = super::super::commands::MAX_HEX_DUMP_BYTES;
    let bytes = vec![0; usize::try_from(size).expect("test size fits usize")];
    let read = memory_read(0x1000, bytes, size, PointerWidth::Bits64);
    let rendered = super::memory_read(&read, Renderer::new(true));
    assert!(rendered.len() <= value::OUTPUT_LIMIT);
    assert!(!rendered.contains(value::OUTPUT_TRUNCATION_MARKER));
    assert_eq!(rendered.lines().count(), 512);
}

#[test]
fn break_help_documents_js_function_prefix() {
    let renderer = Renderer::new(false);
    let break_spec = COMMANDS
        .iter()
        .find(|spec| spec.command == Command::Break)
        .expect("break command spec");
    let detail = command_help(break_spec, renderer);
    assert!(
        detail.contains("js:NAME"),
        "break help should document the js:NAME prefix:\n{detail}"
    );
}

#[test]
fn unbound_breakpoints_warns_only_for_enabled_unbound_breakpoints() {
    let renderer = Renderer::new(false);
    let bound_native = microscope_engine::Breakpoint {
        id: microscope_engine::BreakpointId::new(1),
        spec: microscope_engine::BreakpointSpec::Function("main".into()),
        enabled: true,
        temporary: false,
        condition: None,
        hit_condition: None,
        log_message: None,
        hit_count: 0,
        locations: Arc::from([microscope_engine::ResolvedBreakpointLocation {
            location: BreakpointLocation::Virtual(VirtualAddress::new(0x1000)),
            code_instances: Arc::from([]),
            library: None,
        }]),
        pending_locations: Arc::from([]),
        pending_reason: None,
    };
    let disabled_unbound = microscope_engine::Breakpoint {
        id: microscope_engine::BreakpointId::new(2),
        spec: microscope_engine::BreakpointSpec::Function("disabled_fn".into()),
        enabled: false,
        temporary: false,
        condition: None,
        hit_condition: None,
        log_message: None,
        hit_count: 0,
        locations: Arc::from([]),
        pending_locations: Arc::from([]),
        pending_reason: None,
    };
    assert_eq!(
        super::unbound_breakpoints(&[bound_native.clone(), disabled_unbound.clone()], renderer),
        None
    );

    let unresolved = microscope_engine::Breakpoint {
        id: microscope_engine::BreakpointId::new(3),
        spec: microscope_engine::BreakpointSpec::Function("leaf".into()),
        enabled: true,
        temporary: false,
        condition: None,
        hit_condition: None,
        log_message: None,
        hit_count: 0,
        locations: Arc::from([]),
        pending_locations: Arc::from([]),
        pending_reason: None,
    };
    let managed = BreakpointLocation::Managed(microscope_engine::ManagedLocation {
        runtime: microscope_engine::RuntimeId::new(1),
        place: microscope_engine::ManagedPlace::Line {
            path: Arc::from("app.cjs"),
            line: 999,
        },
    });
    let unbound_js = microscope_engine::Breakpoint {
        id: microscope_engine::BreakpointId::new(4),
        spec: microscope_engine::BreakpointSpec::Source {
            path: PathBuf::from("app.cjs"),
            line: microscope_engine::LineNumber::new(999).expect("line"),
        },
        enabled: true,
        temporary: false,
        condition: None,
        hit_condition: None,
        log_message: None,
        hit_count: 0,
        locations: Arc::from([microscope_engine::ResolvedBreakpointLocation {
            location: managed.clone(),
            code_instances: Arc::from([]),
            library: None,
        }]),
        pending_locations: Arc::from([microscope_engine::PendingBreakpointLocation {
            location: managed,
            reason: Arc::from("no script by that name has loaded yet"),
        }]),
        pending_reason: None,
    };

    let warning = super::unbound_breakpoints(
        &[bound_native, disabled_unbound, unresolved, unbound_js],
        renderer,
    )
    .expect("unbound breakpoints should warn");
    assert!(warning.contains("breakpoints never bound"), "{warning}");
    assert!(warning.contains("breakpoint 3 (leaf)"), "{warning}");
    assert!(
        warning.contains("breakpoint 4 (app.cjs:999)")
            && warning.contains("no script by that name has loaded yet"),
        "{warning}"
    );
    assert!(!warning.contains("breakpoint 1"), "{warning}");
    assert!(!warning.contains("breakpoint 2"), "{warning}");
}

#[test]
fn task_group_truncates_large_id_lists() {
    let renderer = Renderer::new(false);
    let small: Vec<u64> = (1..=5).collect();
    assert_eq!(
        super::task_group("task", "worker at app.py:10", &small, renderer),
        "5 tasks in worker at app.py:10: 1, 2, 3, 4, 5"
    );

    let many: Vec<u64> = (1..=5000).collect();
    let output = super::task_group("task", "worker at app.py:10", &many, renderer);
    assert_eq!(
        output,
        "5000 tasks in worker at app.py:10: 1, 2, 3, 4, 5, 6, 7, 8, ... (+4992 more)"
    );
    assert!(output.len() < 120, "{output}");
}

#[test]
fn a_backtrace_says_why_it_ended_only_when_callers_are_missing() {
    use microscope_engine::{Backtrace, ExecutionContext, ThreadId, UnwindTermination};

    let shown = |termination| {
        let trace = Backtrace {
            context: ExecutionContext::Thread(ThreadId::new(1)),
            frames: Arc::from([]),
            termination,
            unfollowed: Arc::from([]),
        };
        let images = std::collections::BTreeMap::new();
        super::backtrace(&trace, 0, None, None, &images, false, Renderer::new(false))
    };

    assert_eq!(shown(UnwindTermination::Complete), "");
    assert_eq!(
        shown(UnwindTermination::DepthLimit),
        "unwind stopped: unwind depth limit reached"
    );
}
