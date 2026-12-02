use microscope_data::capture::builder::{CaptureBuilder, LineInput};
use microscope_data::capture::file::write;
use microscope_data::capture::records::{FrameKind, NONE};
use microscope_data::model::{Pid, Tid};
use serde_json::{Value, json};

use super::{Engine, MOST_OPEN, Slot, Status};

/// A capture whose samples sit in `leaf` called from main, `weight` each.
fn capture(leaf: &str, samples: u64) -> Vec<u8> {
    let mut builder = CaptureBuilder::new();
    builder.setting("start", "0");
    builder.setting("end", "1000000");
    builder.setting("weight", "nanoseconds");
    let module = builder.module("/bin/app", None, [1; 16], 4096);
    let mut frame = |address, function| {
        let frame = builder.frame(FrameKind::Native, module, address, 0);
        builder.symbolize(
            frame,
            NONE,
            &[LineInput {
                function,
                file: Some("/src/app.rs"),
                line: 3,
                column: 1,
                declared: None,
                role: 0,
            }],
        );
        frame
    };
    let main = frame(0x10, "main");
    let leaf = frame(0x20, leaf);
    let stack = builder.stack(&[leaf, main]);
    let thread = builder.thread(Pid::new(7), Tid::new(7), 0);
    for at in 0..samples {
        builder.sample(thread, i64::try_from(at).unwrap() * 10, 5, stack, NONE);
    }
    let mut bytes = Vec::new();
    write(&builder.finish(), &mut bytes).unwrap();
    bytes
}

fn meta(id: &str) -> Vec<u8> {
    json!({ "id": id, "name": format!("{id}.usprof") })
        .to_string()
        .into_bytes()
}

fn ask(engine: &Engine, slot: u32, method: &str, params: &Value) -> Value {
    let request = json!({ "method": method, "params": params }).to_string();
    let answer = engine.query(Slot(slot), request.as_bytes()).unwrap();
    serde_json::from_slice(&answer.json).unwrap()
}

#[test]
fn opens_a_capture_and_answers_like_capture_view() {
    let mut engine = Engine::new();
    let opened = engine
        .open(Slot(0), &meta("a"), &capture("work", 4))
        .unwrap();
    let file: Value = serde_json::from_slice(&opened.json).unwrap();
    assert_eq!(file["chunks"], 1);
    assert_eq!(file["truncated"], false);

    let summary = ask(&engine, 0, "profile", &json!({}));
    assert_eq!(summary["name"], "a.usprof");
    assert_eq!(summary["samples"], 4);
    assert_eq!(summary["weight"], 20);

    let request = json!({ "method": "profileTree", "params": { "profile": "a" } }).to_string();
    let tree = engine.query(Slot(0), request.as_bytes()).unwrap();
    let head: Value = serde_json::from_slice(&tree.json).unwrap();
    assert_eq!(head["nodes"], 2);
    // own and total as f64, then key and depth as u32: 24 bytes a node.
    assert_eq!(tree.binary.len(), 2 * 24);
}

#[test]
fn diffs_against_another_open_capture_by_id() {
    let mut engine = Engine::new();
    engine
        .open(Slot(0), &meta("head"), &capture("work", 6))
        .unwrap();
    engine
        .open(Slot(1), &meta("base"), &capture("work", 2))
        .unwrap();

    let params = json!({ "profile": "head", "base": { "profile": "base" } });
    let functions = ask(&engine, 0, "profileFunctions", &params);
    assert_eq!(functions["base"]["weight"], 10);
    assert_eq!(functions["weight"], 30);

    engine.close(Slot(1));
    let request = json!({ "method": "profileFunctions", "params": params }).to_string();
    assert!(engine.query(Slot(0), request.as_bytes()).is_err());
}

#[test]
fn reopening_a_slot_replaces_its_capture() {
    let mut engine = Engine::new();
    engine
        .open(Slot(3), &meta("a"), &capture("work", 1))
        .unwrap();
    engine
        .open(Slot(3), &meta("a"), &capture("work", 9))
        .unwrap();
    assert_eq!(engine.len(), 1);
    assert_eq!(ask(&engine, 3, "profile", &json!({}))["samples"], 9);
    assert!(engine.close(Slot(3)));
    assert!(!engine.close(Slot(3)));
    assert!(engine.is_empty());
}

#[test]
fn refuses_what_it_cannot_answer() {
    let mut engine = Engine::new();
    let bytes = capture("work", 1);

    let none = engine
        .query(Slot(0), br#"{"method":"profile"}"#)
        .unwrap_err();
    assert_eq!(none.status, Status::Invalid);

    engine.open(Slot(0), &meta("a"), &bytes).unwrap();
    let unknown = engine.query(Slot(0), br#"{"method":"nope"}"#).unwrap_err();
    assert_eq!(unknown.status, Status::Invalid);
    let malformed = engine.query(Slot(0), b"{").unwrap_err();
    assert_eq!(malformed.status, Status::Invalid);

    let twice = engine.open(Slot(1), &meta("a"), &bytes).unwrap_err();
    assert_eq!(twice.status, Status::Invalid);
    assert!(engine.open(Slot(1), b"{}", &bytes).is_err());
    assert!(engine.open(Slot(1), &meta(""), &bytes).is_err());

    for slot in 1..u32::try_from(MOST_OPEN).unwrap() {
        engine
            .open(Slot(slot), &meta(&slot.to_string()), &bytes)
            .unwrap();
    }
    let full = engine.open(Slot(99), &meta("x"), &bytes).unwrap_err();
    assert_eq!(full.status, Status::Invalid);
    assert_eq!(engine.len(), MOST_OPEN);
}

#[test]
fn damaged_files_fail_with_a_reason_and_leave_the_slot_alone() {
    let mut engine = Engine::new();
    let bytes = capture("work", 3);
    engine.open(Slot(0), &meta("a"), &bytes).unwrap();

    let not = engine
        .open(Slot(0), &meta("a"), b"definitely not a capture file")
        .unwrap_err();
    assert_eq!(not.status, Status::Failed);
    assert!(
        not.message.contains("not a microscope capture"),
        "{}",
        not.message
    );

    // Every cut of the file either opens what is whole or fails cleanly; none panics.
    for cut in 0..bytes.len() {
        if let Ok(answer) = engine.open(Slot(1), &meta("cut"), &bytes[..cut]) {
            let file: Value = serde_json::from_slice(&answer.json).unwrap();
            assert_eq!(file["truncated"], true, "a cut at {cut} opened as whole");
        }
    }
    assert_eq!(ask(&engine, 0, "profile", &json!({}))["samples"], 3);
}
