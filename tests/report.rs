#[path = "../src/cli/profile/report.rs"]
mod report;

use microscope::profiler::{Granularity, Look, Profile, Source, SourceFrame};

const fn options() -> report::Options<'static> {
    report::Options {
        tree: false,
        limit: 20,
        min_percent: 0.0,
        granularity: Granularity::Function,
        source: Source::Samples,
        look: Look::Native,
        focus: None,
        invert: false,
        reshapes: &[],
        threads: None,
        base_threads: None,
    }
}

fn fixture(unit: &str, paths: &[(&[(&str, u32)], u64)]) -> Profile {
    let paths: Vec<(Vec<SourceFrame<'_>>, u64)> = paths
        .iter()
        .map(|&(path, weight)| {
            let frames = path
                .iter()
                .map(|&(name, line)| {
                    let (name, file) = name.split_once('@').unwrap_or((name, "fixture.c"));
                    (name, file, line)
                })
                .collect();
            (frames, weight)
        })
        .collect();
    let stacks: Vec<(&[SourceFrame<'_>], u64)> = paths
        .iter()
        .map(|(frames, weight)| (frames.as_slice(), *weight))
        .collect();
    Profile::of_stacks(unit, &stacks)
}

fn render(current: &Profile, base: Option<&Profile>, options: &report::Options<'_>) -> String {
    let mut out = Vec::new();
    report::write(current, base, options, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn rows(text: &str) -> Vec<Vec<&str>> {
    text.lines()
        .map(|line| line.split_whitespace().collect())
        .collect()
}

#[test]
fn report_diff_uses_absolute_own_costs_and_keeps_added_and_removed_functions() {
    let base = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("leaf", 2)], 3_000_000_000),
            (&[("main", 1), ("removed", 3)], 1_000_000_000),
        ],
    );
    let current = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("added", 4)], 500_000_000),
            (&[("main", 1), ("leaf", 2)], 1_000_000_000),
        ],
    );
    let text = render(&current, Some(&base), &options());
    assert!(text.contains("Total: 4.000 s → 1.500 s (-62.5%)"), "{text}");
    let rows = rows(&text);
    for expected in [
        vec!["3.000", "s", "1.000", "s", "-2.000", "s", "-66.7%", "leaf"],
        vec!["1.000", "s", "0.000", "s", "-1.000", "s", "gone", "removed"],
        vec!["0.000", "s", "0.500", "s", "+0.500", "s", "new", "added"],
    ] {
        assert!(rows.contains(&expected), "{text}");
    }
    assert!(
        !rows.iter().any(|row| row.last() == Some(&"main")),
        "{text}"
    );
    assert!(text.find("leaf\n") < text.find("removed\n"), "{text}");
    let mut limited = options();
    limited.limit = 1;
    let text = render(&current, Some(&base), &limited);
    assert!(
        text.contains("leaf\n") && !text.contains("removed\n"),
        "{text}"
    );
}

#[test]
fn report_diff_lines_match_names_across_different_key_orders() {
    let base = fixture(
        "executions",
        &[(&[("leaf", 10)], 30), (&[("leaf", 20)], 10)],
    );
    let current = fixture("executions", &[(&[("leaf", 20)], 25), (&[("leaf", 10)], 5)]);
    let mut options = options();
    options.granularity = Granularity::Line;
    let text = render(&current, Some(&base), &options);
    assert!(text.contains("fixture.c:10"), "{text}");
    assert!(text.contains("fixture.c:20"), "{text}");
    assert!(text.contains("-25 executions"), "{text}");
    assert!(text.contains("+15 executions"), "{text}");
    assert!(text.contains("-83.3%"), "{text}");
    assert!(text.contains("+150.0%"), "{text}");
}

#[test]
fn report_diff_tree_matches_paths_and_keeps_removed_branches() {
    let base = fixture(
        "executions",
        &[
            (&[("main", 1), ("a", 2), ("leaf", 4)], 30),
            (&[("main", 1), ("b", 3), ("leaf", 4)], 10),
        ],
    );
    let current = fixture("executions", &[(&[("main", 1), ("a", 2), ("leaf", 4)], 10)]);
    let mut options = options();
    options.tree = true;
    let text = render(&current, Some(&base), &options);
    assert_eq!(
        text.lines().filter(|line| line.ends_with("leaf")).count(),
        2,
        "{text}"
    );
    assert!(text.contains("    leaf"), "{text}");
    assert!(text.contains("-30 executions"), "{text}");
    assert!(text.contains("-20 executions"), "{text}");
    assert!(text.contains("-10 executions"), "{text}");
    options.min_percent = 30.0;
    let text = render(&current, Some(&base), &options);
    assert!(!text.lines().any(|line| line.ends_with("  b")), "{text}");
}

#[test]
fn report_diff_refuses_mismatched_units_without_printing_a_table() {
    let base = fixture("executions", &[(&[("leaf", 1)], 10)]);
    let current = fixture("nanoseconds", &[(&[("leaf", 1)], 10)]);
    let mut out = Vec::new();
    let error = report::write(&current, Some(&base), &options(), &mut out).unwrap_err();
    assert!(
        error.to_string().contains("nanoseconds") && error.to_string().contains("executions"),
        "{error}"
    );
    assert!(out.is_empty());
}

#[test]
fn report_focus_leaf_has_two_callers_and_no_callees() {
    let profile = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("a", 2), ("leaf", 4)], 3_000_000_000),
            (&[("main", 1), ("b", 3), ("leaf", 4)], 1_000_000_000),
            (&[("unrelated", 5)], 2_000_000_000),
        ],
    );
    let mut options = options();
    options.focus = Some("leaf");
    let text = render(&profile, None, &options);
    assert!(text.contains("Total: 4.000 s"), "{text}");
    assert!(text.contains("Own: 4.000 s"), "{text}");
    assert!(rows(&text).contains(&vec!["3.000", "s", "a"]), "{text}");
    assert!(rows(&text).contains(&vec!["1.000", "s", "b"]), "{text}");
    assert!(
        text.contains("Callees (outermost occurrence):\n  (none)"),
        "{text}"
    );
    assert!(!text.contains("unrelated"), "{text}");
}

#[test]
fn report_focus_tree_merges_paths_without_changing_recursive_costs() {
    let profile = fixture(
        "executions",
        &[
            (&[("a", 1), ("f", 2), ("f", 2), ("g", 3)], 30),
            (&[("b", 1), ("f", 2), ("g", 3)], 10),
            (&[("a", 1), ("f", 2)], 5),
            (&[("a", 1), ("f", 2), ("f", 2)], 7),
        ],
    );
    let mut options = options();
    options.focus = Some("f");
    let text = render(&profile, None, &options);
    assert!(text.contains("Total: 52 executions"), "{text}");
    assert!(text.contains("Own: 12 executions"), "{text}");
    let incoming = text
        .split("Callers (outermost occurrence):")
        .nth(1)
        .unwrap()
        .split("Callees")
        .next()
        .unwrap();
    assert!(
        rows(incoming).contains(&vec!["42", "executions", "a"]),
        "{text}"
    );
    assert!(
        rows(incoming).contains(&vec!["10", "executions", "b"]),
        "{text}"
    );
    let outgoing = text
        .split("Callees (outermost occurrence):")
        .nth(1)
        .unwrap();
    assert!(
        rows(outgoing).contains(&vec!["37", "executions", "f"]),
        "{text}"
    );
    assert!(
        rows(outgoing).contains(&vec!["10", "executions", "g"]),
        "{text}"
    );
    options.tree = true;
    let text = render(&profile, None, &options);
    assert!(text.lines().any(|line| line.ends_with("    g")), "{text}");
    assert!(
        !text
            .lines()
            .any(|line| line.ends_with(" a") || line.ends_with(" b")),
        "{text}"
    );
    assert!(text.contains("52 executions"), "{text}");
    assert_eq!(
        text.lines().filter(|line| line.ends_with(" g")).count(),
        2,
        "{text}"
    );
}

#[test]
fn report_focus_missing_and_ambiguous_names_are_errors_with_candidates() {
    let profile = fixture(
        "executions",
        &[(&[("same@a.c", 10)], 30), (&[("same@b.c", 20)], 10)],
    );
    let mut options = options();
    for name in ["sam", "same"] {
        options.focus = Some(name);
        let mut out = Vec::new();
        let error = report::write(&profile, None, &options, &mut out)
            .unwrap_err()
            .to_string();
        assert!(out.is_empty());
        if name == "same" {
            assert!(error.contains("2 things are named same"), "{error}");
            assert!(
                error.contains("same [a.c:1]") && error.contains("same [b.c:1]"),
                "{error}"
            );
        } else {
            assert!(
                error.contains("nothing in the profile is named sam"),
                "{error}"
            );
        }
    }
    options.focus = Some("same [b.c:1]");
    let text = render(&profile, None, &options);
    assert!(text.contains("Total: 10 executions"), "{text}");
    options.granularity = Granularity::Line;
    options.focus = Some("same a.c:10");
    let text = render(&profile, None, &options);
    assert!(text.contains("Total: 30 executions"), "{text}");
}

#[test]
fn report_focus_diff_keeps_zero_for_a_function_missing_from_the_base() {
    let current = fixture("executions", &[(&[("a", 1), ("new", 2)], 10)]);
    let base = fixture("executions", &[(&[("a", 1), ("old", 2)], 20)]);
    let mut options = options();
    options.focus = Some("new");
    options.tree = true;
    let text = render(&current, Some(&base), &options);
    assert!(text.contains("+10 executions"), "{text}");
    assert!(!text.contains(" old") && !text.contains(" a\n"), "{text}");
}

#[test]
fn report_focus_butterfly_compares_each_relation_by_absolute_cost() {
    let base = fixture(
        "executions",
        &[
            (&[("a", 1), ("f", 2), ("g", 3)], 20),
            (&[("b", 1), ("f", 2)], 10),
        ],
    );
    let current = fixture(
        "executions",
        &[
            (&[("b", 1), ("f", 2), ("g", 3)], 5),
            (&[("c", 1), ("f", 2)], 15),
        ],
    );
    let mut options = options();
    options.focus = Some("f");
    let text = render(&current, Some(&base), &options);
    let rows = rows(&text);
    for (before, after, change, percent, name) in [
        ("30", "20", "-10", "-33.3%", "total"),
        ("10", "15", "+5", "+50.0%", "own"),
        ("20", "0", "-20", "gone", "a"),
        ("10", "5", "-5", "-50.0%", "b"),
        ("0", "15", "+15", "new", "c"),
        ("20", "5", "-15", "-75.0%", "g"),
    ] {
        assert!(
            rows.contains(&vec![
                before,
                "executions",
                after,
                "executions",
                change,
                "executions",
                percent,
                name
            ]),
            "{text}"
        );
    }
}

#[test]
fn report_focus_refuses_an_ambiguous_base_before_writing_output() {
    let current = fixture("executions", &[(&[("f", 1)], 10)]);
    let base = fixture(
        "executions",
        &[(&[("f@one.c", 1)], 10), (&[("f@two.c", 1)], 20)],
    );
    let mut options = options();
    options.focus = Some("f");
    let mut out = Vec::new();
    let error = report::write(&current, Some(&base), &options, &mut out).unwrap_err();
    assert!(
        format!("{error:#}").contains("2 things are named f"),
        "{error:#}"
    );
    assert!(out.is_empty());
}

#[test]
fn report_diff_reshapes_both_profiles() {
    let base = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("helper", 2)], 3_000_000_000),
            (
                &[("main", 1), ("walk", 3), ("visit", 4), ("walk", 3)],
                1_000_000_000,
            ),
        ],
    );
    let current = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("helper", 2)], 1_000_000_000),
            (
                &[("main", 1), ("walk", 3), ("visit", 4), ("walk", 3)],
                2_000_000_000,
            ),
            (&[("main", 1), ("added", 5)], 500_000_000),
        ],
    );
    let reshapes = [
        report::Reshape::Merge("helper".into()),
        report::Reshape::Merge("added".into()),
        report::Reshape::Cycles,
    ];
    let text = render(
        &current,
        Some(&base),
        &report::Options {
            reshapes: &reshapes,
            ..options()
        },
    );
    let rows = rows(&text);
    for expected in [
        vec!["3.000", "s", "1.500", "s", "-1.500", "s", "-50.0%", "main"],
        vec!["1.000", "s", "2.000", "s", "+1.000", "s", "+100.0%", "walk"],
    ] {
        assert!(rows.contains(&expected), "{text}");
    }
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.last(), Some(&"helper" | &"visit" | &"added"))),
        "{text}"
    );

    let mut out = Vec::new();
    let missing = [report::Reshape::Drop("nosuch".into())];
    let error = report::write(
        &current,
        Some(&base),
        &report::Options {
            reshapes: &missing,
            ..options()
        },
        &mut out,
    )
    .expect_err("an unknown function");
    assert!(
        error
            .to_string()
            .contains("nothing in the profile is named nosuch"),
        "{error}"
    );
}

#[test]
fn report_collapse_merges_direct_recursion_into_its_first_call() {
    let recursive = fixture(
        "nanoseconds",
        &[
            (
                &[("main", 1), ("walk", 3), ("walk", 3), ("leaf", 6)],
                1_000_000_000,
            ),
            (&[("main", 1), ("walk", 3), ("leaf", 6)], 1_000_000_000),
        ],
    );
    let collapsed = [report::Reshape::Collapse("walk".into())];
    for (reshapes, expected) in [
        (
            &[][..],
            vec![
                vec!["2.000", "s", "0.000", "s", "walk"],
                vec!["1.000", "s", "1.000", "s", "leaf"],
                vec!["1.000", "s", "0.000", "s", "walk"],
                vec!["1.000", "s", "1.000", "s", "leaf"],
            ],
        ),
        (
            &collapsed[..],
            vec![
                vec!["2.000", "s", "0.000", "s", "walk"],
                vec!["2.000", "s", "2.000", "s", "leaf"],
            ],
        ),
    ] {
        let text = render(
            &recursive,
            None,
            &report::Options {
                focus: Some("walk"),
                tree: true,
                reshapes,
                ..options()
            },
        );
        let tree = self::rows(&text)
            .into_iter()
            .skip_while(|row| row.last() != Some(&"function"))
            .skip(1)
            .collect::<Vec<_>>();
        assert_eq!(tree, expected, "{text}");
    }
}

#[test]
fn report_focus_with_lines_matches_all_lines_of_a_function() {
    let profile = fixture(
        "executions",
        &[
            (&[("main", 1), ("work", 10)], 30),
            (&[("main", 1), ("work", 20), ("helper", 40)], 20),
            (&[("main", 1), ("work", 20)], 10),
            (&[("main", 1), ("other", 50)], 40),
        ],
    );

    // Butterfly view with --focus work --lines: combined total/own, per-line own, callers, callees.
    let butterfly = render(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            ..options()
        },
    );
    assert!(butterfly.contains("Focus: work"), "{butterfly}");
    assert!(butterfly.contains("Total: 60 executions"), "{butterfly}");
    assert!(butterfly.contains("Own: 40 executions"), "{butterfly}");
    assert!(butterfly.contains("Lines (own):"), "{butterfly}");
    assert!(
        butterfly.contains("30 executions  work fixture.c:10"),
        "{butterfly}"
    );
    assert!(
        butterfly.contains("10 executions  work fixture.c:20"),
        "{butterfly}"
    );
    assert!(
        butterfly.contains("60 executions  main fixture.c:1"),
        "{butterfly}"
    );
    assert!(
        butterfly.contains("20 executions  helper fixture.c:40"),
        "{butterfly}"
    );

    // Tree view with --focus work --lines --tree.
    let tree = render(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            tree: true,
            ..options()
        },
    );
    assert!(tree.contains("work fixture.c:10"), "{tree}");
    assert!(tree.contains("work fixture.c:20"), "{tree}");
    assert!(tree.contains("helper fixture.c:40"), "{tree}");
    assert!(!tree.contains("other"), "{tree}");

    // Exact single-line focus still selects only that line.
    let single = render(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work fixture.c:10"),
            tree: true,
            ..options()
        },
    );
    assert!(single.contains("Total: 30 executions"), "{single}");
    assert!(single.contains("work fixture.c:10"), "{single}");
    assert!(!single.contains("work fixture.c:20"), "{single}");
}

#[test]
fn report_focus_with_lines_includes_lineless_and_line_attributed_samples() {
    // A sample with no file/line produces a bare KeyKind::Line whose name is "work".
    // Focusing "work" under --lines must include both the lineless sample and line-attributed ones.
    let profile = Profile::of_stacks(
        "executions",
        &[
            (&[("main", "app.c", 1), ("work", "", 0)], 5),
            (&[("main", "app.c", 1), ("work", "app.c", 12)], 25),
            (&[("main", "app.c", 1), ("work", "app.c", 18)], 15),
        ],
    );
    let text = render(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            tree: true,
            ..options()
        },
    );
    assert!(text.contains("Total: 45 executions"), "{text}");
    assert!(text.contains("work app.c:12"), "{text}");
    assert!(text.contains("work app.c:18"), "{text}");
}

#[test]
fn report_focus_with_lines_and_base_diffs_combined_and_tree() {
    let base = fixture(
        "executions",
        &[
            (&[("main", 1), ("work", 10)], 40),
            (&[("main", 1), ("work", 20)], 10),
        ],
    );
    let current = fixture(
        "executions",
        &[
            (&[("main", 1), ("work", 10)], 10),
            (&[("main", 1), ("work", 20)], 20),
        ],
    );
    let text = render(
        &current,
        Some(&base),
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            tree: true,
            ..options()
        },
    );
    assert!(text.contains("Focus: work"), "{text}");
    assert!(text.contains("-20 executions"), "{text}");
    assert!(text.contains("work fixture.c:10"), "{text}");
    assert!(text.contains("work fixture.c:20"), "{text}");
}

#[test]
fn report_focus_with_lines_rejects_ambiguous_distinct_functions() {
    let profile = fixture(
        "executions",
        &[
            (&[("main", 1), ("dup@a.c", 10)], 10),
            (&[("main", 1), ("dup@b.c", 20)], 20),
        ],
    );
    let mut out = Vec::new();
    let error = report::write(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("dup"),
            ..options()
        },
        &mut out,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("2 things are named dup"),
        "{error}"
    );
}

#[test]
fn report_focus_with_lines_handles_reshapes_on_function_names() {
    let profile = fixture(
        "executions",
        &[
            (&[("main", 1), ("work", 10), ("noise", 30)], 15),
            (&[("main", 1), ("work", 10), ("noise", 31)], 5),
            (&[("main", 1), ("work", 20), ("keep", 40)], 30),
        ],
    );
    let reshapes = [report::Reshape::Drop("noise".into())];
    let text = render(
        &profile,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            tree: true,
            reshapes: &reshapes,
            ..options()
        },
    );
    assert!(text.contains("Total: 30 executions"), "{text}");
    assert!(text.contains("keep fixture.c:40"), "{text}");
    assert!(!text.contains("noise"), "{text}");
}

#[test]
fn report_disassembly_renders_costs_source_lines_targets_and_inlined_filter() {
    use microscope::profiler::{CodeBlock, CodeLine, Disassembly, InstructionCost};
    use microscope::{InstructionToken, InstructionTokenKind};

    let tok = |text: &str| {
        vec![InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: text.into(),
        }]
    };
    let line = |function: &str, file: &str, line: u32| CodeLine {
        function: function.to_owned(),
        file: Some(file.to_owned()),
        line,
    };

    let code = Disassembly {
        weight: 100,
        module: "/bin/app".to_owned(),
        blocks: vec![CodeBlock {
            symbol: "outer".to_owned(),
            start_address: 0x1000,
            code_hash: [0; 16],
            instructions: vec![
                InstructionCost {
                    address: 0x1000,
                    tokens: tok("push rbp"),
                    target: None,
                    own: 0,
                    total: 0,
                    lines: vec![line("outer", "app.rs", 10)],
                },
                InstructionCost {
                    address: 0x1004,
                    tokens: tok("add rax, rdx"),
                    target: None,
                    own: 25,
                    total: 25,
                    lines: vec![line("inner", "math.rs", 42), line("outer", "app.rs", 12)],
                },
                InstructionCost {
                    address: 0x1008,
                    tokens: tok("nop"),
                    target: None,
                    own: 0,
                    total: 0,
                    lines: vec![line("outer", "app.rs", 13)],
                },
                InstructionCost {
                    address: 0x100c,
                    tokens: tok("call 0x2000"),
                    target: Some("helper".to_owned()),
                    own: 10,
                    total: 50,
                    lines: vec![line("inner", "math.rs", 45), line("outer", "app.rs", 14)],
                },
            ],
            stopped: None,
        }],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: Some("outer".to_owned()),
    };

    let mut out = Vec::new();
    report::write_disassembly("inner", &code, None, "executions", &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();

    assert!(text.contains("Module: /bin/app"), "{text}");
    assert!(
        text.contains("Symbol: inner (inlined into outer)"),
        "{text}"
    );
    assert!(text.contains("Total: 100 executions"), "{text}");
    assert!(text.contains("<outer>:"), "{text}");
    assert!(text.contains("; math.rs:42 [inner]"), "{text}");
    assert!(
        text.contains("25.00%  25.00%  0x0000000000001004  add rax, rdx"),
        "{text}"
    );
    assert!(text.contains("\n  ...\n"), "{text}");
    assert!(
        text.contains("10.00%  50.00%  0x000000000000100c  call 0x2000  # <helper>"),
        "{text}"
    );
    assert!(!text.contains("push rbp"), "{text}");
    assert!(!text.contains("nop"), "{text}");
}

#[test]
fn report_disassembly_base_matches_by_offset_and_splits_changed_code() {
    use microscope::profiler::{CodeBlock, CodeLine, Disassembly, InstructionCost};
    use microscope::{InstructionToken, InstructionTokenKind};

    let tok = |text: &str| {
        vec![InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: text.into(),
        }]
    };
    let line = |function: &str, file: &str, line: u32| CodeLine {
        function: function.to_owned(),
        file: Some(file.to_owned()),
        line,
    };

    let code = Disassembly {
        weight: 100,
        module: "/bin/app".to_owned(),
        blocks: vec![CodeBlock {
            symbol: "outer".to_owned(),
            start_address: 0x1000,
            code_hash: [0; 16],
            instructions: vec![
                InstructionCost {
                    address: 0x1004,
                    tokens: tok("add rax, rdx"),
                    target: None,
                    own: 25,
                    total: 25,
                    lines: vec![line("inner", "math.rs", 42), line("outer", "app.rs", 12)],
                },
                InstructionCost {
                    address: 0x100c,
                    tokens: tok("call 0x2000"),
                    target: Some("helper".to_owned()),
                    own: 10,
                    total: 50,
                    lines: vec![line("inner", "math.rs", 45), line("outer", "app.rs", 14)],
                },
            ],
            stopped: None,
        }],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: Some("outer".to_owned()),
    };

    // Identical code shifted to a different VA joins by symbol-relative offset.
    let mut base = code.clone();
    base.blocks[0].start_address = 0x5000;
    for instr in &mut base.blocks[0].instructions {
        instr.address += 0x4000;
    }
    base.blocks[0].instructions[0].own = 50;
    let mut diff_out = Vec::new();
    report::write_disassembly("inner", &code, Some(&base), "executions", &mut diff_out).unwrap();
    let diff = String::from_utf8(diff_out).unwrap();
    assert!(
        diff.contains("before") && diff.contains("after") && diff.contains("change"),
        "{diff}"
    );
    assert!(
        diff.contains("50") && diff.contains("25") && diff.contains("-25"),
        "{diff}"
    );
    assert!(!diff.contains("[machine code changed]"), "{diff}");

    // Changed machine code emits separate Before/After sections with absolute time.
    let mut changed = code.clone();
    changed.module = "/bin/app_v1".to_owned();
    changed.blocks[0].code_hash = [1; 16];
    let mut after = code;
    after.module = "/bin/app_v2".to_owned();
    after.blocks[0].code_hash = [2; 16];
    after.weight = 26_000_000;
    after.blocks[0].instructions[0].own = 10_000_000;
    changed.weight = 158_000_000;
    changed.blocks[0].instructions[0].own = 80_000_000;
    let mut split_out = Vec::new();
    report::write_disassembly(
        "inner",
        &after,
        Some(&changed),
        "nanoseconds",
        &mut split_out,
    )
    .unwrap();
    let split = String::from_utf8(split_out).unwrap();
    assert!(split.contains("[machine code changed]"), "{split}");
    assert!(split.contains("Before (/bin/app_v1):"), "{split}");
    assert!(split.contains("After (/bin/app_v2):"), "{split}");
    assert!(split.contains("80.0 ms"), "{split}");
    assert!(split.contains("10.0 ms"), "{split}");
}
