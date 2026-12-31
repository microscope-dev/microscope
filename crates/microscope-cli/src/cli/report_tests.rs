use std::collections::BTreeMap;

use microscope_data::capture::builder::LineInput;
use microscope_data::capture::fixture::CaptureFixture;
use microscope_data::capture::records::FrameKind;
use microscope_engine::disassembly::{InstructionToken, InstructionTokenKind};
use microscope_engine::profiler::{
    CodeBlock, CodeLine, Disassembly, Granularity, InstructionCost, InstructionWeights, Look,
    PreciseLevel, Profile, Query, SamplingPrecision, Source, SourceFrame, SymbolRewrite, pmu_keys,
};
use proptest::prelude::*;
use serde_json::Value;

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
        work: None,
        base_work: None,
        current_run: None,
        base_run: None,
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

fn profile_from_fixture(cap: CaptureFixture) -> Profile {
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&cap.finish(), &mut bytes).expect("write capture");
    Profile::from_bytes(&bytes).expect("read capture").profile
}

fn declared_profile(entries: &[(&str, &str, u32, u64)]) -> Profile {
    let mut cap = CaptureFixture::new();
    cap.setting("weight", "cycles");
    let module = cap.default_module();
    let thread = cap.default_thread();
    for (idx, &(func, file, line, weight)) in entries.iter().enumerate() {
        let b = cap.builder_mut();
        let frame = b.frame(FrameKind::Native, module, 0x1000 + idx as u64 * 0x10, 0);
        b.symbolize(
            frame,
            module,
            &[LineInput {
                function: func,
                file: Some(file),
                line,
                column: 0,
                declared: Some((file, line)),
                role: 0,
            }],
        );
        let stack = b.stack(&[frame]);
        cap.sample(
            thread,
            1_000_000 + i64::try_from(idx).unwrap() * 1_000,
            weight,
            stack,
        );
    }
    profile_from_fixture(cap)
}

fn render(current: &Profile, base: Option<&Profile>, options: &report::Options<'_>) -> String {
    let mut out = Vec::new();
    report::write(current, base, options, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn render_json(current: &Profile, base: Option<&Profile>, opts: json::JsonOptions<'_>) -> Value {
    let keys = current.keys(Granularity::Function);
    let query = Query::default();
    let base_keys = base.map(|b| b.keys(Granularity::Function));
    let base_tuple = base
        .zip(base_keys.as_ref())
        .map(|(b, k)| (b, "app", k, &query));
    let mut out = Vec::new();
    json::write_report(current, "app", &keys, &query, base_tuple, opts, &mut out).unwrap();
    serde_json::from_slice(&out).unwrap()
}

fn rows(text: &str) -> Vec<Vec<&str>> {
    text.lines()
        .map(|line| line.split_whitespace().collect())
        .collect()
}

fn mnemonic(text: &str) -> Vec<InstructionToken> {
    vec![InstructionToken {
        kind: InstructionTokenKind::Mnemonic,
        text: text.into(),
    }]
}

fn code_line(function: &str, file: &str, line: u32) -> CodeLine {
    CodeLine {
        function: function.to_owned(),
        file: Some(file.to_owned()),
        line,
    }
}

fn make_block(sym: &str, start: u64, count: usize, hot_at: &[(usize, u64)]) -> CodeBlock {
    let instructions = (0..count)
        .map(|i| {
            let weight = hot_at
                .iter()
                .find_map(|&(pos, w)| (pos == i).then_some(w))
                .unwrap_or(0);
            InstructionCost {
                address: start + i as u64 * 4,
                tokens: mnemonic(if weight > 0 { "hot_op" } else { "nop" }),
                target: None,
                own: weight,
                total: weight,
                lines: Vec::new(),
            }
        })
        .collect();
    CodeBlock {
        symbol: sym.to_owned(),
        start_address: start,
        code_hash: [0; 16],
        instructions,
        stopped: None,
    }
}

fn render_disasm(
    symbol: &str,
    code: &Disassembly,
    base: Option<&Disassembly>,
    unit: &str,
    opts: report::DisassemblyOptions<'_>,
) -> String {
    let mut out = Vec::new();
    report::write_disassembly(symbol, code, base, unit, opts, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated function, line, tree, and unit-mismatch diff tests"
)]
fn report_diff_table_lines_tree_and_unit_mismatch() {
    // 1. Function diff: absolute own costs, added/removed rows, zero-own caller omitted, limit.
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
    let parsed = rows(&text);
    for expected in [
        vec!["3.000", "s", "1.000", "s", "-2.000", "s", "-66.7%", "leaf"],
        vec!["1.000", "s", "0.000", "s", "-1.000", "s", "gone", "removed"],
        vec!["0.000", "s", "0.500", "s", "+0.500", "s", "new", "added"],
    ] {
        assert!(parsed.contains(&expected), "{text}");
    }
    assert!(!parsed.iter().any(|r| r.last() == Some(&"main")), "{text}");
    assert!(text.find("leaf\n") < text.find("removed\n"));

    let limited = render(
        &current,
        Some(&base),
        &report::Options {
            limit: 1,
            ..options()
        },
    );
    assert!(limited.contains("leaf\n") && !limited.contains("removed\n"));

    // 2. Line-granularity diff matches across differing key orders.
    let line_base = fixture(
        "executions",
        &[(&[("leaf", 10)], 30), (&[("leaf", 20)], 10)],
    );
    let line_curr = fixture("executions", &[(&[("leaf", 20)], 25), (&[("leaf", 10)], 5)]);
    let line_diff = render(
        &line_curr,
        Some(&line_base),
        &report::Options {
            granularity: Granularity::Line,
            ..options()
        },
    );
    for expected in [
        vec![
            "30",
            "executions",
            "5",
            "executions",
            "-25",
            "executions",
            "-83.3%",
            "leaf",
            "fixture.c:10",
        ],
        vec![
            "10",
            "executions",
            "25",
            "executions",
            "+15",
            "executions",
            "+150.0%",
            "leaf",
            "fixture.c:20",
        ],
    ] {
        assert!(rows(&line_diff).contains(&expected), "{line_diff}");
    }

    // 3. Tree diff matches paths, keeps removed branches, and prunes by min_percent.
    let t_base = fixture(
        "executions",
        &[
            (&[("main", 1), ("a", 2), ("leaf", 4)], 30),
            (&[("main", 1), ("b", 3), ("leaf", 4)], 10),
        ],
    );
    let t_curr = fixture("executions", &[(&[("main", 1), ("a", 2), ("leaf", 4)], 10)]);
    let tree = render(
        &t_curr,
        Some(&t_base),
        &report::Options {
            tree: true,
            ..options()
        },
    );
    assert_eq!(
        tree.lines().filter(|l| l.ends_with("leaf")).count(),
        2,
        "{tree}"
    );
    let pruned = render(
        &t_curr,
        Some(&t_base),
        &report::Options {
            tree: true,
            min_percent: 30.0,
            ..options()
        },
    );
    assert!(!pruned.lines().any(|l| l.ends_with("  b")), "{pruned}");

    // 4. Unit mismatch errors without writing output.
    let mut out = Vec::new();
    let err = report::write(&current, Some(&line_base), &options(), &mut out).unwrap_err();
    assert!(
        out.is_empty()
            && err.to_string().contains("nanoseconds")
            && err.to_string().contains("executions")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated focus butterfly, recursion, lines, and selector tests"
)]
fn report_focus_butterfly_recursion_lines_selectors_and_rust_methods() {
    // 1. Leaf focus + wrapper hint + recursive focus + butterfly diff.
    let profile = fixture(
        "executions",
        &[
            (&[("a", 1), ("f", 2), ("f", 2), ("g", 3)], 30),
            (&[("b", 1), ("f", 2), ("g", 3)], 10),
            (&[("a", 1), ("f", 2)], 5),
            (&[("a", 1), ("f", 2), ("f", 2)], 7),
        ],
    );
    let focus_f = render(
        &profile,
        None,
        &report::Options {
            focus: Some("f"),
            ..options()
        },
    );
    assert!(focus_f.contains("Total: 52 executions") && focus_f.contains("Own: 12 executions"));
    assert!(rows(&focus_f).contains(&vec!["42", "executions", "a"]));
    assert!(rows(&focus_f).contains(&vec!["37", "executions", "f"]));
    let tree_f = render(
        &profile,
        None,
        &report::Options {
            focus: Some("f"),
            tree: true,
            ..options()
        },
    );
    assert_eq!(tree_f.lines().filter(|l| l.ends_with(" g")).count(), 2);
    assert!(
        !tree_f
            .lines()
            .any(|l| l.ends_with(" a") || l.ends_with(" b"))
    );

    let b_base = fixture(
        "executions",
        &[
            (&[("a", 1), ("f", 2), ("g", 3)], 20),
            (&[("b", 1), ("f", 2)], 10),
        ],
    );
    let b_curr = fixture(
        "executions",
        &[
            (&[("b", 1), ("f", 2), ("g", 3)], 5),
            (&[("c", 1), ("f", 2)], 15),
        ],
    );
    let b_diff = render(
        &b_curr,
        Some(&b_base),
        &report::Options {
            focus: Some("f"),
            ..options()
        },
    );
    for (before, after, change, pct, name) in [
        ("30", "20", "-10", "-33.3%", "total"),
        ("10", "15", "+5", "+50.0%", "own"),
        ("20", "0", "-20", "gone", "a"),
        ("10", "5", "-5", "-50.0%", "b"),
        ("0", "15", "+15", "new", "c"),
        ("20", "5", "-15", "-75.0%", "g"),
    ] {
        assert!(
            rows(&b_diff).contains(&vec![
                before,
                "executions",
                after,
                "executions",
                change,
                "executions",
                pct,
                name
            ]),
            "{b_diff}"
        );
    }

    // 2. Focus with --lines combines all lines (including lineless), single-line selects one, and supports --base.
    let lined = Profile::of_stacks(
        "executions",
        &[
            (&[("main", "app.c", 1), ("work", "", 0)], 5),
            (&[("main", "app.c", 1), ("work", "app.c", 12)], 25),
            (&[("main", "app.c", 1), ("work", "app.c", 18)], 15),
        ],
    );
    let all_lines = render(
        &lined,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work"),
            ..options()
        },
    );
    assert!(all_lines.contains("Total: 45 executions") && all_lines.contains("Lines (own):"));
    let one_line = render(
        &lined,
        None,
        &report::Options {
            granularity: Granularity::Line,
            focus: Some("work app.c:12"),
            tree: true,
            ..options()
        },
    );
    assert!(one_line.contains("Total: 25 executions") && !one_line.contains("app.c:18"));

    // 3. Disambiguation: zero-sample filtering, hotter-first ranking, file:line / name@file:line, limit cap.
    let lambdas = fixture(
        "executions",
        &[
            (&[("main", 1), ("alpha::operator()@l.cpp", 128)], 70),
            (&[("main", 1), ("beta::operator()@l.cpp", 139)], 30),
            (&[("main", 1), ("cold::operator()@c.cpp", 50)], 0),
        ],
    );
    let mut out = Vec::new();
    let err = report::write(
        &lambdas,
        None,
        &report::Options {
            focus: Some("operator()"),
            ..options()
        },
        &mut out,
    )
    .unwrap_err()
    .to_string();
    assert!(out.is_empty() && err.contains("2 things") && !err.contains("cold"));
    assert!(err.find("alpha::operator()") < err.find("beta::operator()"));
    for (selector, total) in [
        ("beta::operator()", "Total: 30 executions"),
        ("l.cpp:128", "Total: 70 executions"),
        ("operator()@l.cpp:139", "Total: 30 executions"),
    ] {
        let res = render(
            &lambdas,
            None,
            &report::Options {
                focus: Some(selector),
                ..options()
            },
        );
        assert!(res.contains(total), "{selector}: {res}");
    }

    // 4. Rust trait/inherent method short selectors.
    let slow = "<prof::Slow as prof::Step>::step";
    let fast = "<prof::Fast<u8> as prof::Step>::step";
    let push = "<prof::Stack<u8>>::push";
    let rust_p = fixture(
        "executions",
        &[
            (&[("main", 1), (slow, 2)], 30),
            (&[("main", 1), (fast, 3), (push, 4)], 10),
        ],
    );
    let focus_norm = |name| {
        let mut o = options();
        o.focus = Some(name);
        let mut buf = Vec::new();
        report::write(&rust_p, None, &o, &mut buf)
            .map(|()| String::from_utf8(buf).unwrap().replace(name, "NAME"))
    };
    assert_eq!(focus_norm("Slow::step").unwrap(), focus_norm(slow).unwrap());
    assert_eq!(focus_norm("Fast::step").unwrap(), focus_norm(fast).unwrap());
    assert_eq!(
        focus_norm("Stack::push").unwrap(),
        focus_norm(push).unwrap()
    );
    assert!(focus_norm("Step::step").is_err() && focus_norm("Slow::push").is_err());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated reshape, collapse, and inverted tree pruning tests"
)]
fn report_reshapes_collapse_and_inverted_tree_pruning() {
    // 1. Merge + Cycles reshapes across diff, plus Collapse direct recursion.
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
    let curr = fixture(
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
    let diff = render(
        &curr,
        Some(&base),
        &report::Options {
            reshapes: &reshapes,
            ..options()
        },
    );
    let diff_rows = rows(&diff);
    assert!(diff_rows.contains(&vec![
        "3.000", "s", "1.500", "s", "-1.500", "s", "-50.0%", "main"
    ]));
    assert!(diff_rows.contains(&vec![
        "1.000", "s", "2.000", "s", "+1.000", "s", "+100.0%", "walk"
    ]));
    assert!(
        !diff_rows
            .iter()
            .any(|r| matches!(r.last(), Some(&"helper" | &"visit" | &"added")))
    );

    let rec = fixture(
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
    let tree = render(
        &rec,
        None,
        &report::Options {
            focus: Some("walk"),
            tree: true,
            reshapes: &collapsed,
            ..options()
        },
    );
    let table: Vec<_> = rows(&tree)
        .into_iter()
        .skip_while(|r| r.last() != Some(&"function"))
        .skip(1)
        .collect();
    assert_eq!(
        table,
        vec![
            vec!["100.00%", "2.000", "s", "0.000", "s", "walk"],
            vec!["100.00%", "2.000", "s", "2.000", "s", "leaf"],
        ]
    );

    // 2. Inverted focus tree: min_percent pruning + max_depth cap.
    let mut stacks: Vec<(Vec<(&str, u32)>, u64)> = vec![
        (vec![("main", 1), ("other", 2)], 1_000_000_000),
        (
            vec![("_start", 1), ("main", 2), ("hot_copy", 3), ("memcpy", 4)],
            950_000_000,
        ),
    ];
    let cold_names: Vec<String> = (0..10).map(|i| format!("cold_{i}")).collect();
    for (i, name) in cold_names.iter().enumerate() {
        stacks.push((
            vec![
                ("main", 2),
                (name.as_str(), 10 + u32::try_from(i).unwrap()),
                ("memcpy", 4),
            ],
            5_000_000,
        ));
    }
    let refs: Vec<(&[(&str, u32)], u64)> = stacks.iter().map(|(s, w)| (s.as_slice(), *w)).collect();
    let inv_profile = fixture("nanoseconds", &refs);

    let pruned = render(
        &inv_profile,
        None,
        &report::Options {
            focus: Some("memcpy"),
            tree: true,
            invert: true,
            min_percent: 5.0,
            ..options()
        },
    );
    assert!(pruned.contains("hot_copy") && !pruned.contains("cold_0"));
    assert!(pruned.contains("10 other callers < 5%"), "{pruned}");

    let capped = render(
        &inv_profile,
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
    assert!(
        capped.contains("hot_copy") && !capped.contains("main") && capped.contains("--max-depth 1")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated metric scaling, symbol rewrites, and anonymous suffix pairing tests"
)]
fn metric_scaling_and_symbol_rewrites_and_compiler_anon_pairing() {
    // 1. --metric cycles & instructions normalize clock drift + reject waits/faults/missing PMU.
    let pmu =
        |unit: &str, stacks: &[(&[(&str, u32)], u64)], cyc: Option<&str>, ins: Option<&str>| {
            let mut s = Vec::new();
            if let Some(c) = cyc {
                s.push(("pmu cycles", c));
            }
            if let Some(i) = ins {
                s.push(("pmu instructions", i));
            }
            fixture(unit, stacks).with_settings(&s)
        };
    let fast = pmu(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 80_000_000),
            (&[("main", 1), ("setup", 20)], 20_000_000),
        ],
        Some("500000000"),
        Some("1000000000"),
    );
    let slow = pmu(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 120_000_000),
            (&[("main", 1), ("setup", 20)], 30_000_000),
        ],
        Some("500000000"),
        Some("1000000000"),
    );
    assert!(render(&slow, Some(&fast), &options()).contains("+50.0%"));
    assert!(
        render(
            &slow,
            Some(&fast),
            &report::Options {
                metric: Some(report::Metric::Cycles),
                ..options()
            }
        )
        .contains("500,000,000 cycles → 500,000,000 cycles (+0.0%)")
    );
    assert!(
        render(
            &slow,
            Some(&fast),
            &report::Options {
                metric: Some(report::Metric::Instructions),
                ..options()
            }
        )
        .contains("1,000,000,000 instructions → 1,000,000,000 instructions (+0.0%)")
    );
    let mut buf = Vec::new();
    let no_pmu = fixture("nanoseconds", &[(&[("work", 1)], 10)]);
    assert!(
        report::write(
            &no_pmu,
            Some(&fast),
            &report::Options {
                metric: Some(report::Metric::Cycles),
                ..options()
            },
            &mut buf
        )
        .is_err()
    );
    assert!(
        report::write(
            &fast,
            None,
            &report::Options {
                focus: Some("work"),
                source: Source::Waits,
                metric: Some(report::Metric::Cycles),
                ..options()
            },
            &mut buf
        )
        .is_err()
    );

    // 2. Explicit --rewrite-symbol + compiler anonymous suffix pairing (Zig/Rust/LLVM) + --exact-symbols.
    let eq_rule = SymbolRewrite::parse(r"operator\=\==op_eq").unwrap();
    assert_eq!(eq_rule.apply("Foo::operator=="), "Foo::op_eq");
    for bad in ["no_equals", "=empty", "[bad=to"] {
        assert!(SymbolRewrite::parse(bad).is_err(), "{bad}");
    }

    let before = fixture(
        "cycles",
        &[
            (
                &[("main", 1), ("radix_sort__anon_165876@sort.zig", 40)],
                1000,
            ),
            (
                &[
                    ("main", 1),
                    ("my_crate::hash::h7a3f9c2e1b04d812@hash.rs", 10),
                ],
                500,
            ),
            (&[("main", 1), ("merge.llvm.1234567890@merge.c", 20)], 300),
        ],
    );
    let after = fixture(
        "cycles",
        &[
            (
                &[("main", 1), ("radix_sort__anon_166487@sort.zig", 42)],
                700,
            ),
            (
                &[
                    ("main", 1),
                    ("my_crate::hash::h91e2a004c7f12345@hash.rs", 12),
                ],
                400,
            ),
            (&[("main", 1), ("merge.llvm.9876543210@merge.c", 20)], 250),
        ],
    );
    let paired = render(&after, Some(&before), &options());
    assert!(
        paired.contains("(was __anon_165876)")
            && paired.contains("(was ::h7a3f9c2e1b04d812)")
            && paired.contains("(was .llvm.1234567890)")
    );
    assert!(!paired.contains("gone") && !paired.contains("new"));
    let exact = render(
        &after,
        Some(&before),
        &report::Options {
            normalize_symbols: false,
            ..options()
        },
    );
    assert!(exact.contains("gone") && exact.contains("new") && !exact.contains("(was "));

    let doc = render_json(
        &after,
        Some(&before),
        json::JsonOptions {
            limit: 20,
            ..json::JsonOptions::default()
        },
    );
    assert!(
        doc["diff"]["functions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| {
                f["name"] == "radix_sort__anon_166487"
                    && f["base_name"] == "radix_sort__anon_165876"
                    && f["status"] == "changed"
            })
    );

    // 3. Same-line multi-instantiation grouping (equal & unequal counts) + line-proximity pairing.
    let multi_before = declared_profile(&[
        ("radix_sort__anon_1", "sort.zig", 100, 600),
        ("radix_sort__anon_2", "sort.zig", 300, 400),
    ]);
    let multi_after = declared_profile(&[
        ("radix_sort__anon_10", "sort.zig", 104, 500),
        ("radix_sort__anon_20", "sort.zig", 303, 200),
    ]);
    let multi = render(&multi_after, Some(&multi_before), &options());
    assert!(
        multi.contains("radix_sort__anon_10 (was __anon_1)")
            && multi.contains("radix_sort__anon_20 (was __anon_2)")
    );

    let ambig_before = declared_profile(&[
        ("radix_sort__anon_1", "sort.zig", 100, 600),
        ("radix_sort__anon_2", "sort.zig", 100, 400),
    ]);
    let ambig_after = declared_profile(&[
        ("radix_sort__anon_10", "sort.zig", 100, 500),
        ("radix_sort__anon_20", "sort.zig", 100, 200),
        ("radix_sort__anon_30", "sort.zig", 100, 50),
    ]);
    let unequal = render(&ambig_after, Some(&ambig_before), &options());
    assert!(
        unequal.contains("radix_sort__anon* (2\u{2192}3 instantiations)")
            && unequal.contains("-25.0%")
    );

    // 4. Delegating function with 0 own cost is `changed` (-100%), not `gone`.
    let del_before = fixture(
        "cycles",
        &[
            (&[("main", 1), ("put@t.zig", 10)], 1000),
            (&[("main", 1), ("removed@t.zig", 20)], 500),
        ],
    );
    let del_after = fixture(
        "cycles",
        &[(
            &[("main", 1), ("put@t.zig", 10), ("put_slot@t.zig", 30)],
            1200,
        )],
    );
    let del_doc = render_json(
        &del_after,
        Some(&del_before),
        json::JsonOptions {
            limit: 20,
            ..json::JsonOptions::default()
        },
    );
    let funcs = del_doc["diff"]["functions"].as_array().unwrap();
    let put = funcs.iter().find(|f| f["name"] == "put").unwrap();
    assert_eq!(
        (&put["status"], &put["after_own"], &put["after_total"]),
        (&Value::from("changed"), &Value::from(0), &Value::from(1200))
    );
    assert_eq!(
        funcs.iter().find(|f| f["name"] == "removed").unwrap()["status"],
        "gone"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated disassembly sorting, collapsing, inlined ranking, diff, and precision tests"
)]
fn report_disassembly_filtering_inlined_ranking_diff_and_precision() {
    // 1. Hottest-first block sorting, min_percent/limit filtering, cold-run collapsing.
    let disasm = Disassembly {
        weight: 1_000,
        module: "/bin/app".to_owned(),
        blocks: vec![
            make_block("beats<u64>", 0x1000, 10, &[(0, 5)]),
            make_block("beats<u128>", 0x2000, 10, &[(0, 95)]),
            make_block("beats<u256>", 0x3000, 140, &[(60, 900)]),
        ],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: None,
        weights: InstructionWeights::Sampled,
    };
    let filtered = render_disasm(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 1.0,
            ..Default::default()
        },
    );
    assert!(filtered.find("<beats<u256>>:") < filtered.find("<beats<u128>>:"));
    assert!(!filtered.contains("<beats<u64>>:") && filtered.contains("1 colder block hidden"));
    assert!(
        filtered.contains("... (55 instructions, 0%) ...")
            && filtered.contains("... (74 instructions, 0%) ...")
    );

    let full = render_disasm(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 0.0,
            ..Default::default()
        },
    );
    assert!(full.contains("<beats<u64>>:") && !full.contains("instructions, 0%"));

    let lim = render_disasm(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(1),
            min_percent: 0.0,
            ..Default::default()
        },
    );
    assert!(
        lim.contains("<beats<u256>>:")
            && !lim.contains("<beats<u128>>:")
            && lim.contains("2 colder blocks hidden")
    );

    // 2. Inlined filter + ranking by target-symbol weight + offset diff + code-changed split.
    let inlined = Disassembly {
        weight: 100,
        module: "/bin/app".to_owned(),
        blocks: vec![CodeBlock {
            symbol: "outer".to_owned(),
            start_address: 0x1000,
            code_hash: [0; 16],
            instructions: vec![
                InstructionCost {
                    address: 0x1000,
                    tokens: mnemonic("push rbp"),
                    target: None,
                    own: 0,
                    total: 0,
                    lines: vec![code_line("outer", "app.rs", 10)],
                },
                InstructionCost {
                    address: 0x1004,
                    tokens: mnemonic("add rax, rdx"),
                    target: None,
                    own: 25,
                    total: 25,
                    lines: vec![
                        code_line("inner", "math.rs", 42),
                        code_line("outer", "app.rs", 12),
                    ],
                },
                InstructionCost {
                    address: 0x100c,
                    tokens: mnemonic("call 0x2000"),
                    target: Some("helper".to_owned()),
                    own: 10,
                    total: 50,
                    lines: vec![
                        code_line("inner", "math.rs", 45),
                        code_line("outer", "app.rs", 14),
                    ],
                },
            ],
            stopped: None,
        }],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: Some("outer".to_owned()),
        weights: InstructionWeights::Sampled,
    };
    let single = render_disasm(
        "inner",
        &inlined,
        None,
        "executions",
        report::DisassemblyOptions::default(),
    );
    assert!(
        single.contains("Symbol: inner (inlined into outer)")
            && single.contains("# <helper>")
            && !single.contains("push rbp")
    );

    let mut shifted = inlined.clone();
    shifted.blocks[0].start_address = 0x5000;
    for insn in &mut shifted.blocks[0].instructions {
        insn.address += 0x4000;
    }
    shifted.blocks[0].instructions[1].own = 50;
    let same_code = render_disasm(
        "inner",
        &inlined,
        Some(&shifted),
        "executions",
        report::DisassemblyOptions::default(),
    );
    assert!(!same_code.contains("[machine code changed]") && same_code.contains("-25"));

    let mut changed = inlined.clone();
    changed.blocks[0].code_hash = [1; 16];
    let split = render_disasm(
        "inner",
        &inlined,
        Some(&changed),
        "executions",
        report::DisassemblyOptions::default(),
    );
    assert!(
        split.contains("[machine code changed]")
            && split.contains("Before (")
            && split.contains("After (")
    );

    // 3. Precision headers & renamed --base-symbol pairing.
    let mut after = disasm;
    after.blocks = vec![make_block("N_AVX3::chase", 0x1000, 3, &[(0, 90)])];
    let mut before = after.clone();
    before.blocks = vec![make_block("N_AVX2::chase", 0x1000, 4, &[(0, 180)])];
    let renamed = render_disasm(
        "N_AVX3::chase",
        &after,
        Some(&before),
        "cycles",
        report::DisassemblyOptions {
            base_symbol: Some("N_AVX2::chase"),
            precision: Some(SamplingPrecision::PreciseIp(PreciseLevel::Three)),
            base_precision: Some(SamplingPrecision::Imprecise),
            exact_ip_samples: Some("98/100"),
            ..Default::default()
        },
    );
    assert!(
        renamed.contains("<N_AVX2::chase → N_AVX3::chase>")
            && renamed.contains("Warning: sampling precision changed")
    );

    for (weights, precision, needle) in [
        (
            InstructionWeights::Sampled,
            Some(SamplingPrecision::AmdIbs),
            "dispatch-tagged (amd-ibs",
        ),
        (
            InstructionWeights::Stalls,
            Some(SamplingPrecision::AmdIbs),
            "stall-weighted",
        ),
        (
            InstructionWeights::Sampled,
            Some(SamplingPrecision::SoftwareClock),
            "software timer",
        ),
        (
            InstructionWeights::Sampled,
            None,
            "unknown (precision not recorded)",
        ),
    ] {
        let mut d = after.clone();
        d.weights = weights;
        let out = render_disasm(
            "N_AVX3::chase",
            &d,
            None,
            "cycles",
            report::DisassemblyOptions {
                precision,
                ..Default::default()
            },
        );
        assert!(out.contains(needle), "{precision:?}: {out}");
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated JSON schema, counters, diff, and formatting tests"
)]
fn report_json_schema_counters_waits_diff_and_grouped_formatting() {
    let base = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 400_000_000),
            (&[("main", 1), ("old_fn", 20)], 100_000_000),
        ],
    )
    .with_settings(&[
        ("program", "bench"),
        ("arguments", "[\"bench\",\"--fast\"]"),
        ("weight", "nanoseconds"),
        ("precision", "software-clock"),
        (pmu_keys::CYCLES, "2000000000"),
        (pmu_keys::INSTRUCTIONS, "4000000000"),
        (pmu_keys::BRANCH_MISSES, "2000000"),
        (pmu_keys::CACHE_MISSES, "5000000"),
        (pmu_keys::TOPDOWN_RETIRING, "40.0"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "10.0"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "30.0"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "10.0"),
    ]);
    let after = fixture(
        "nanoseconds",
        &[
            (&[("main", 1), ("work", 10)], 400_000_000),
            (&[("main", 1), ("new_fn", 30)], 100_000_000),
        ],
    )
    .with_settings(&[
        ("program", "bench"),
        ("arguments", "[\"bench\",\"--fast\"]"),
        ("weight", "nanoseconds"),
        ("precision", "amd-ibs"),
        (pmu_keys::CYCLES, "1600000000"),
        (pmu_keys::INSTRUCTIONS, "4000000000"),
        (pmu_keys::BRANCH_MISSES, "1000000"),
        (pmu_keys::CACHE_MISSES, "4000000"),
        (pmu_keys::TOPDOWN_RETIRING, "50.0"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "5.0"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "20.0"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "25.0"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "15.0"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "10.0"),
    ]);

    let single = render_json(
        &after,
        None,
        json::JsonOptions {
            limit: 20,
            current: json::JsonSideMeta {
                symbolized: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert_eq!(single["schema_version"], 1);
    assert_eq!(single["metadata"]["command"], "bench --fast");
    assert_eq!(single["metadata"]["precision"], "amd-ibs");
    assert_eq!(
        single["functions"][0]["estimated_own_cycles"],
        1_280_000_000_u64
    );
    assert!(single["functions"][0].get("own_cycles").is_none());

    // Direct cycles profile reports measured own_cycles rather than estimated.
    let direct = fixture("cycles", &[(&[("main", 1), ("work", 10)], 500_000)])
        .with_settings(&[("weight", "cycles")]);
    let direct_doc = render_json(
        &direct,
        None,
        json::JsonOptions {
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(direct_doc["functions"][0]["own_cycles"], 500_000_u64);
    assert!(
        direct_doc["functions"][0]
            .get("estimated_own_cycles")
            .is_none()
    );

    // Diff JSON with --metric cycles and separate base notes.
    let base_note = vec!["base truncated".to_owned()];
    let diff_doc = render_json(
        &after,
        Some(&base),
        json::JsonOptions {
            limit: 20,
            metric: Some(report::Metric::Cycles),
            current: json::JsonSideMeta {
                symbolized: true,
                ..Default::default()
            },
            base: json::JsonSideMeta {
                symbolized: false,
                notes: &base_note,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["cycles"]["delta"],
        -400_000_000_i64
    );
    assert_eq!(
        diff_doc["diff"]["hardware_counters"]["branch_misses_pct"],
        -50.0
    );
    assert_eq!(
        diff_doc["diff"]["base_metadata"]["notes"],
        serde_json::json!(["base truncated"])
    );
    let diff_funcs = diff_doc["diff"]["functions"].as_array().unwrap();
    assert!(!diff_funcs.iter().any(|f| f["name"] == "main"));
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

    for (n, text) in [
        (0, "0"),
        (999, "999"),
        (1_000, "1,000"),
        (155_440_051, "155,440,051"),
    ] {
        assert_eq!(report::grouped(n), text);
    }
}

const SYMS: [&str; 8] = ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7"];

fn arb_stacks() -> impl Strategy<Value = Vec<(Vec<usize>, u64)>> {
    prop::collection::vec(
        (prop::collection::vec(0..SYMS.len(), 1..=5), 1_u64..=10_000),
        1..=16,
    )
}

fn build_profile(unit: &str, stacks: &[(Vec<usize>, u64)]) -> Profile {
    let mut cap = CaptureFixture::new();
    cap.setting("weight", unit);
    for (chain, weight) in stacks {
        // CaptureFixture::sample_stack expects leaf-first order.
        let names: Vec<&str> = chain.iter().rev().map(|&idx| SYMS[idx]).collect();
        cap.sample_stack(&names, *weight);
    }
    profile_from_fixture(cap)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn prop_total_equals_sum_of_own_costs_and_ordering(stacks in arb_stacks()) {
        let expected_total: u64 = stacks.iter().map(|(_, w)| *w).sum();
        let profile = build_profile("executions", &stacks);
        let doc = render_json(&profile, None, json::JsonOptions { limit: usize::MAX, ..Default::default() });
        let total = doc["metadata"]["weight"].as_u64().unwrap();
        prop_assert_eq!(total, expected_total);

        let funcs = doc["functions"].as_array().unwrap();
        let own_sum: u64 = funcs.iter().map(|f| f["own_weight"].as_u64().unwrap()).sum();
        prop_assert_eq!(own_sum, total);
        for f in funcs {
            let own = f["own_weight"].as_u64().unwrap();
            let tot = f["total_weight"].as_u64().unwrap();
            prop_assert!(own <= tot && tot <= total);
        }
        for pair in funcs.windows(2) {
            let a = (pair[0]["own_weight"].as_u64().unwrap(), pair[0]["total_weight"].as_u64().unwrap());
            let b = (pair[1]["own_weight"].as_u64().unwrap(), pair[1]["total_weight"].as_u64().unwrap());
            prop_assert!(a >= b);
        }
    }

    #[test]
    fn prop_diff_symmetry_identity_and_additivity(a_stacks in arb_stacks(), b_stacks in arb_stacks()) {
        let a = build_profile("executions", &a_stacks);
        let b = build_profile("executions", &b_stacks);
        let opts = json::JsonOptions { limit: usize::MAX, ..Default::default() };

        // Identity: diff(a, a) has 0 total_delta and 0 delta_own on every row.
        let id = render_json(&a, Some(&a), opts);
        prop_assert_eq!(id["diff"]["total_delta"].as_i64().unwrap(), 0);
        for f in id["diff"]["functions"].as_array().unwrap() {
            prop_assert_eq!(f["delta_own"].as_i64().unwrap(), 0);
            prop_assert_ne!(f["status"].as_str().unwrap(), "new");
            prop_assert_ne!(f["status"].as_str().unwrap(), "gone");
        }

        // Additivity & antisymmetry between diff(a -> b) and diff(b -> a).
        let ab = render_json(&b, Some(&a), opts);
        let ba = render_json(&a, Some(&b), opts);
        let delta_ab = ab["diff"]["total_delta"].as_i64().unwrap();
        let delta_ba = ba["diff"]["total_delta"].as_i64().unwrap();
        prop_assert_eq!(delta_ab, -delta_ba);

        let map_deltas = |doc: &Value| -> BTreeMap<String, (u64, u64, i64)> {
            doc["diff"]["functions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    (
                        f["name"].as_str().unwrap().to_owned(),
                        (
                            f["before_own"].as_u64().unwrap(),
                            f["after_own"].as_u64().unwrap(),
                            f["delta_own"].as_i64().unwrap(),
                        ),
                    )
                })
                .collect()
        };
        let m_ab = map_deltas(&ab);
        let m_ba = map_deltas(&ba);
        let sum_ab: i64 = m_ab.values().map(|(_, _, d)| *d).sum();
        prop_assert_eq!(sum_ab, delta_ab);
        prop_assert_eq!(m_ab.len(), m_ba.len());
        for (name, (b_own, a_own, d_ab)) in &m_ab {
            let (b2, a2, d_ba) = m_ba[name];
            prop_assert_eq!((*b_own, *a_own, *d_ab), (a2, b2, -d_ba));
        }
    }

    #[test]
    fn prop_limit_and_min_percent_are_monotonic(
        stacks in arb_stacks(),
        l1 in 1_usize..=10,
        l2 in 1_usize..=10,
        m1 in 0_u8..=40,
        m2 in 0_u8..=40,
    ) {
        let profile = build_profile("executions", &stacks);
        let (lo_l, hi_l) = (l1.min(l2), l1.max(l2));
        let j_lo = render_json(&profile, None, json::JsonOptions { limit: lo_l, ..Default::default() });
        let j_hi = render_json(&profile, None, json::JsonOptions { limit: hi_l, ..Default::default() });
        let names_lo: Vec<&str> = j_lo["functions"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
        let names_hi: Vec<&str> = j_hi["functions"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
        prop_assert!(names_lo.len() <= lo_l && names_lo.len() <= names_hi.len());
        prop_assert_eq!(&names_hi[..names_lo.len()], names_lo.as_slice());

        let (lo_m, hi_m) = (f64::from(m1.min(m2)), f64::from(m1.max(m2)));
        let target = SYMS[stacks[0].0[0]];
        let count_rows = |min_percent: f64| {
            let text = render(
                &profile,
                None,
                &report::Options {
                    focus: Some(target),
                    tree: true,
                    limit: usize::MAX,
                    min_percent,
                    ..options()
                },
            );
            text.lines()
                .filter(|l| l.contains("% ") && !l.trim_start().starts_with("... ("))
                .count()
        };
        prop_assert!(count_rows(hi_m) <= count_rows(lo_m));
    }

    #[test]
    fn prop_focus_subset_invariants(stacks in arb_stacks(), pick in 0_usize..16) {
        let total_weight: u64 = stacks.iter().map(|(_, w)| *w).sum();
        let profile = build_profile("executions", &stacks);
        let target_idx = stacks[pick % stacks.len()].0[0];
        let target = SYMS[target_idx];
        let text = render(&profile, None, &report::Options { focus: Some(target), ..options() });

        let parse_execs = |prefix: &str| -> u64 {
            let line = text.lines().find(|l| l.starts_with(prefix)).unwrap();
            let num = line[prefix.len()..].split_whitespace().next().unwrap().replace(',', "");
            num.parse().unwrap()
        };
        let focus_total = parse_execs("Total: ");
        let focus_own = parse_execs("Own: ");
        prop_assert!(focus_total > 0 && focus_total <= total_weight);
        prop_assert!(focus_own <= focus_total);
    }
}
