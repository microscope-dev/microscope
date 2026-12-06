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
