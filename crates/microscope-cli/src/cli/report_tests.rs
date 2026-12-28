use microscope_engine::profiler::{Granularity, Look, Profile, Source, SourceFrame};

use super::profile::{json, report};

const fn options() -> report::Options<'static> {
    report::Options {
        tree: false,
        limit: 20,
        min_percent: 0.0,
        max_depth: None,
        granularity: Granularity::Function,
        source: Source::Samples,
        look: Look::Native,
        focus: None,
        invert: false,
        reshapes: &[],
        threads: None,
        base_threads: None,
        metric: None,
        event: None,
        base_event: None,
        normalize_symbols: true,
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

    // Only a lone caller may be a wrapper that hides the ones worth seeing.
    let hint = "--tree --invert";
    assert!(!text.contains(hint), "{text}");
    options.focus = Some("a");
    let text = render(&profile, None, &options);
    assert!(text.contains(hint), "{text}");
    let text = render(&profile, Some(&profile), &options);
    assert!(!text.contains(hint), "{text}");
    options.focus = Some("main");
    let text = render(&profile, None, &options);
    assert!(!text.contains(hint), "{text}");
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
                vec!["100.00%", "2.000", "s", "0.000", "s", "walk"],
                vec!["50.00%", "1.000", "s", "1.000", "s", "leaf"],
                vec!["50.00%", "1.000", "s", "0.000", "s", "walk"],
                vec!["50.00%", "1.000", "s", "1.000", "s", "leaf"],
            ],
        ),
        (
            &collapsed[..],
            vec![
                vec!["100.00%", "2.000", "s", "0.000", "s", "walk"],
                vec!["100.00%", "2.000", "s", "2.000", "s", "leaf"],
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
    use microscope_engine::profiler::{
        CodeBlock, CodeLine, Disassembly, InstructionCost, InstructionWeights,
    };
    use microscope_engine::{InstructionToken, InstructionTokenKind};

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
        weights: InstructionWeights::Sampled,
    };

    let mut out = Vec::new();
    report::write_disassembly(
        "inner",
        &code,
        None,
        "executions",
        report::DisassemblyOptions::default(),
        &mut out,
    )
    .unwrap();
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
    use microscope_engine::profiler::{
        CodeBlock, CodeLine, Disassembly, InstructionCost, InstructionWeights,
    };
    use microscope_engine::{InstructionToken, InstructionTokenKind};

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
        weights: InstructionWeights::Sampled,
    };

    // Identical code shifted to a different VA joins by symbol-relative offset.
    let mut base = code.clone();
    base.blocks[0].start_address = 0x5000;
    for instr in &mut base.blocks[0].instructions {
        instr.address += 0x4000;
    }
    base.blocks[0].instructions[0].own = 50;
    let mut diff_out = Vec::new();
    report::write_disassembly(
        "inner",
        &code,
        Some(&base),
        "executions",
        report::DisassemblyOptions::default(),
        &mut diff_out,
    )
    .unwrap();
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
        report::DisassemblyOptions::default(),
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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "integration test covers min-percent pruning, max-depth, and inverted/forward trees"
)]
fn focused_inverted_tree_prunes_below_min_percent_with_summary_and_max_depth() {
    let profile = fixture(
        "nanoseconds",
        &[
            // Unrelated work so focus is a subset of total profile time.
            (&[("main", 1), ("other_work", 2)], 1_000_000_000),
            // Hot caller of memcpy: 950 ms of 1000 ms focus (95% of focus).
            (
                &[("_start", 1), ("main", 2), ("hot_copy", 3), ("memcpy", 4)],
                950_000_000,
            ),
            // 10 cold callers of memcpy: 5 ms each (0.5% of focus each, 5% combined).
            (&[("main", 2), ("cold_0", 10), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_1", 11), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_2", 12), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_3", 13), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_4", 14), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_5", 15), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_6", 16), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_7", 17), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_8", 18), ("memcpy", 4)], 5_000_000),
            (&[("main", 2), ("cold_9", 19), ("memcpy", 4)], 5_000_000),
        ],
    );

    let text = render(
        &profile,
        None,
        &report::Options {
            focus: Some("memcpy"),
            tree: true,
            invert: true,
            min_percent: 5.0,
            ..options()
        },
    );
    assert!(text.contains("Total: 1.000 s (50.0% of total)"), "{text}");
    assert!(text.contains("hot_copy"), "{text}");
    for i in 0..10 {
        assert!(
            !text.contains(&format!("cold_{i}")),
            "cold_{i} should be pruned below 5%: {text}"
        );
    }
    assert!(
        text.contains("... (10 other callers < 5%, total 0.050 s)"),
        "{text}"
    );

    // --max-depth 1 shows memcpy (depth 0) and hot_copy (depth 1), hiding main/start.
    let capped = render(
        &profile,
        None,
        &report::Options {
            focus: Some("memcpy"),
            tree: true,
            invert: true,
            min_percent: 5.0,
            max_depth: Some(1),
            ..options()
        },
    );
    assert!(capped.contains("hot_copy"), "{capped}");
    assert!(!capped.contains("main"), "{capped}");
    assert!(!capped.contains("_start"), "{capped}");
    assert!(
        capped.contains("1 caller hidden by --max-depth 1"),
        "{capped}"
    );

    // --max-depth 0 shows only the focused root plus its hidden-callers summary.
    let zero_depth = render(
        &profile,
        None,
        &report::Options {
            focus: Some("memcpy"),
            tree: true,
            invert: true,
            max_depth: Some(0),
            ..options()
        },
    );
    assert!(zero_depth.contains("memcpy"), "{zero_depth}");
    assert!(!zero_depth.contains("hot_copy"), "{zero_depth}");
    assert!(
        zero_depth.contains("11 callers hidden by --max-depth 0"),
        "{zero_depth}"
    );

    // Non-inverted forward focus tree prunes callees with fractional threshold and "callees" label.
    let forward_profile = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("entry", 2), ("big_callee", 3)], 980_000_000),
            (&[("main", 1), ("entry", 2), ("tiny_a", 4)], 10_000_000),
            (&[("main", 1), ("entry", 2), ("tiny_b", 5)], 10_000_000),
        ],
    );
    let forward = render(
        &forward_profile,
        None,
        &report::Options {
            focus: Some("entry"),
            tree: true,
            min_percent: 2.5,
            ..options()
        },
    );
    assert!(forward.contains("big_callee"), "{forward}");
    assert!(!forward.contains("tiny_a"), "{forward}");
    assert!(!forward.contains("tiny_b"), "{forward}");
    assert!(
        forward.contains("... (2 other callees < 2.5%, total 0.020 s)"),
        "{forward}"
    );

    // Multiple roots (--lines) prune small roots with "other roots" summary.
    let multi_root = fixture(
        "executions",
        &[
            (&[("main", 1), ("work", 10)], 98),
            (&[("main", 1), ("work", 20)], 1),
            (&[("main", 1), ("work", 30)], 1),
        ],
    );
    let multi = render(
        &multi_root,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            tree: true,
            min_percent: 5.0,
            ..options()
        },
    );
    assert!(multi.contains("work fixture.c:10"), "{multi}");
    assert!(!multi.contains("work fixture.c:20"), "{multi}");
    assert!(
        multi.contains("... (2 other roots < 5%, total 2 executions)"),
        "{multi}"
    );

    // compared_tree respects max_depth.
    let diff_capped = render(
        &forward_profile,
        Some(&forward_profile),
        &report::Options {
            focus: Some("entry"),
            tree: true,
            max_depth: Some(0),
            ..options()
        },
    );
    assert!(diff_capped.contains("entry"), "{diff_capped}");
    assert!(!diff_capped.contains("big_callee"), "{diff_capped}");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies zero-sample filtering, ranking, and all focus selector forms"
)]
fn focus_filters_out_zero_sample_lambdas_ranks_by_cost_and_accepts_selectors() {
    let profile = fixture(
        "executions",
        &[
            (
                &[("main", 1), ("alpha_work::operator()@lambda.cpp", 128)],
                70,
            ),
            (
                &[("main", 1), ("beta_work::operator()@lambda.cpp", 139)],
                30,
            ),
            // Zero-sample cold lambda that must NOT pollute `--focus 'operator()'`.
            (&[("main", 1), ("cold_unused::operator()@cold.cpp", 50)], 0),
        ],
    );

    let mut out = Vec::new();
    let err = report::write(
        &profile,
        None,
        &report::Options {
            focus: Some("operator()"),
            ..options()
        },
        &mut out,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("2 things are named operator()"), "{err}");
    assert!(
        err.contains("1 other matching symbol had 0 samples"),
        "{err}"
    );
    assert!(!err.contains("cold_unused"), "{err}");
    let alpha_pos = err.find("alpha_work::operator()").expect("alpha listed");
    let beta_pos = err.find("beta_work::operator()").expect("beta listed");
    assert!(
        alpha_pos < beta_pos,
        "must rank hotter lambda first:\n{err}"
    );

    // Copy-pasteable selector works directly back in --focus.
    let focused = render(
        &profile,
        None,
        &report::Options {
            focus: Some("beta_work::operator()"),
            ..options()
        },
    );
    assert!(focused.contains("Total: 30 executions"), "{focused}");

    // file:line and name@file:line selectors both resolve uniquely.
    let by_loc = render(
        &profile,
        None,
        &report::Options {
            focus: Some("lambda.cpp:128"),
            ..options()
        },
    );
    assert!(by_loc.contains("Total: 70 executions"), "{by_loc}");

    let by_at = render(
        &profile,
        None,
        &report::Options {
            focus: Some("operator()@lambda.cpp:139"),
            ..options()
        },
    );
    assert!(by_at.contains("Total: 30 executions"), "{by_at}");

    // With --base, resolving a short suffix on current must match the same
    // function in base rather than silently comparing alpha against beta.
    let current_only_alpha = fixture(
        "executions",
        &[
            (
                &[("main", 1), ("alpha_work::operator()@lambda.cpp", 128)],
                50,
            ),
            (&[("main", 1), ("beta_work::operator()@lambda.cpp", 139)], 0),
        ],
    );
    let base_only_beta = fixture(
        "executions",
        &[
            (
                &[("main", 1), ("alpha_work::operator()@lambda.cpp", 128)],
                0,
            ),
            (
                &[("main", 1), ("beta_work::operator()@lambda.cpp", 139)],
                40,
            ),
        ],
    );
    let diff = render(
        &current_only_alpha,
        Some(&base_only_beta),
        &report::Options {
            focus: Some("operator()"),
            ..options()
        },
    );
    // alpha_work::operator() had 0 in base and 50 in current (NOT 40 -> 50!).
    let focus_section = diff.split("Focus:").nth(1).unwrap_or(&diff);
    assert!(
        focus_section.contains("0 executions")
            && focus_section.contains("50 executions")
            && focus_section.contains("new"),
        "{diff}"
    );
    assert!(!focus_section.contains("40 executions"), "{diff}");
}

#[test]
fn ambiguous_focus_caps_candidates_to_limit() {
    let mut owned_names = Vec::new();
    for i in 0..30 {
        owned_names.push(format!("fn_{i:02}::operator()@lambdas.cpp"));
    }
    let stacks: Vec<(Vec<(&str, u32)>, u64)> = owned_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let line = 100 + u32::try_from(i).expect("index fits u32");
            (vec![("main", 1), (name.as_str(), line)], (30 - i) as u64)
        })
        .collect();
    let stack_refs: Vec<(&[(&str, u32)], u64)> = stacks
        .iter()
        .map(|(frames, weight)| (frames.as_slice(), *weight))
        .collect();
    let profile = fixture("executions", &stack_refs);

    let mut out = Vec::new();
    let err = report::write(
        &profile,
        None,
        &report::Options {
            focus: Some("operator()"),
            limit: 5,
            ..options()
        },
        &mut out,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("30 things are named operator()"), "{err}");
    assert!(err.contains("fn_00::operator()"), "{err}");
    assert!(err.contains("fn_04::operator()"), "{err}");
    assert!(!err.contains("fn_05::operator()"), "{err}");
    assert!(
        err.contains("... and 25 more (pass --limit 30 to see all)"),
        "{err}"
    );
}

fn pmu_profile(
    unit: &str,
    stacks: &[(&[(&str, u32)], u64)],
    pmu_cycles: Option<u64>,
    pmu_instructions: Option<u64>,
) -> Profile {
    let base = fixture(unit, stacks);
    let mut settings: Vec<(&str, String)> = Vec::new();
    if let Some(cycles) = pmu_cycles {
        settings.push(("pmu cycles", cycles.to_string()));
    }
    if let Some(instructions) = pmu_instructions {
        settings.push(("pmu instructions", instructions.to_string()));
    }
    let refs: Vec<(&str, &str)> = settings.iter().map(|(k, v)| (*k, v.as_str())).collect();
    base.with_settings(&refs)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers cycles/instructions scaling, cross-event diffs, and error guards"
)]
fn metric_cycles_and_instructions_normalize_clock_drift() {
    // Same work run at 5.0 GHz (100 ms) vs 3.33 GHz (150 ms): identical cycles & instructions.
    let fast = pmu_profile(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 80_000_000),
            (&[("main", 1), ("setup", 20)], 20_000_000),
        ],
        Some(500_000_000),
        Some(1_000_000_000),
    );
    let slow = pmu_profile(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 120_000_000),
            (&[("main", 1), ("setup", 20)], 30_000_000),
        ],
        Some(500_000_000),
        Some(1_000_000_000),
    );

    let time_diff = render(&slow, Some(&fast), &options());
    assert!(time_diff.contains("+50.0%"), "{time_diff}");

    let cycle_diff = render(
        &slow,
        Some(&fast),
        &report::Options {
            metric: Some(report::Metric::Cycles),
            ..options()
        },
    );
    assert!(
        cycle_diff.contains("Total: 500,000,000 cycles → 500,000,000 cycles (+0.0%)"),
        "{cycle_diff}"
    );
    assert!(
        cycle_diff.contains("400,000,000 cycles  400,000,000 cycles"),
        "{cycle_diff}"
    );
    assert!(!cycle_diff.contains("+50.0%"), "{cycle_diff}");

    let insn_diff = render(
        &slow,
        Some(&fast),
        &report::Options {
            metric: Some(report::Metric::Instructions),
            ..options()
        },
    );
    assert!(
        insn_diff
            .contains("Total: 1,000,000,000 instructions → 1,000,000,000 instructions (+0.0%)"),
        "{insn_diff}"
    );
    assert!(
        insn_diff.contains("800,000,000 instructions  800,000,000 instructions"),
        "{insn_diff}"
    );

    // Cross-event diff: native `--event cycles` vs `cpu-clock`+PMU via `--metric cycles`.
    let native_cycles = pmu_profile(
        "cycles",
        &[
            (&[("main", 1), ("work", 10)], 400_000_000),
            (&[("main", 1), ("setup", 20)], 100_000_000),
        ],
        None,
        None,
    );
    let cross = render(
        &native_cycles,
        Some(&fast),
        &report::Options {
            metric: Some(report::Metric::Cycles),
            ..options()
        },
    );
    assert!(
        cross.contains("Total: 500,000,000 cycles → 500,000,000 cycles (+0.0%)"),
        "{cross}"
    );

    // Missing PMU counters and --waits conflicts return clear errors.
    let no_pmu = fixture(
        "nanoseconds",
        &[(&[("main", 1), ("work", 10)], 100_000_000)],
    );
    let mut buf = Vec::new();
    let err = report::write(
        &no_pmu,
        Some(&fast),
        &report::Options {
            metric: Some(report::Metric::Cycles),
            ..options()
        },
        &mut buf,
    )
    .expect_err("missing PMU cycles should error");
    assert!(err.to_string().contains("cycle"), "{err}");

    let waits_err = report::write(
        &fast,
        None,
        &report::Options {
            focus: Some("work"),
            source: Source::Waits,
            metric: Some(report::Metric::Cycles),
            ..options()
        },
        &mut buf,
    )
    .expect_err("--metric cycles with --waits should error");
    assert!(waits_err.to_string().contains("--waits"), "{waits_err}");

    // Non-time units (e.g. executions / page-faults) must not be scaled by PMU cycles.
    let faults = pmu_profile(
        "faults",
        &[(&[("main", 1), ("work", 10)], 500)],
        Some(500_000_000),
        Some(1_000_000_000),
    );
    let non_time_err = report::write(
        &faults,
        Some(&fast),
        &report::Options {
            metric: Some(report::Metric::Cycles),
            ..options()
        },
        &mut buf,
    )
    .expect_err("--metric cycles on faults profile should error");
    assert!(
        non_time_err.to_string().contains("faults"),
        "{non_time_err}"
    );
}

#[test]
fn rewrite_symbol_pairs_renamed_kernels_in_diff() {
    let before = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("bun::N_AVX2::Measure", 10)], 29_000_000),
            (&[("main", 1), ("overlap<true, false>", 20)], 50_000_000),
        ],
    );
    let after = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("bun::N_AVX3_DL::Measure", 10)], 76_000_000),
            (
                &[("main", 1), ("overlap_avx512<true, false>", 20)],
                25_000_000,
            ),
        ],
    );
    let rules = vec![
        microscope_engine::profiler::SymbolRewrite::parse("N_AVX2::=N_AVX3_DL::")
            .expect("literal rule"),
        microscope_engine::profiler::SymbolRewrite::parse("overlap(_avx512)?<=overlap<")
            .expect("regex rule"),
    ];
    let before_rw = before.with_rewritten_symbols(&rules);
    let after_rw = after.with_rewritten_symbols(&rules);

    let out = render(&after_rw, Some(&before_rw), &options());
    assert!(
        out.contains("0.029 s")
            && out.contains("0.076 s")
            && out.contains("bun::N_AVX3_DL::Measure"),
        "{out}"
    );
    assert!(
        out.contains("0.050 s") && out.contains("0.025 s") && out.contains("overlap<true, false>"),
        "{out}"
    );
    assert!(!out.contains("new") && !out.contains("gone"), "{out}");

    // Rewriting one function into an existing function's name within the
    // SAME profile merges them into a single row (same file/line).
    let combined = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("bun::N_AVX2::Measure", 10)], 30_000_000),
            (&[("main", 1), ("bun::N_AVX3_DL::Measure", 10)], 70_000_000),
        ],
    );
    let merged = combined.with_rewritten_symbols(&rules[..1]);
    let merged_focus = render(
        &merged,
        None,
        &report::Options {
            focus: Some("bun::N_AVX3_DL::Measure"),
            ..options()
        },
    );
    assert!(
        merged_focus.contains("Total: 0.100 s"),
        "expected merged single row with 0.100 s: {merged_focus}"
    );

    // `\=` escapes literal `=` in FROM, and malformed rules error cleanly.
    let eq_rule = microscope_engine::profiler::SymbolRewrite::parse(r"operator\=\==op_eq")
        .expect("escaped ==");
    assert_eq!(eq_rule.apply("Foo::operator=="), "Foo::op_eq");
    assert!(microscope_engine::profiler::SymbolRewrite::parse("no_equals").is_err());
    assert!(microscope_engine::profiler::SymbolRewrite::parse("=empty_from").is_err());
    assert!(microscope_engine::profiler::SymbolRewrite::parse("[bad=to").is_err());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers single, diff, mismatch, and fallback precision cases"
)]
fn disassembly_reports_precision_and_pairs_renamed_base_symbol() {
    use microscope_engine::profiler::{
        CodeBlock, Disassembly, InstructionCost, InstructionWeights, PreciseLevel,
        SamplingPrecision,
    };
    use microscope_engine::{InstructionToken, InstructionTokenKind};

    let tok = |text: &str| {
        vec![InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: text.into(),
        }]
    };
    let make_block = |sym: &str, own: u64, nops: usize| {
        let mut instructions = vec![InstructionCost {
            address: 0x1000,
            tokens: tok("mov rax, [rdi+rax*8]"),
            target: None,
            own,
            total: own,
            lines: Vec::new(),
        }];
        for i in 0..nops {
            instructions.push(InstructionCost {
                address: 0x1004 + i as u64,
                tokens: tok("nop"),
                target: None,
                own: 0,
                total: 0,
                lines: Vec::new(),
            });
        }
        CodeBlock {
            symbol: sym.to_owned(),
            start_address: 0x1000,
            code_hash: [0; 16],
            instructions,
            stopped: None,
        }
    };

    let before = Disassembly {
        module: "/bin/before".to_owned(),
        weight: 200_000_000,
        blocks: vec![
            make_block("N_AVX2::chase", 180_000_000, 2),
            make_block("N_AVX2::chase.cold", 20_000_000, 1),
        ],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: None,
        weights: InstructionWeights::Sampled,
    };
    let after = Disassembly {
        module: "/bin/after".to_owned(),
        weight: 100_000_000,
        blocks: vec![
            make_block("N_AVX3_DL::chase", 90_000_000, 1),
            make_block("N_AVX3_DL::chase.cold", 10_000_000, 1),
        ],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: None,
        weights: InstructionWeights::Sampled,
    };

    // Imprecise header warning + multi-block renamed symbol pairing via --base-symbol.
    let mut out = Vec::new();
    report::write_disassembly(
        "N_AVX3_DL::chase",
        &after,
        Some(&before),
        "cycles",
        report::DisassemblyOptions {
            base_symbol: Some("N_AVX2::chase"),
            precision: Some(SamplingPrecision::Imprecise),
            base_precision: Some(SamplingPrecision::Imprecise),
            exact_ip_samples: None,
            ..report::DisassemblyOptions::default()
        },
        &mut out,
    )
    .expect("write disassembly");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.contains("Base symbol: N_AVX2::chase"), "{text}");
    assert!(text.contains("Instructions: 5 → 4 (-20.0%)"), "{text}");
    assert!(
        text.contains("Sampling precision: imprecise (skid possible"),
        "{text}"
    );
    assert!(
        text.contains("<N_AVX2::chase → N_AVX3_DL::chase>"),
        "{text}"
    );
    assert!(
        text.contains("<N_AVX2::chase.cold → N_AVX3_DL::chase.cold>"),
        "{text}"
    );
    assert!(
        !text.contains("(new)") && !text.contains("(gone)"),
        "{text}"
    );

    // Mismatched precision in diff emits transition and warning.
    let mut mismatch_out = Vec::new();
    report::write_disassembly(
        "N_AVX3_DL::chase",
        &after,
        Some(&before),
        "cycles",
        report::DisassemblyOptions {
            base_symbol: Some("N_AVX2::chase"),
            precision: Some(SamplingPrecision::PreciseIp(PreciseLevel::Three)),
            base_precision: Some(SamplingPrecision::Imprecise),
            exact_ip_samples: Some("98/100"),
            ..report::DisassemblyOptions::default()
        },
        &mut mismatch_out,
    )
    .expect("write mismatched precision disassembly");
    let mismatch = String::from_utf8(mismatch_out).expect("utf8");
    assert!(
        mismatch.contains("Sampling precision: imprecise → precise_ip=3"),
        "{mismatch}"
    );
    assert!(
        mismatch.contains("Warning: sampling precision changed"),
        "{mismatch}"
    );

    // Precise sampling header (AMD IBS dispatch-tagged vs stall-weighted) with exact-IP sample count.
    let mut precise_out = Vec::new();
    report::write_disassembly(
        "N_AVX3_DL::chase",
        &after,
        None,
        "cycles",
        report::DisassemblyOptions {
            base_symbol: None,
            precision: Some(SamplingPrecision::AmdIbs),
            base_precision: None,
            exact_ip_samples: Some("95/100"),
            ..report::DisassemblyOptions::default()
        },
        &mut precise_out,
    )
    .expect("write precise disassembly");
    let precise_text = String::from_utf8(precise_out).expect("utf8");
    assert!(
        precise_text.contains(
            "Sampling precision: precise IP, dispatch-tagged (amd-ibs; exact-IP samples: 95/100; instructions queued behind a stall share counts)"
        ),
        "{precise_text}"
    );
    assert!(
        precise_text.contains("Total: 100,000,000 cycles"),
        "{precise_text}"
    );

    let stalled = Disassembly {
        weights: InstructionWeights::Stalls,
        ..after.clone()
    };
    for (precision, unit) in [
        (SamplingPrecision::AmdIbs, "cycles"),
        (SamplingPrecision::SoftwareClock, "nanoseconds"),
    ] {
        let mut stall_out = Vec::new();
        report::write_disassembly(
            "N_AVX3_DL::chase",
            &stalled,
            None,
            unit,
            report::DisassemblyOptions {
                precision: Some(precision),
                exact_ip_samples: Some("95/100"),
                ..report::DisassemblyOptions::default()
            },
            &mut stall_out,
        )
        .expect("write stall-weighted disassembly");
        let stall_text = String::from_utf8(stall_out).expect("utf8");
        assert!(
            stall_text.contains(
                "Sampling precision: precise (amd-ibs; stall-weighted via tag-to-complete latency; exact-IP samples: 95/100; pass --event cycles for dispatch counts)"
            ),
            "{stall_text}"
        );
    }

    // Software clock and unknown precision wording.
    let mut sw_out = Vec::new();
    report::write_disassembly(
        "N_AVX3_DL::chase",
        &after,
        None,
        "nanoseconds",
        report::DisassemblyOptions {
            base_symbol: None,
            precision: Some(SamplingPrecision::SoftwareClock),
            base_precision: None,
            exact_ip_samples: None,
            ..report::DisassemblyOptions::default()
        },
        &mut sw_out,
    )
    .expect("write software clock disassembly");
    let sw_text = String::from_utf8(sw_out).expect("utf8");
    assert!(
        sw_text.contains("Sampling precision: software timer"),
        "{sw_text}"
    );

    let mut unknown_out = Vec::new();
    report::write_disassembly(
        "N_AVX3_DL::chase",
        &after,
        None,
        "nanoseconds",
        report::DisassemblyOptions::default(),
        &mut unknown_out,
    )
    .expect("write unknown precision disassembly");
    let unknown_text = String::from_utf8(unknown_out).expect("utf8");
    assert!(
        unknown_text.contains("Sampling precision: unknown (precision not recorded)"),
        "{unknown_text}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests single, diff, waits, and filtered JSON schemas"
)]
fn report_json_emits_exact_counters_functions_and_base_diff() {
    use microscope_engine::profiler::pmu_keys;

    let base_raw = Profile::of_stacks(
        "nanoseconds",
        &[
            (&[("main", "app.c", 1), ("work", "app.c", 10)], 400_000_000),
            (
                &[("main", "app.c", 1), ("old_fn", "app.c", 20)],
                100_000_000,
            ),
        ],
    );
    let base = base_raw.with_settings(&[
        ("program", "bench"),
        ("arguments", "[\"bench\",\"--fast\"]"),
        ("weight", "nanoseconds"),
        ("precision", "software-clock"),
        (pmu_keys::CYCLES, "2000000000"),
        (pmu_keys::INSTRUCTIONS, "4000000000"),
        (pmu_keys::BRANCHES, "100000000"),
        (pmu_keys::BRANCH_MISSES, "2000000"),
        (pmu_keys::CACHE_REFERENCES, "50000000"),
        (pmu_keys::CACHE_MISSES, "5000000"),
        (pmu_keys::TOPDOWN_RETIRING, "40.0"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "10.0"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "30.0"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "10.0"),
    ]);

    let after_raw = Profile::of_stacks(
        "nanoseconds",
        &[
            (&[("main", "app.c", 1), ("work", "app.c", 10)], 400_000_000),
            (
                &[("main", "app.c", 1), ("new_fn", "app.c", 30)],
                100_000_000,
            ),
        ],
    );
    let after = after_raw.with_settings(&[
        ("program", "bench"),
        ("arguments", "[\"bench\",\"--fast\"]"),
        ("weight", "nanoseconds"),
        ("precision", "amd-ibs"),
        (pmu_keys::CYCLES, "1600000000"),
        (pmu_keys::INSTRUCTIONS, "4000000000"),
        (pmu_keys::BRANCHES, "100000000"),
        (pmu_keys::BRANCH_MISSES, "1000000"),
        (pmu_keys::CACHE_REFERENCES, "50000000"),
        (pmu_keys::CACHE_MISSES, "4000000"),
        (pmu_keys::TOPDOWN_RETIRING, "50.0"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "5.0"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "25.0"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "15.0"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "10.0"),
    ]);

    let keys = after.keys(Granularity::Function);
    let base_keys = base.keys(Granularity::Function);
    let query = microscope_engine::profiler::Query::default();

    // Single-profile JSON
    let mut single_buf = Vec::new();
    json::write_report(
        &after,
        "bench",
        &keys,
        &query,
        None,
        json::JsonOptions {
            limit: 20,
            current: json::JsonSideMeta {
                symbolized: true,
                ..json::JsonSideMeta::default()
            },
            ..json::JsonOptions::default()
        },
        &mut single_buf,
    )
    .expect("write single json");
    let single: serde_json::Value = serde_json::from_slice(&single_buf).expect("valid json");
    assert_eq!(single["schema_version"], 1);
    assert_eq!(single["hardware_counters"]["cycles"], 1_600_000_000_u64);
    assert_eq!(
        single["hardware_counters"]["instructions"],
        4_000_000_000_u64
    );
    assert_eq!(single["hardware_counters"]["branch_misses"], 1_000_000_u64);
    assert_eq!(single["hardware_counters"]["cache_misses"], 4_000_000_u64);
    assert_eq!(single["hardware_counters"]["topdown"]["retiring"], 50.0);
    assert_eq!(
        single["hardware_counters"]["topdown"]["backend_memory_bound"],
        15.0
    );
    assert_eq!(
        single["hardware_counters"]["topdown"]["backend_cpu_bound"],
        10.0
    );
    assert_eq!(single["metadata"]["program"], "bench");
    assert_eq!(single["metadata"]["command"], "bench --fast");
    assert_eq!(
        single["metadata"]["argv"],
        serde_json::json!(["bench", "--fast"])
    );
    assert_eq!(single["metadata"]["source"], "samples");
    assert_eq!(single["metadata"]["samples"], 2);
    assert_eq!(single["metadata"]["precision"], "amd-ibs");
    assert_eq!(single["metadata"]["symbolized"], true);
    assert!(single["diff"].is_null());
    let funcs = single["functions"].as_array().expect("functions array");
    let first = funcs.first().expect("first function");
    assert_eq!(first["name"], "work");
    assert_eq!(first["own_weight"], 400_000_000_u64);
    assert_eq!(first["own_pct"], 80.0);
    // Nanoseconds-weighted profile scales PMU totals synthetically by time share, so
    // it reports estimated_own_cycles/estimated_own_instructions instead of measured counts.
    assert!(first.get("own_cycles").is_none(), "{first}");
    assert!(first.get("own_instructions").is_none(), "{first}");
    assert_eq!(first["estimated_own_cycles"], 1_280_000_000_u64);
    assert_eq!(first["estimated_own_instructions"], 3_200_000_000_u64);

    // Directly cycles-sampled profile reports measured own_cycles (not estimated).
    let direct_cycles = Profile::of_stacks(
        "cycles",
        &[(&[("main", "app.c", 1), ("work", "app.c", 10)], 500_000)],
    )
    .with_settings(&[("program", "bench"), ("weight", "cycles")]);
    let direct_keys = direct_cycles.keys(Granularity::Function);
    let mut direct_buf = Vec::new();
    json::write_report(
        &direct_cycles,
        "bench",
        &direct_keys,
        &query,
        None,
        json::JsonOptions {
            limit: 20,
            ..json::JsonOptions::default()
        },
        &mut direct_buf,
    )
    .expect("write direct cycles json");
    let direct_doc: serde_json::Value =
        serde_json::from_slice(&direct_buf).expect("valid direct cycles json");
    let direct_first = &direct_doc["functions"][0];
    assert_eq!(direct_first["own_cycles"], 500_000_u64);
    assert!(
        direct_first.get("estimated_own_cycles").is_none(),
        "{direct_first}"
    );

    // Waits JSON must not fabricate CPU cycles/instructions and reports exact precision.
    let waits_query = microscope_engine::profiler::Query {
        source: Source::Waits,
        ..microscope_engine::profiler::Query::default()
    };
    let mut waits_buf = Vec::new();
    json::write_report(
        &after,
        "bench",
        &keys,
        &waits_query,
        None,
        json::JsonOptions {
            limit: 20,
            current: json::JsonSideMeta {
                symbolized: true,
                ..json::JsonSideMeta::default()
            },
            ..json::JsonOptions::default()
        },
        &mut waits_buf,
    )
    .expect("write waits json");
    let waits_doc: serde_json::Value =
        serde_json::from_slice(&waits_buf).expect("valid waits json");
    assert_eq!(waits_doc["metadata"]["source"], "waits");
    assert_eq!(waits_doc["metadata"]["precision"], "exact");
    assert!(waits_doc["metadata"]["cpu_seconds"].is_null());

    // Diff JSON with --metric cycles + separate base_notes + zero-own caller dropped
    let mut diff_buf = Vec::new();
    let base_note = vec!["base truncated".to_owned()];
    json::write_report(
        &after,
        "bench",
        &keys,
        &query,
        Some((&base, "bench", &base_keys, &query)),
        json::JsonOptions {
            limit: 20,
            metric: Some(report::Metric::Cycles),
            current: json::JsonSideMeta {
                symbolized: true,
                ..json::JsonSideMeta::default()
            },
            base: json::JsonSideMeta {
                symbolized: false,
                notes: &base_note,
                ..json::JsonSideMeta::default()
            },
            ..json::JsonOptions::default()
        },
        &mut diff_buf,
    )
    .expect("write diff json");
    let diff_doc: serde_json::Value = serde_json::from_slice(&diff_buf).expect("valid diff json");
    let cycles_pct = diff_doc["diff"]["hardware_counters"]["cycles_pct"]
        .as_f64()
        .expect("cycles_pct");
    assert!((cycles_pct - (-20.0)).abs() < 1e-6, "got {cycles_pct}");
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["cycles"]["delta"],
        -400_000_000_i64
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["branch_misses_pct"],
        -50.0
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["cache_misses_pct"],
        -20.0
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["topdown"]["backend_memory_bound"]["delta"],
        -5.0
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["topdown"]["backend_cpu_bound"]["delta"],
        0.0
    );
    assert_eq!(
        diff_doc["diff"]["base_metadata"]["notes"],
        serde_json::json!(["base truncated"])
    );
    assert_eq!(diff_doc["diff"]["base_metadata"]["symbolized"], false);
    assert_eq!(diff_doc["diff"]["unit"], "cycles");
    let diff_funcs = diff_doc["diff"]["functions"]
        .as_array()
        .expect("diff functions");
    assert!(
        !diff_funcs.iter().any(|f| f["name"] == "main"),
        "zero-own caller rows must be omitted from diff: {diff_funcs:?}"
    );
    assert!(
        diff_funcs
            .iter()
            .any(|f| f["name"] == "new_fn" && f["status"] == "new")
    );
    assert!(
        diff_funcs
            .iter()
            .any(|f| f["name"] == "old_fn" && f["status"] == "gone")
    );
    assert!(
        diff_funcs
            .iter()
            .any(|f| f["name"] == "work" && f["status"] == "changed")
    );
}

#[test]
fn grouped_formats_thousands_separators_while_json_stays_numeric() {
    assert_eq!(report::grouped(0), "0");
    assert_eq!(report::grouped(9), "9");
    assert_eq!(report::grouped(999), "999");
    assert_eq!(report::grouped(1_000), "1,000");
    assert_eq!(report::grouped(12_345), "12,345");
    assert_eq!(report::grouped(155_440_051), "155,440,051");
    assert_eq!(report::grouped(1_000_000_000), "1,000,000,000");
}

#[test]
fn report_focus_takes_a_rust_method_by_its_type_or_its_trait() {
    let slow = "<prof::Slow as prof::Step>::step";
    let fast = "<prof::Fast<u8> as prof::Step>::step";
    let push = "<prof::Stack<u8>>::push";
    let profile = fixture(
        "executions",
        &[
            (&[("main", 1), (slow, 2)], 30),
            (&[("main", 1), (fast, 3), (push, 4)], 10),
        ],
    );
    let mut options = options();
    let mut focus = |name| {
        options.focus = Some(name);
        let mut out = Vec::new();
        report::write(&profile, None, &options, &mut out)
            .map(|()| String::from_utf8(out).unwrap().replace(name, "NAME"))
            .map_err(|error| error.to_string())
    };

    assert_eq!(focus("Slow::step"), focus(slow));
    assert_eq!(focus("prof::Slow::step"), focus(slow));
    assert_eq!(focus("Fast::step"), focus(fast));
    assert_eq!(focus("Stack::push"), focus(push));
    assert!(focus(slow).unwrap().contains("Total: 30 executions"));

    let both = focus("Step::step").unwrap_err();
    assert!(both.contains("2 things are named Step::step"), "{both}");
    assert!(focus("Slow::push").is_err());
}
