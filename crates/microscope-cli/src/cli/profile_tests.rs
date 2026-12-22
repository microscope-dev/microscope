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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers hottest-first ordering, min-percent/limit filtering, and cold-run collapsing"
)]
fn disassembly_sorts_hottest_first_filters_blocks_and_collapses_cold_runs() {
    use microscope_engine::profiler::{
        CodeBlock, Disassembly, InstructionCost, InstructionWeights,
    };
    use microscope_engine::{InstructionToken, InstructionTokenKind};

    let tok = |text: &str| {
        vec![InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: text.into(),
        }]
    };
    let make_block = |sym: &str, start: u64, count: usize, hot_at: &[(usize, u64)]| {
        let instructions = (0..count)
            .map(|i| {
                let weight = hot_at
                    .iter()
                    .find_map(|&(pos, w)| (pos == i).then_some(w))
                    .unwrap_or(0);
                InstructionCost {
                    address: start + i as u64 * 4,
                    tokens: tok(if weight > 0 { "hot_op" } else { "nop" }),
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
    };

    // Three monomorphized instantiations in ascending address order where the
    // highest-address instantiation is hottest and the lowest is <1% of symbol.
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

    // Default min_percent=1.0: hottest block first, <1% block hidden with footer,
    // and cold stretches in >100-insn block collapsed preserving ±5 context.
    let mut out = Vec::new();
    report::write_disassembly(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 1.0,
            ..report::DisassemblyOptions::default()
        },
        &mut out,
    )
    .expect("write filtered disassembly");
    let text = String::from_utf8(out).expect("utf8");
    let pos_u256 = text.find("<beats<u256>>:").expect("u256 shown");
    let pos_u128 = text.find("<beats<u128>>:").expect("u128 shown");
    assert!(
        pos_u256 < pos_u128,
        "hottest block must appear first:\n{text}"
    );
    assert!(
        !text.contains("<beats<u64>>:"),
        "cold <1% block must be hidden:\n{text}"
    );
    assert!(
        text.contains("… (1 colder block hidden; pass --min-percent 0 to show all)"),
        "expected hidden block footer:\n{text}"
    );
    // For 140 instructions with sample at index 60: context is 55..=65, so
    // 0..55 (55 instructions) before and 66..140 (74 instructions) after collapse.
    assert!(
        text.contains("... (55 instructions, 0%) ...")
            && text.contains("... (74 instructions, 0%) ..."),
        "expected collapsed cold runs preserving ±5 context:\n{text}"
    );
    assert!(
        text.contains(&format!("{:#018x}", 0x3000 + 55 * 4))
            && text.contains(&format!("{:#018x}", 0x3000 + 65 * 4)),
        "expected ±5 context instructions around hot PC:\n{text}"
    );

    // --min-percent 0 shows every block and disables collapsing.
    let mut full_out = Vec::new();
    report::write_disassembly(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 0.0,
            ..report::DisassemblyOptions::default()
        },
        &mut full_out,
    )
    .expect("write full disassembly");
    let full = String::from_utf8(full_out).expect("utf8");
    assert!(full.contains("<beats<u64>>:"), "{full}");
    assert!(!full.contains("colder block"), "{full}");
    assert!(!full.contains("instructions, 0%"), "{full}");
    assert!(full.contains(&format!("{:#018x}", 0x3000)), "{full}");

    // --limit 1 hides colder blocks with a --limit footer when min_percent=0.
    let mut lim_out = Vec::new();
    report::write_disassembly(
        "beats",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(1),
            min_percent: 0.0,
            ..report::DisassemblyOptions::default()
        },
        &mut lim_out,
    )
    .expect("write limited disassembly");
    let lim = String::from_utf8(lim_out).expect("utf8");
    assert!(
        lim.contains("<beats<u256>>:") && !lim.contains("<beats<u128>>:"),
        "{lim}"
    );
    assert!(
        lim.contains("… (2 colder blocks hidden; pass --limit 3 to show all)"),
        "{lim}"
    );

    // Block with <= 100 instructions or 0 samples is never collapsed.
    let small_or_cold = Disassembly {
        weight: 100,
        module: "/bin/app".to_owned(),
        blocks: vec![
            make_block("small_hot", 0x4000, 100, &[(50, 100)]),
            make_block("large_cold", 0x5000, 150, &[]),
        ],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: None,
        weights: InstructionWeights::Sampled,
    };
    let mut no_collapse = Vec::new();
    report::write_disassembly(
        "small_hot",
        &small_or_cold,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 0.0,
            ..report::DisassemblyOptions::default()
        },
        &mut no_collapse,
    )
    .expect("write small/cold");
    let no_collapse_text = String::from_utf8(no_collapse).expect("utf8");
    assert!(
        !no_collapse_text.contains("instructions, 0%"),
        "{no_collapse_text}"
    );
    let mut small_only = Vec::new();
    report::write_disassembly(
        "small_hot",
        &small_or_cold,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 1.0,
            ..report::DisassemblyOptions::default()
        },
        &mut small_only,
    )
    .expect("write small hot");
    let small_only_text = String::from_utf8(small_only).expect("utf8");
    assert!(
        !small_only_text.contains("instructions, 0%"),
        "{small_only_text}"
    );
}

#[test]
fn write_disassembly_ranks_inlined_blocks_by_target_symbol_weight() {
    use microscope_engine::disassembly::{InstructionToken, InstructionTokenKind};
    use microscope_engine::profiler::{
        CodeBlock, CodeLine, Disassembly, InstructionCost, InstructionWeights,
    };

    let insn = |address: u64, own: u64, func: &str| InstructionCost {
        address,
        tokens: vec![InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: "nop".into(),
        }],
        target: None,
        own,
        total: own,
        lines: vec![CodeLine {
            function: func.to_owned(),
            file: Some("sm.zig".to_owned()),
            line: 10,
        }],
    };

    // `create_transfer` has higher outer weight (950), but `put_slot` inside it is tiny (5).
    // `account_event` has lower outer weight (600), but `put_slot` inside it is dominant (550).
    let disasm = Disassembly {
        weight: 1550,
        module: "/bin/tb".to_owned(),
        blocks: vec![
            CodeBlock {
                symbol: "create_transfer".to_owned(),
                start_address: 0x1000,
                code_hash: [0; 16],
                instructions: vec![
                    insn(0x1000, 945, "create_transfer"),
                    insn(0x1001, 5, "put_slot"),
                ],
                stopped: None,
            },
            CodeBlock {
                symbol: "account_event".to_owned(),
                start_address: 0x2000,
                code_hash: [0; 16],
                instructions: vec![
                    insn(0x2000, 50, "account_event"),
                    insn(0x2001, 550, "put_slot"),
                ],
                stopped: None,
            },
        ],
        unplaced: Vec::new(),
        unlined: None,
        inlined_into: Some("account_event, create_transfer".to_owned()),
        weights: InstructionWeights::Sampled,
    };

    let mut out = Vec::new();
    report::write_disassembly(
        "put_slot",
        &disasm,
        None,
        "cycles",
        report::DisassemblyOptions {
            limit: Some(20),
            min_percent: 2.0,
            ..report::DisassemblyOptions::default()
        },
        &mut out,
    )
    .expect("write inlined disassembly");
    let text = String::from_utf8(out).expect("utf8");

    // `account_event` must come first, and `create_transfer` (5 / 555 = 0.9% < 2%) is hidden.
    assert!(
        text.contains("<account_event>:") && !text.contains("<create_transfer>:"),
        "expected account_event first and create_transfer hidden by target-symbol min_percent:\n{text}"
    );
    assert!(
        text.contains("1 colder block hidden"),
        "expected hidden block footer:\n{text}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers Zig/Rust/LLVM pairing, exact-symbols opt-out, line proximity, ambiguity, rewrite order, and JSON"
)]
fn base_diff_pairs_compiler_anonymous_suffixes_safely_and_honors_exact_symbols() {
    // 1. Zig __anon_NNNNNN, Rust ::h<16hex>, and LLVM .llvm.<digits> pair 1-to-1.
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
        paired.contains("radix_sort__anon_166487 (was __anon_165876)") && paired.contains("-30.0%"),
        "expected paired Zig anon symbol:\n{paired}"
    );
    assert!(
        paired.contains("my_crate::hash::h91e2a004c7f12345 (was ::h7a3f9c2e1b04d812)")
            && paired.contains("-20.0%"),
        "expected paired Rust hash symbol:\n{paired}"
    );
    assert!(
        paired.contains("merge.llvm.9876543210 (was .llvm.1234567890)"),
        "expected paired LLVM symbol:\n{paired}"
    );
    assert!(
        !paired.contains("gone") && !paired.contains("new"),
        "no false gone/new rows:\n{paired}"
    );

    // 2. --exact-symbols / --no-normalize-symbols preserves raw gone/new rows.
    let exact = render(
        &after,
        Some(&before),
        &report::Options {
            normalize_symbols: false,
            ..options()
        },
    );
    assert!(
        exact.contains("gone") && exact.contains("new") && !exact.contains("(was "),
        "exact-symbols must keep raw gone/new output:\n{exact}"
    );

    // 3. Two distinct __anon functions in the same profile stay separate when
    // unambiguous by declaration file/line, and never merge or double-count.
    let declared_profile = |entries: &[(&str, &str, u32, u64)]| -> Profile {
        use microscope_data::capture::builder::{CaptureBuilder, LineInput};
        use microscope_data::capture::file::Writer;
        use microscope_data::capture::records::{FrameKind, NONE};
        use microscope_engine::model::{Pid, Tid};

        let mut builder = CaptureBuilder::new();
        builder.setting("weight", "cycles");
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        for (idx, &(func, file, line, weight)) in entries.iter().enumerate() {
            let frame = builder.frame(FrameKind::Native, NONE, (idx + 1) as u64, 0);
            builder.symbolize(
                frame,
                NONE,
                &[LineInput {
                    function: func,
                    file: Some(file),
                    line,
                    column: 0,
                    declared: Some((file, line)),
                    role: 0,
                }],
            );
            let stack = builder.stack(&[frame]);
            builder.sample(thread, 0, weight, stack, NONE);
        }
        let capture = builder.finish();
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes).expect("capture writer");
        writer.chunk(&capture).expect("write chunk");
        writer.finish().expect("finish capture");
        Profile::from_bytes(&bytes).expect("read capture").profile
    };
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
            && multi.contains("radix_sort__anon_20 (was __anon_2)"),
        "distinct anon functions in same file should pair cleanly by line proximity:\n{multi}"
    );
    assert!(!multi.contains("gone") && !multi.contains("new"), "{multi}");

    // Multiple compiler-anon monomorphizations at the exact same file:line group into
    // one labeled row (conserving total weight) rather than emitting false gone/new noise,
    // while --exact-symbols restores the raw rows.
    let ambig_before = declared_profile(&[
        ("radix_sort__anon_1", "sort.zig", 100, 600),
        ("radix_sort__anon_2", "sort.zig", 100, 400),
    ]);
    let ambig_after = declared_profile(&[
        ("radix_sort__anon_10", "sort.zig", 100, 500),
        ("radix_sort__anon_20", "sort.zig", 100, 200),
    ]);
    let ambig = render(&ambig_after, Some(&ambig_before), &options());
    assert!(
        ambig.contains("radix_sort__anon* (2 instantiations)")
            && ambig.contains("-30.0%")
            && !ambig.contains("gone")
            && !ambig.contains("new"),
        "same-line monomorphizations should group cleanly without false gone/new:\n{ambig}"
    );
    let ambig_exact = render(
        &ambig_after,
        Some(&ambig_before),
        &report::Options {
            normalize_symbols: false,
            ..options()
        },
    );
    assert!(
        ambig_exact.contains("gone") && ambig_exact.contains("new"),
        "--exact-symbols must keep raw rows for multi-instantiation generics:\n{ambig_exact}"
    );

    // Unequal instantiation counts at the same site (e.g. 2 before -> 3 after) show `2→3`.
    let unequal_after = declared_profile(&[
        ("radix_sort__anon_10", "sort.zig", 100, 500),
        ("radix_sort__anon_20", "sort.zig", 100, 200),
        ("radix_sort__anon_30", "sort.zig", 100, 50),
    ]);
    let unequal = render(&unequal_after, Some(&ambig_before), &options());
    assert!(
        unequal.contains("radix_sort__anon* (2\u{2192}3 instantiations)")
            && unequal.contains("-25.0%"),
        "unequal instantiation counts should render before->after count:\n{unequal}"
    );

    // Single-site multi-instantiation generic that shifted >50 lines within the same file
    // (e.g. editing code above it) still groups cleanly.
    let shifted_after = declared_profile(&[
        ("radix_sort__anon_10", "sort.zig", 240, 500),
        ("radix_sort__anon_20", "sort.zig", 240, 200),
    ]);
    let shifted = render(&shifted_after, Some(&ambig_before), &options());
    assert!(
        shifted.contains("radix_sort__anon* (2 instantiations)")
            && shifted.contains("-30.0%")
            && !shifted.contains("gone")
            && !shifted.contains("new"),
        "shifted single-site monomorphizations in same file should group:\n{shifted}"
    );

    // 4. Explicit --rewrite-symbol runs first before compiler suffix pairing.
    let rule =
        microscope_engine::profiler::SymbolRewrite::parse("radix_sort__anon_165876=custom_sort")
            .expect("parse rule");
    let rule2 =
        microscope_engine::profiler::SymbolRewrite::parse("radix_sort__anon_166487=custom_sort")
            .expect("parse rule");
    let rw_before = before.with_rewritten_symbols(&[rule.clone(), rule2.clone()]);
    let rw_after = after.with_rewritten_symbols(&[rule, rule2]);
    let rw_out = render(&rw_after, Some(&rw_before), &options());
    assert!(
        rw_out.contains("custom_sort") && !rw_out.contains("custom_sort (was"),
        "user --rewrite-symbol runs first and matches exact name:\n{rw_out}"
    );

    // 5. JSON diff also pairs normalized symbols and records base_name.
    let keys = after.keys(Granularity::Function);
    let base_keys = before.keys(Granularity::Function);
    let query = microscope_engine::profiler::Query::default();
    let mut json_buf = Vec::new();
    json::write_report(
        &after,
        "bench",
        &keys,
        &query,
        Some((&before, "bench", &base_keys, &query)),
        json::JsonOptions {
            limit: 20,
            ..json::JsonOptions::default()
        },
        &mut json_buf,
    )
    .expect("json diff");
    let doc: serde_json::Value = serde_json::from_slice(&json_buf).expect("valid json");
    let diff_funcs = doc["diff"]["functions"].as_array().expect("diff functions");
    assert!(
        diff_funcs
            .iter()
            .any(|f| f["name"] == "radix_sort__anon_166487"
                && f["base_name"] == "radix_sort__anon_165876"
                && f["status"] == "changed"),
        "expected normalized JSON diff entry: {diff_funcs:?}"
    );
}

#[test]
fn base_diff_marks_delegating_function_with_zero_own_as_changed_not_gone() {
    // `put` had own cost 1000 in `before`, and in `after` delegates to `put_slot`
    // (own = 0, total = 1200). It is still present in `after`, so it must show
    // `-100.0%` / `"changed"`, not `"gone"`.
    let before = fixture(
        "cycles",
        &[
            (&[("main", 1), ("put@table_memory.zig", 576)], 1000),
            (&[("main", 1), ("removed@table_memory.zig", 10)], 500),
        ],
    );
    let after = fixture(
        "cycles",
        &[(
            &[
                ("main", 1),
                ("put@table_memory.zig", 788),
                ("put_slot@table_memory.zig", 800),
            ],
            1200,
        )],
    );

    let text = render(&after, Some(&before), &options());
    let put_line = text
        .lines()
        .find(|line| line.contains("put [") || line.trim_end().ends_with("  put"))
        .unwrap_or_else(|| panic!("expected put row in:\n{text}"));
    assert!(
        put_line.contains("-100.0%") && !put_line.contains("gone"),
        "delegating `put` should be `-100.0%`, not `gone`:\n{put_line}"
    );
    let removed_line = text
        .lines()
        .find(|line| line.contains("removed"))
        .unwrap_or_else(|| panic!("expected removed row in:\n{text}"));
    assert!(
        removed_line.contains("gone"),
        "truly absent `removed` should be `gone`:\n{removed_line}"
    );

    let keys = after.keys(Granularity::Function);
    let base_keys = before.keys(Granularity::Function);
    let query = microscope_engine::profiler::Query::default();
    let mut json_buf = Vec::new();
    json::write_report(
        &after,
        "tb-all",
        &keys,
        &query,
        Some((&before, "tb-main", &base_keys, &query)),
        json::JsonOptions {
            limit: 20,
            ..json::JsonOptions::default()
        },
        &mut json_buf,
    )
    .expect("json diff");
    let doc: serde_json::Value = serde_json::from_slice(&json_buf).expect("valid json");
    let diff_funcs = doc["diff"]["functions"].as_array().expect("diff functions");
    let put_entry = diff_funcs
        .iter()
        .find(|f| f["name"] == "put")
        .expect("put entry");
    assert_eq!(put_entry["status"], "changed");
    assert_eq!(put_entry["after_own"], 0);
    assert_eq!(put_entry["after_total"], 1200);
    let removed_entry = diff_funcs
        .iter()
        .find(|f| f["name"] == "removed")
        .expect("removed entry");
    assert_eq!(removed_entry["status"], "gone");
}
