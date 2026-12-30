use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, fixture, line_of, source};

async fn scope(dap: &mut InProcessDap, frame: &Value, name: &str) -> Value {
    dap.request("scopes", json!({"frameId": frame["id"]})).await["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .find(|scope| scope["name"] == name)
        .expect("scope")["variablesReference"]
        .clone()
}

async fn row(dap: &mut InProcessDap, reference: &Value, name: &str) -> Value {
    dap.request("variables", json!({"variablesReference": reference}))
        .await["variables"]
        .as_array()
        .expect("variables")
        .iter()
        .find(|variable| variable["name"] == name)
        .unwrap_or_else(|| panic!("no {name}"))
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched single-session DAP variable and memory write test"
)]
async fn set_variable_set_expression_and_write_memory() {
    let path = source("c/variables.c");
    let mut dap = InProcessDap::start("writes");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("variables-gcc-o0"),
            json!({}),
            &Configuration {
                sources: vec![(
                    path.clone(),
                    vec![line_of(&path, "return **pointer_pointer")],
                )],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    dap.request(
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": []}),
    )
    .await;
    let frames = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await["stackFrames"]
        .as_array()
        .expect("frames")
        .clone();
    let locals = scope(&mut dap, &frames[0], "Locals").await;
    let pointee = row(&mut dap, &locals, "pointee").await;
    let pair = row(&mut dap, &locals, "pair").await;
    assert_eq!(pointee["presentationHint"]["attributes"], json!([]));
    assert_eq!(pair["presentationHint"]["attributes"], json!(["readOnly"]));

    // writeMemory + memory event + readMemory round-trip + error paths
    let reference = pointee["memoryReference"].clone();
    let mark = dap.mark();
    let written = dap
        .request(
            "writeMemory",
            json!({"memoryReference": reference, "data": "BwAAAA=="}),
        )
        .await;
    assert_eq!(written["bytesWritten"], 4);
    let mem_ev = dap.event(mark, "memory", |_| true).await;
    assert_eq!(
        (&mem_ev["memoryReference"], &mem_ev["count"]),
        (&reference, &json!(4))
    );
    assert_eq!(row(&mut dap, &locals, "pointee").await["value"], "7");
    assert_eq!(
        dap.request(
            "readMemory",
            json!({"memoryReference": reference, "count": 4})
        )
        .await["data"],
        "BwAAAA=="
    );
    assert_eq!(
        dap.request_error(
            "writeMemory",
            json!({"memoryReference": reference, "data": "not base64!"})
        )
        .await,
        "the data is not base64"
    );
    assert_eq!(
        dap.request_error(
            "writeMemory",
            json!({"memoryReference": "0x8", "data": "AA=="})
        )
        .await,
        "memory at 0x8 cannot be written"
    );

    // setVariable + invalidated event + setExpression + narrowing/readOnly rejections
    let mark = dap.mark();
    let set = dap
        .request(
            "setVariable",
            json!({"variablesReference": locals, "name": "pointee", "value": "pointee + 93"}),
        )
        .await;
    assert_eq!(
        (&set["value"], &set["type"]),
        (&json!("100"), &json!("int"))
    );
    dap.event(mark, "invalidated", |body| {
        body["areas"] == json!(["variables"])
    })
    .await;
    assert_eq!(
        dap.request(
            "evaluate",
            json!({"expression": "*pointer", "frameId": frames[0]["id"], "context": "watch"})
        )
        .await["result"],
        "100"
    );
    assert_eq!(
        dap.request(
            "setExpression",
            json!({"expression": "signed_int", "value": "5", "frameId": frames[1]["id"]})
        )
        .await["value"],
        "5"
    );
    let main_locals = scope(&mut dap, &frames[1], "Locals").await;
    assert_eq!(
        dap.request_error(
            "setVariable",
            json!({"variablesReference": main_locals, "name": "unsigned_character", "value": "300"})
        )
        .await,
        "300 does not fit `unsigned char` exactly"
    );
    assert!(
        dap.request_error(
            "setVariable",
            json!({"variablesReference": locals, "name": "pair", "value": "1"})
        )
        .await
        .contains("cannot be assigned")
    );

    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true).await,
        json!({"exitCode": 1})
    );
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched single-session DAP goto and register write test"
)]
async fn goto_targets_and_innermost_register_writes() {
    let path = source("c/jump.c");
    let mut dap = InProcessDap::start("goto and registers");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("jump"),
            json!({}),
            &Configuration {
                sources: vec![(path.clone(), vec![line_of(&path, "jump: start")])],
                ..Configuration::default()
            },
        )
        .await;
    let thread = dap.stopped(started.mark).await.thread;
    dap.request(
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": []}),
    )
    .await;

    let frames = dap.request("stackTrace", json!({"threadId": thread})).await["stackFrames"]
        .as_array()
        .expect("frames")
        .clone();
    let caller = scope(&mut dap, &frames[1], "Registers").await;
    assert_eq!(
        row(&mut dap, &caller, "rbx").await["presentationHint"]["attributes"],
        json!(["readOnly"])
    );
    let registers = scope(&mut dap, &frames[0], "Registers").await;
    let rax = row(&mut dap, &registers, "rax").await;
    assert_eq!(
        (&rax["presentationHint"]["attributes"], &rax["evaluateName"]),
        (&json!([]), &json!("$rax"))
    );
    assert_eq!(
        dap.request(
            "setVariable",
            json!({"variablesReference": registers, "name": "rax", "value": "0x2a"})
        )
        .await["value"],
        "0x000000000000002a"
    );
    let rip = row(&mut dap, &registers, "rip").await;
    let mark = dap.mark();
    dap.request(
        "setVariable",
        json!({"variablesReference": registers, "name": "rip", "value": rip["value"]}),
    )
    .await;
    assert_eq!(dap.stopped(mark).await.reason, "goto");

    let target = line_of(&path, "jump: target");
    let targets = dap
        .request(
            "gotoTargets",
            json!({"source": {"path": path}, "line": target}),
        )
        .await["targets"]
        .as_array()
        .expect("targets")
        .clone();
    assert_eq!((targets.len(), &targets[0]["line"]), (1, &json!(target)));
    let mark = dap.mark();
    dap.request(
        "goto",
        json!({"threadId": thread, "targetId": targets[0]["id"]}),
    )
    .await;
    assert_eq!(dap.stopped(mark).await.reason, "goto");
    assert_eq!(
        dap.request("stackTrace", json!({"threadId": thread})).await["stackFrames"][0]["line"],
        json!(target)
    );
    assert_eq!(
        dap.request_error(
            "goto",
            json!({"threadId": thread, "targetId": targets[0]["id"]})
        )
        .await,
        "the goto target belongs to an earlier stop"
    );
    let elsewhere = dap
        .request(
            "gotoTargets",
            json!({"source": {"path": path}, "line": line_of(&path, "jump: call")}),
        )
        .await;
    assert!(
        dap.request_error(
            "goto",
            json!({"threadId": thread, "targetId": elsewhere["targets"][0]["id"]})
        )
        .await
        .contains("has no code in the function the thread is stopped in")
    );

    let resumed = dap.send("continue", json!({"threadId": thread})).await;
    dap.success(resumed).await;
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true).await,
        json!({"exitCode": 100})
    );
    dap.disconnect_and_finish().await;
}
