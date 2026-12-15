use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Profile, Stopped, breakpoints, fixture};

fn stopped_in(dap: &mut Dap, program: &str, function: &str) -> (Stopped, Value) {
    let started = dap.launch(
        Profile::VsCode,
        &fixture(program),
        json!({"follow": "none"}),
        &Configuration {
            functions: vec![function.to_owned()],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let frame =
        dap.request("stackTrace", json!({"threadId": stop.thread}))["stackFrames"][0].clone();

    (stop, frame)
}

fn next_change(dap: &mut Dap, thread: i64, id: &Value) -> String {
    let resumed = dap.send("continue", json!({"threadId": thread}));
    dap.success(resumed);
    let stop = dap.stopped(resumed.mark);
    assert_eq!(stop.reason, "data breakpoint");
    assert_eq!(stop.body["hitBreakpointIds"], json!([id]));
    stop.body["description"]
        .as_str()
        .expect("description")
        .to_owned()
}

#[test]
fn write_data_breakpoints_stop_when_the_value_changes_and_say_how() {
    let mut dap = Dap::start("data breakpoints");
    let (stop, frame) = stopped_in(&mut dap, "watch-gcc-o0", "scalar_stores");
    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}));
    unwatchable_values_say_why(&mut dap, &frame);
    let info = dap.request(
        "dataBreakpointInfo",
        json!({"name": "watch_i32", "frameId": frame["id"]}),
    );
    assert_eq!(info["accessTypes"], json!(["write", "readWrite"]));
    assert_eq!(info["canPersist"], false);
    assert!(
        info["description"]
            .as_str()
            .is_some_and(|text| text.starts_with("watch_i32 (4 bytes at 0x"))
    );
    let set = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
    );
    let id = breakpoints(&set)[0]["id"].clone();
    assert_eq!(breakpoints(&set)[0]["verified"], true);
    assert_eq!(
        next_change(&mut dap, stop.thread, &id),
        "watch_i32 changed from 0 to 1"
    );

    let again = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
    );
    assert_eq!(breakpoints(&again)[0]["id"], id);
    assert_eq!(
        next_change(&mut dap, stop.thread, &id),
        "watch_i32 changed from 1 to 2"
    );
    assert_eq!(
        next_change(&mut dap, stop.thread, &id),
        "watch_i32 changed from 2 to 42"
    );

    let frame =
        dap.request("stackTrace", json!({"threadId": stop.thread}))["stackFrames"][0].clone();
    let info = dap.request(
        "dataBreakpointInfo",
        json!({"name": "watch_i32", "frameId": frame["id"]}),
    );
    let access = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "readWrite"}]}),
    );
    assert_eq!(breakpoints(&access)[0]["verified"], true);
    let access_id = breakpoints(&access)[0]["id"].clone();
    assert_ne!(access_id, id);
    assert_eq!(
        next_change(&mut dap, stop.thread, &access_id),
        "watch_i32 was accessed; it is 42"
    );

    dap.request("setDataBreakpoints", json!({"breakpoints": []}));
    dap.request("setExceptionBreakpoints", json!({"filters": []}));
    dap.request(
        "setFunctionBreakpoints",
        json!({"breakpoints": [{"name": "store_then_breakpoint"}]}),
    );
    let resumed = dap.send("continue", json!({"threadId": stop.thread}));
    dap.success(resumed);
    assert_eq!(dap.stopped(resumed.mark).reason, "function breakpoint");
    dap.finish();
}

fn unwatchable_values_say_why(dap: &mut Dap, frame: &Value) {
    let missing = dap.request(
        "dataBreakpointInfo",
        json!({"name": "no_such_value", "frameId": frame["id"]}),
    );
    assert_eq!(missing["dataId"], Value::Null);
    assert!(
        missing["description"]
            .as_str()
            .is_some_and(|text| text.contains("no_such_value"))
    );
    let unknown_row = dap.request(
        "dataBreakpointInfo",
        json!({"name": "x", "variablesReference": 999_999}),
    );
    assert_eq!(unknown_row["dataId"], Value::Null);

    let info = dap.request(
        "dataBreakpointInfo",
        json!({"name": "0x1000", "asAddress": true, "bytes": 4}),
    );
    assert_eq!(info["description"], "4 bytes at 0x1000");

    let set = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [
            {"dataId": info["dataId"], "accessType": "read"},
            {"dataId": "made-up"},
            {"dataId": info["dataId"], "condition": "x = 1"},
        ]}),
    );
    let set = breakpoints(&set);
    assert!(set.iter().all(|breakpoint| breakpoint["verified"] == false));
    assert!(
        set[0]["message"]
            .as_str()
            .is_some_and(|text| text.contains("read")),
        "{set:?}"
    );
    assert_eq!(
        set[1]["message"],
        "unknown data id 'made-up'; ask for it with dataBreakpointInfo"
    );
    assert_eq!(
        set[2]["message"],
        "invalid condition: conditions and log messages cannot assign; compare with `==`"
    );
}

#[test]
fn addresses_are_watched_as_memory_a_client_names_by_address() {
    let mut dap = Dap::start("address data breakpoints");
    let (stop, frame) = stopped_in(&mut dap, "watch-gcc-o0", "scalar_stores");
    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}));
    let reference = dap.request(
        "evaluate",
        json!({"expression": "watch_i32", "frameId": frame["id"], "context": "watch"}),
    )["memoryReference"]
        .as_str()
        .expect("watch_i32 is in memory")
        .to_owned();
    let info = dap.request(
        "dataBreakpointInfo",
        json!({"name": reference, "asAddress": true, "bytes": 4}),
    );

    let address = u64::from_str_radix(reference.trim_start_matches("0x"), 16).expect("hex");
    assert_eq!(info["description"], format!("4 bytes at {address:#x}"));
    let set = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
    );
    let id = breakpoints(&set)[0]["id"].clone();
    let change = next_change(&mut dap, stop.thread, &id);
    assert!(change.contains("changed"), "{change}");

    let refused = dap.request(
        "dataBreakpointInfo",
        json!({"name": "watch_i32", "asAddress": true}),
    );
    assert_eq!(refused["dataId"], Value::Null);
    assert_eq!(refused["description"], "'watch_i32' is not an address");
    dap.finish();
}

#[test]
fn data_breakpoints_the_console_disables_or_removes_stay_so_in_the_client() {
    let mut dap = Dap::start("console unwatch");
    let (stop, frame) = stopped_in(&mut dap, "watch-gcc-o0", "scalar_stores");
    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}));
    let info = dap.request(
        "dataBreakpointInfo",
        json!({"name": "watch_i32", "frameId": frame["id"]}),
    );
    let set = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
    );
    let id = breakpoints(&set)[0]["id"].clone();

    let mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"expression": "disable w1", "frameId": frame["id"], "context": "repl"}),
    );
    let disabled = dap.event(mark, "breakpoint", |body| body["reason"] == "changed");
    let unverified = (
        id.clone(),
        json!(false),
        json!("disabled; enable w1 in the debug console"),
    );
    let row = |breakpoint: &Value| {
        (
            breakpoint["id"].clone(),
            breakpoint["verified"].clone(),
            breakpoint["message"].clone(),
        )
    };

    assert_eq!(row(&disabled["breakpoint"]), unverified);
    let again = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
    );
    assert_eq!(row(&breakpoints(&again)[0]), unverified);

    let mark = dap.mark();
    let output = dap.request(
        "evaluate",
        json!({"expression": "unwatch all", "frameId": frame["id"], "context": "repl"}),
    );
    assert!(
        output["result"]
            .as_str()
            .is_some_and(|text| text.contains("1 watchpoint")),
        "{output}"
    );
    let removed = dap.event(mark, "breakpoint", |body| body["reason"] == "removed");
    assert_eq!(removed["breakpoint"]["id"], id);

    let cleared = dap.request("setDataBreakpoints", json!({"breakpoints": []}));
    assert_eq!(cleared, json!({"breakpoints": []}));

    dap.request("setExceptionBreakpoints", json!({"filters": []}));
    let resumed = dap.send("continue", json!({"threadId": stop.thread}));
    dap.success(resumed);
    let (kind, _) = dap.next_event(resumed.mark, &["stopped", "exited"]);
    assert_eq!(kind, "exited");
    dap.finish();
}

#[test]
fn data_breakpoints_before_a_program_is_loaded_wait_unverified() {
    let mut dap = Dap::start("data breakpoints before launch");
    dap.initialize(Profile::DeferredLaunch);
    assert_eq!(
        dap.request("setDataBreakpoints", json!({"breakpoints": []})),
        json!({"breakpoints": []})
    );
    let set = dap.request(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": "data-1", "accessType": "write"}]}),
    );
    assert_eq!(
        (
            &breakpoints(&set)[0]["verified"],
            &breakpoints(&set)[0]["reason"]
        ),
        (&json!(false), &json!("failed"))
    );
    dap.finish();
}
