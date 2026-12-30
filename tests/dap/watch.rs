use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, breakpoints, fixture};

async fn next_change(dap: &mut InProcessDap, thread: i64, id: &Value) -> String {
    let resumed = dap.send("continue", json!({"threadId": thread})).await;
    dap.success(resumed).await;
    let stop = dap.stopped(resumed.mark).await;
    assert_eq!(
        (stop.reason.as_str(), &stop.body["hitBreakpointIds"]),
        ("data breakpoint", &json!([id]))
    );
    stop.body["description"]
        .as_str()
        .expect("description")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched single-session DAP data-breakpoint test"
)]
async fn data_breakpoints_before_launch_and_live_write_access_address_and_console_sync() {
    // Pre-launch data breakpoints report unverified failure.
    let mut pre = InProcessDap::start("data breakpoints before launch");
    pre.initialize(Profile::DeferredLaunch).await;
    assert_eq!(
        pre.request("setDataBreakpoints", json!({"breakpoints": []}))
            .await,
        json!({"breakpoints": []})
    );
    let set = pre
        .request(
            "setDataBreakpoints",
            json!({"breakpoints": [{"dataId": "data-1", "accessType": "write"}]}),
        )
        .await;
    assert_eq!(
        (
            &breakpoints(&set)[0]["verified"],
            &breakpoints(&set)[0]["reason"]
        ),
        (&json!(false), &json!("failed"))
    );
    pre.disconnect_and_finish().await;

    // Live session: validation, variable write + readWrite, address watch, console disable/unwatch.
    let mut dap = InProcessDap::start("data breakpoints");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("watch-gcc-o0"),
            json!({"follow": "none"}),
            &Configuration {
                functions: vec!["scalar_stores".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}))
        .await;
    let frame = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await["stackFrames"][0]
        .clone();

    // Unwatchable values and invalid setDataBreakpoints entries.
    assert_eq!(
        dap.request(
            "dataBreakpointInfo",
            json!({"name": "no_such_value", "frameId": frame["id"]})
        )
        .await["dataId"],
        Value::Null
    );
    assert_eq!(
        dap.request(
            "dataBreakpointInfo",
            json!({"name": "watch_i32", "asAddress": true})
        )
        .await["description"],
        "'watch_i32' is not an address"
    );
    let dummy_addr = dap
        .request(
            "dataBreakpointInfo",
            json!({"name": "0x1000", "asAddress": true, "bytes": 4}),
        )
        .await;
    let bad = breakpoints(
        &dap.request(
            "setDataBreakpoints",
            json!({"breakpoints": [
                {"dataId": dummy_addr["dataId"], "accessType": "read"},
                {"dataId": "made-up"},
                {"dataId": dummy_addr["dataId"], "condition": "x = 1"},
            ]}),
        )
        .await,
    );
    assert!(bad.iter().all(|bp| bp["verified"] == false));

    // Variable write + id preservation + readWrite.
    let info = dap
        .request(
            "dataBreakpointInfo",
            json!({"name": "watch_i32", "frameId": frame["id"]}),
        )
        .await;
    assert_eq!(
        (&info["accessTypes"], &info["canPersist"]),
        (&json!(["write", "readWrite"]), &json!(false))
    );
    let set = dap
        .request(
            "setDataBreakpoints",
            json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
        )
        .await;
    let id = breakpoints(&set)[0]["id"].clone();
    assert_eq!(
        next_change(&mut dap, stop.thread, &id).await,
        "watch_i32 changed from 0 to 1"
    );
    let again = dap
        .request(
            "setDataBreakpoints",
            json!({"breakpoints": [{"dataId": info["dataId"], "accessType": "write"}]}),
        )
        .await;
    assert_eq!(breakpoints(&again)[0]["id"], id);
    assert_eq!(
        next_change(&mut dap, stop.thread, &id).await,
        "watch_i32 changed from 1 to 2"
    );

    // Watch by explicit memoryReference address.
    let frame = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await["stackFrames"][0]
        .clone();
    let reference = dap
        .request(
            "evaluate",
            json!({"expression": "watch_i32", "frameId": frame["id"], "context": "watch"}),
        )
        .await["memoryReference"]
        .as_str()
        .expect("memoryReference")
        .to_owned();
    let addr_info = dap
        .request(
            "dataBreakpointInfo",
            json!({"name": reference, "asAddress": true, "bytes": 4}),
        )
        .await;
    let addr_set = dap
        .request(
            "setDataBreakpoints",
            json!({"breakpoints": [{"dataId": addr_info["dataId"], "accessType": "write"}]}),
        )
        .await;
    let addr_id = breakpoints(&addr_set)[0]["id"].clone();
    assert!(
        next_change(&mut dap, stop.thread, &addr_id)
            .await
            .contains("changed")
    );

    // readWrite access stop (re-query dataBreakpointInfo for current stop's frame).
    let frame = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await["stackFrames"][0]
        .clone();
    let rw_info = dap
        .request(
            "dataBreakpointInfo",
            json!({"name": "watch_i32", "frameId": frame["id"]}),
        )
        .await;
    let rw = dap
        .request(
            "setDataBreakpoints",
            json!({"breakpoints": [{"dataId": rw_info["dataId"], "accessType": "readWrite"}]}),
        )
        .await;
    let rw_id = breakpoints(&rw)[0]["id"].clone();
    assert_eq!(
        next_change(&mut dap, stop.thread, &rw_id).await,
        "watch_i32 was accessed; it is 42"
    );

    // Console disable + unwatch emit DAP breakpoint changed/removed events.
    let frame = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await["stackFrames"][0]
        .clone();
    let mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"expression": "disable w3", "frameId": frame["id"], "context": "repl"}),
    )
    .await;
    let disabled = dap
        .event(mark, "breakpoint", |b| b["reason"] == "changed")
        .await;
    assert_eq!(
        (
            &disabled["breakpoint"]["id"],
            &disabled["breakpoint"]["verified"]
        ),
        (&rw_id, &json!(false))
    );

    let mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"expression": "unwatch all", "frameId": frame["id"], "context": "repl"}),
    )
    .await;
    let removed = dap
        .event(mark, "breakpoint", |b| b["reason"] == "removed")
        .await;
    assert_eq!(removed["breakpoint"]["id"], rw_id);
    assert_eq!(
        dap.request("setDataBreakpoints", json!({"breakpoints": []}))
            .await,
        json!({"breakpoints": []})
    );
    dap.disconnect_and_finish().await;
}
