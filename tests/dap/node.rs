use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, Stopped, line_of, source};
use crate::support::node;

fn line(marker: &str) -> u64 {
    line_of(&source("node/uat.js"), &format!("// {marker}"))
}

async fn assert_js_focus(
    dap: &mut InProcessDap,
    stop: &Stopped,
    file_suffix: &str,
    want_line: u64,
) -> Value {
    let trace = dap
        .request(
            "stackTrace",
            json!({"threadId": stop.thread, "levels": 128}),
        )
        .await;
    let frames = trace["stackFrames"].as_array().expect("stackFrames");
    let picked = frames
        .iter()
        .position(|f| f.get("presentationHint").and_then(Value::as_str) != Some("subtle"))
        .unwrap_or(0);
    let js_idx = frames
        .iter()
        .position(|f| {
            f.pointer("/source/path")
                .and_then(Value::as_str)
                .is_some_and(|p| p.ends_with(file_suffix))
        })
        .unwrap_or_else(|| panic!("no JS frame for {file_suffix}: {trace}"));
    assert_eq!(picked, js_idx, "must focus JS frame {js_idx}, got {picked}");
    assert_eq!(frames[picked]["line"], want_line, "{}", frames[picked]);
    frames[picked].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched single-session Node DAP smoke test"
)]
async fn node_dap_smoke_breakpoints_steps_scopes_exceptions_and_loaded_sources() {
    let mut dap = InProcessDap::start("node dap smoke");
    let script = node::fixture("uat.js");
    let script_canon = std::fs::canonicalize(&script).expect("canonicalize uat.js");
    let started = dap
        .launch(
            Profile::VsCode,
            &node::node("26"),
            json!({"args": [&script]}),
            &Configuration {
                sources: vec![(script.clone(), vec![line("AREA_LINE")])],
                exceptions: Some(json!({"filters": []})),
                ..Configuration::default()
            },
        )
        .await;

    let filters: Vec<&str> = started.capabilities["exceptionBreakpointFilters"]
        .as_array()
        .expect("filters")
        .iter()
        .filter_map(|f| f["filter"].as_str())
        .collect();
    assert!(filters.contains(&"javascript-thrown") && filters.contains(&"javascript-uncaught"));

    let stop = dap.stopped(started.mark).await;
    assert_eq!(stop.reason, "breakpoint");
    let frame = assert_js_focus(
        &mut dap,
        &stop,
        "tests/fixtures/node/uat.js",
        line("AREA_LINE"),
    )
    .await;
    assert_eq!(frame["name"], "area");

    // loadedSources lists user JS script first, followed by deemphasized runtime sources.
    let loaded = dap.request("loadedSources", Value::Null).await;
    let sources = loaded["sources"].as_array().expect("sources");
    assert_eq!(
        (
            &sources[0]["path"],
            &sources[0]["origin"],
            &sources[0]["presentationHint"]
        ),
        (
            &json!(script_canon.display().to_string()),
            &json!("script"),
            &json!("normal")
        )
    );
    assert!(
        sources
            .iter()
            .skip(1)
            .any(|s| s["origin"] == "runtime" && s["presentationHint"] == "deemphasize")
    );

    // Step to RETURN_LINE and verify Arguments/Locals scopes.
    let mark = dap.mark();
    dap.request("next", json!({"threadId": stop.thread})).await;
    let stop = dap.stopped(mark).await;
    assert_eq!(stop.reason, "step");
    let frame = assert_js_focus(
        &mut dap,
        &stop,
        "tests/fixtures/node/uat.js",
        line("RETURN_LINE"),
    )
    .await;
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]})).await;
    let scopes = scopes["scopes"].as_array().expect("scopes");
    let scope_names: Vec<&str> = scopes.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(scope_names, ["Arguments", "Locals", "Global", "Registers"]);
    let locals = dap
        .request(
            "variables",
            json!({"variablesReference": scopes[1]["variablesReference"]}),
        )
        .await;
    assert!(
        locals["variables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "result" && v["value"] == "16")
    );

    // Console breakpoint + microscope/removeBreakpoint emit new/removed breakpoint events.
    let bp_mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"context": "repl", "expression": format!("break uat.js:{}", line("THROW_LINE"))}),
    )
    .await;
    let added = dap
        .event(bp_mark, "breakpoint", |b| b["reason"] == "new")
        .await;
    let bp_id = added["breakpoint"]["id"].as_i64().expect("bp id");
    let rm_mark = dap.mark();
    dap.request("microscope/removeBreakpoint", json!({"id": bp_id}))
        .await;
    assert_eq!(
        dap.event(rm_mark, "breakpoint", |b| b["reason"] == "removed")
            .await["breakpoint"]["id"],
        bp_id
    );

    // javascript-thrown exception filter stops at throw with exceptionInfo.
    dap.request(
        "setExceptionBreakpoints",
        json!({"filters": ["javascript-thrown"]}),
    )
    .await;
    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}))
        .await;
    let exc = dap.stopped(mark).await;
    assert_eq!(exc.reason, "exception");
    assert_js_focus(
        &mut dap,
        &exc,
        "tests/fixtures/node/uat.js",
        line("THROW_LINE"),
    )
    .await;
    let info = dap
        .request("exceptionInfo", json!({"threadId": exc.thread}))
        .await;
    assert!(
        info["description"]
            .as_str()
            .is_some_and(|t| t.contains("the shape is wrong"))
    );

    dap.request("setExceptionBreakpoints", json!({"filters": []}))
        .await;
    let mark = dap.mark();
    dap.request("continue", json!({"threadId": exc.thread}))
        .await;
    assert_eq!(dap.event(mark, "exited", |_| true).await["exitCode"], 0);
    dap.output_containing(started.mark, "stdout", "DONE").await;
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_core_event_loop_work_lists_as_threads() {
    let mut dap = InProcessDap::start("node tasks");
    let started = dap
        .begin(
            Profile::VsCode,
            (
                "attach",
                json!({"coreFile": crate::dap::fixture("node-tasks-26.core")}),
            ),
            &Configuration::default(),
        )
        .await;
    dap.stopped(started.mark).await;

    let threads = dap.request("threads", Value::Null).await["threads"]
        .as_array()
        .expect("threads")
        .clone();
    let timer = threads
        .iter()
        .find(|t| {
            t["name"].as_str().is_some_and(|n| {
                n.starts_with("[2] timeout 30000 ms — callback sessionTimeout at ")
            })
        })
        .unwrap_or_else(|| panic!("no timer thread: {threads:#?}"));
    assert_eq!(
        dap.request("stackTrace", json!({"threadId": timer["id"], "levels": 16}))
            .await["stackFrames"],
        json!([])
    );
    let job = threads
        .iter()
        .find(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| n.contains("— thread-pool job (thread "))
        })
        .unwrap_or_else(|| panic!("no pool job: {threads:#?}"));
    let trace = dap
        .request("stackTrace", json!({"threadId": job["id"], "levels": 64}))
        .await;
    assert!(trace["stackFrames"].as_array().is_some_and(|fs| {
        fs.iter()
            .any(|f| f["name"].as_str().is_some_and(|n| n.contains("worker")))
    }));
    dap.disconnect_and_finish().await;
}
