//! The native half of the WASM parity check. It writes the fixture captures the web tests use
//! and records native `CaptureView`'s answers to a fixed set of queries; web/test/parity.test.ts
//! runs the same queries through the wasm32 build and requires the same bytes.
//!
//! Set `MICROSCOPE_UPDATE_PARITY=1` to rewrite the committed files after a deliberate change.

#[path = "fixtures/shop.rs"]
mod shop;

use std::path::{Path, PathBuf};

use microscope_data::capture::file::write;
use microscope_wasm::{Engine, Slot};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/test/fixtures/captures")
}

fn updating() -> bool {
    std::env::var_os("MICROSCOPE_UPDATE_PARITY").is_some()
}

/// Checks `bytes` against the committed file, or writes it when updating.
fn committed(name: &str, bytes: &[u8]) {
    let path = dir().join(name);
    if updating() {
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let on_disk = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run with MICROSCOPE_UPDATE_PARITY=1",
            path.display()
        )
    });
    // oxfmt owns how the JSON is laid out, so compare what it says, not its bytes.
    let same = if Path::new(name).extension().is_some_and(|ext| ext == "json") {
        serde_json::from_slice::<Value>(&on_disk).unwrap()
            == serde_json::from_slice::<Value>(bytes).unwrap()
    } else {
        on_disk == bytes
    };
    assert!(
        same,
        "{name} is stale; run with MICROSCOPE_UPDATE_PARITY=1 and commit it"
    );
}

fn encode(capture: &microscope_data::capture::Capture) -> Vec<u8> {
    let mut bytes = Vec::new();
    write(capture, &mut bytes).unwrap();
    bytes
}

/// A SHA-256 digest in hex. Digests keep the committed file small while still pinning every
/// byte of an answer.
fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            write!(out, "{byte:02x}").unwrap();
            out
        })
}

/// Queries every pane makes, over the whole capture and a slice of it.
fn queries(id: &str, base: Option<&str>, focus: Option<&str>) -> Vec<(String, Value)> {
    let slice = json!([0, 900_000_000]);
    let mut out = vec![
        ("profile".to_owned(), json!({})),
        ("profileTree".to_owned(), json!({ "profile": id })),
        (
            "profileTree".to_owned(),
            json!({ "profile": id, "range": slice }),
        ),
        (
            "profileTree".to_owned(),
            json!({ "profile": id, "invert": true }),
        ),
        ("profileFunctions".to_owned(), json!({ "profile": id })),
        (
            "profileFunctions".to_owned(),
            json!({ "profile": id, "range": slice }),
        ),
        (
            "profileFunctions".to_owned(),
            json!({ "profile": id, "granularity": "line" }),
        ),
        (
            "profileTimeline".to_owned(),
            json!({ "profile": id, "buckets": 64 }),
        ),
        (
            "profileZones".to_owned(),
            json!({ "profile": id, "width": 400 }),
        ),
        ("syscallSummary".to_owned(), json!({ "profile": id })),
        (
            "syscallSummary".to_owned(),
            json!({ "profile": id, "group": "thread" }),
        ),
        (
            "syscallHeatmap".to_owned(),
            json!({ "profile": id, "buckets": 32 }),
        ),
        (
            "syscallLog".to_owned(),
            json!({ "profile": id, "offset": 0, "limit": 50 }),
        ),
        ("syscallFiles".to_owned(), json!({ "profile": id })),
        ("syscallProcesses".to_owned(), json!({ "profile": id })),
        ("syscallNetwork".to_owned(), json!({ "profile": id })),
        ("syscallInFlight".to_owned(), json!({})),
        ("profileInspect".to_owned(), json!({})),
        (
            "syscallDetail".to_owned(),
            json!({ "profile": id, "call": "read" }),
        ),
        (
            "profileZoneStats".to_owned(),
            json!({ "profile": id, "name": "request" }),
        ),
    ];
    if let Some(name) = focus {
        // Only the shop fixtures trace syscalls. Their first calls are openat, read, write,
        // and futex, whose arguments decode through the syscall tables.
        for event in 0..6 {
            out.push((
                "syscallCall".to_owned(),
                json!({ "profile": id, "event": event }),
            ));
        }
        let transforms = json!([{ "op": "focus", "name": name }]);
        out.push((
            "profileTree".to_owned(),
            json!({ "profile": id, "transforms": transforms }),
        ));
        out.push((
            "profileLines".to_owned(),
            json!({ "profile": id, "function": name }),
        ));
    }
    if let Some(base) = base {
        let diff = json!({ "profile": id, "base": { "profile": base } });
        out.push(("profileTree".to_owned(), diff.clone()));
        out.push(("profileFunctions".to_owned(), diff));
    }
    out
}

/// A fixture's name, bytes, the capture it diffs against, and a function to focus on.
type File<'a> = (&'a str, &'a [u8], Option<&'a str>, Option<&'a str>);

#[test]
fn fixtures_and_native_answers_are_committed() {
    let base = encode(&shop::capture(shop::Build::Base));
    let head = encode(&shop::capture(shop::Build::Head));
    // Writing is deterministic, or the committed files would churn.
    assert_eq!(base, encode(&shop::capture(shop::Build::Base)));
    committed("shop-base.usprof", &base);
    committed("shop-head.usprof", &head);

    let recorded = std::fs::read(dir().join("sh.usprof")).unwrap();
    let files: [File<'_>; 3] = [
        (
            "shop-head.usprof",
            &head,
            Some("shop-base.usprof"),
            Some("parse_json"),
        ),
        ("shop-base.usprof", &base, None, Some("render_page")),
        ("sh.usprof", &recorded, None, None),
    ];

    let mut engine = Engine::new();
    for (slot, (name, bytes, ..)) in (0..).zip(&files) {
        let meta = json!({ "id": name, "name": name }).to_string();
        engine.open(Slot(slot), meta.as_bytes(), bytes).unwrap();
    }

    let mut cases = Vec::new();
    for (slot, (name, _, base, focus)) in (0..).zip(&files) {
        for (method, params) in queries(name, *base, *focus) {
            let request = json!({ "method": method, "params": params }).to_string();
            let answer = engine
                .query(Slot(slot), request.as_bytes())
                .unwrap_or_else(|error| panic!("{name} {request}: {error}"));
            // The answer must be real data, or parity would prove nothing.
            assert!(answer.json.len() > 2, "{name} {method} answered nothing");
            cases.push(json!({
                "file": name,
                "method": method,
                "params": params,
                "jsonLength": answer.json.len(),
                "json": digest(&answer.json),
                "binaryLength": answer.binary.len(),
                "binary": digest(&answer.binary),
            }));
        }
    }

    let tree = cases
        .iter()
        .find(|case| case["file"] == "shop-head.usprof" && case["method"] == "profileTree")
        .unwrap();
    assert!(
        tree["binaryLength"].as_u64().unwrap() > 100,
        "the tree carries columns"
    );

    let mut text = serde_json::to_string_pretty(&json!({ "cases": cases })).unwrap();
    text.push('\n');
    committed("parity.json", text.as_bytes());
}

/// Extracts top-level `(field_name, optional)` pairs from a TypeScript `export interface Name { ... }`
/// block in `source`, skipping nested object braces.
fn ts_interface_fields(source: &str, interface_name: &str) -> Vec<(String, bool)> {
    let header = format!("export interface {interface_name} {{");
    let start = source
        .find(&header)
        .unwrap_or_else(|| panic!("missing `{header}` in TS source"));
    let body = &source[start + header.len()..];
    let mut fields = Vec::new();
    let mut depth = 0_usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if depth == 0 && trimmed == "}" {
            break;
        }
        if depth == 0
            && !trimmed.is_empty()
            && !trimmed.starts_with("//")
            && !trimmed.starts_with("/*")
            && !trimmed.starts_with('*')
            && let Some((lhs, _)) = trimmed.split_once(':')
        {
            let lhs = lhs.trim();
            let (name, optional) = lhs
                .strip_suffix('?')
                .map_or((lhs, false), |stripped| (stripped.trim(), true));
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                fields.push((name.to_owned(), optional));
            }
        }
        for ch in trimmed.chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    assert!(
        !fields.is_empty(),
        "parsed zero fields for TS interface `{interface_name}`"
    );
    fields
}

fn assert_json_matches_ts_interface(
    value: &Value,
    ts_source: &str,
    interface_name: &str,
    context: &str,
) {
    let object = value
        .as_object()
        .unwrap_or_else(|| panic!("{context}: expected JSON object for `{interface_name}`"));
    let fields = ts_interface_fields(ts_source, interface_name);
    for (field, optional) in &fields {
        if !optional {
            assert!(
                object.contains_key(field),
                "{context}: Rust JSON for `{interface_name}` is missing required TS field `{field}` (keys: {:?})",
                object.keys().collect::<Vec<_>>(),
            );
        }
    }
}

/// Verifies field-level parity between `microscope_capture::view::protocol` JSON
/// answers and the TypeScript response interfaces in `web/src/profiler/`.
#[test]
fn protocol_ts_interfaces_match_serialized_json_fields() {
    let web_profiler = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src/profiler");
    let model_ts = std::fs::read_to_string(web_profiler.join("model.ts")).unwrap();
    let lanes_ts = std::fs::read_to_string(web_profiler.join("lanes.ts")).unwrap();
    let syscalls_ts = std::fs::read_to_string(web_profiler.join("panes/SyscallsPane.tsx")).unwrap();

    let base = encode(&shop::capture(shop::Build::Base));
    let head = encode(&shop::capture(shop::Build::Head));
    let mut engine = Engine::new();
    engine
        .open(
            Slot(0),
            json!({ "id": "head", "name": "head" })
                .to_string()
                .as_bytes(),
            &head,
        )
        .unwrap();
    engine
        .open(
            Slot(1),
            json!({ "id": "base", "name": "base" })
                .to_string()
                .as_bytes(),
            &base,
        )
        .unwrap();

    let query_json = |method: &str, params: Value| -> Value {
        let req = json!({ "method": method, "params": params }).to_string();
        let answer = engine.query(Slot(0), req.as_bytes()).unwrap();
        serde_json::from_slice(&answer.json).unwrap()
    };

    // Summary + ThreadInfo
    let summary = query_json("profile", json!({}));
    assert_json_matches_ts_interface(&summary, &model_ts, "Summary", "profile");
    let thread = summary["threads"].as_array().unwrap().first().unwrap();
    assert_json_matches_ts_interface(thread, &model_ts, "ThreadInfo", "profile.threads[0]");

    // TreeAnswer + ProfileKey + BaseWeight (with diff base populated)
    let tree = query_json(
        "profileTree",
        json!({ "profile": "head", "base": { "profile": "base" } }),
    );
    assert_json_matches_ts_interface(&tree, &model_ts, "TreeAnswer", "profileTree");
    assert_json_matches_ts_interface(
        tree["keys"].as_array().unwrap().first().unwrap(),
        &model_ts,
        "ProfileKey",
        "profileTree.keys[0]",
    );
    assert_json_matches_ts_interface(&tree["base"], &model_ts, "BaseWeight", "profileTree.base");

    // FunctionsAnswer + CostRow
    let functions = query_json(
        "profileFunctions",
        json!({ "profile": "head", "base": { "profile": "base" } }),
    );
    assert_json_matches_ts_interface(&functions, &model_ts, "FunctionsAnswer", "profileFunctions");
    assert_json_matches_ts_interface(
        functions["rows"].as_array().unwrap().first().unwrap(),
        &model_ts,
        "CostRow",
        "profileFunctions.rows[0]",
    );

    // TimelineAnswer, ZonesAnswer, HeatmapAnswer
    let timeline = query_json(
        "profileTimeline",
        json!({ "profile": "head", "buckets": 32 }),
    );
    assert_json_matches_ts_interface(&timeline, &lanes_ts, "TimelineAnswer", "profileTimeline");

    let zones = query_json("profileZones", json!({ "profile": "head", "width": 400 }));
    assert_json_matches_ts_interface(&zones, &lanes_ts, "ZonesAnswer", "profileZones");

    let heatmap = query_json(
        "syscallHeatmap",
        json!({ "profile": "head", "buckets": 32 }),
    );
    assert_json_matches_ts_interface(&heatmap, &lanes_ts, "HeatmapAnswer", "syscallHeatmap");

    // SyscallSummaryAnswer + SyscallRow (including Losses::skipped parity)
    let syscalls = query_json("syscallSummary", json!({ "profile": "head" }));
    assert_json_matches_ts_interface(
        &syscalls,
        &syscalls_ts,
        "SyscallSummaryAnswer",
        "syscallSummary",
    );
    assert_json_matches_ts_interface(
        syscalls["rows"].as_array().unwrap().first().unwrap(),
        &syscalls_ts,
        "SyscallRow",
        "syscallSummary.rows[0]",
    );
    let lost = syscalls["lost"].as_object().unwrap();
    for key in ["dropped", "unseen", "capped", "overflowed", "skipped"] {
        assert!(
            lost.contains_key(key),
            "syscallSummary.lost missing `{key}`"
        );
    }
}

/// Writes the 10 MB capture the browser benchmark opens (`just wasm-bench`). Ignored by
/// default: it is a benchmark input, not a check.
#[test]
#[ignore = "writes the benchmark capture; run by just wasm-bench"]
fn write_bench_capture() {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/wasm-bench");
    std::fs::create_dir_all(&out).unwrap();
    let bytes = encode(&shop::scaled(shop::Build::Head, 60_000, 72));
    println!("bench capture: {} bytes", bytes.len());
    assert!(
        bytes.len() > 9_000_000,
        "the benchmark capture is only {} bytes",
        bytes.len()
    );
    std::fs::write(out.join("shop-10mb.usprof"), bytes).unwrap();
}
