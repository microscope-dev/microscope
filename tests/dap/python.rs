use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, Stopped, line_of, source};
use crate::support::python;

fn line(marker: &str) -> u64 {
    line_of(&source("python/stepping.py"), &format!("# {marker}"))
}

async fn focused(dap: &mut InProcessDap, stop: &Stopped) -> Value {
    let trace = dap
        .request(
            "stackTrace",
            json!({"threadId": stop.thread, "startFrame": 0, "levels": 64}),
        )
        .await;
    let regardless = ["breakpoint", "step", "function breakpoint"].contains(&stop.reason.as_str());
    trace["stackFrames"]
        .as_array()
        .expect("frames")
        .iter()
        .find(|f| {
            let hint = f
                .get("presentationHint")
                .unwrap_or_else(|| &f["source"]["presentationHint"]);
            f["source"].is_object() && (regardless || (hint != "subtle" && hint != "deemphasize"))
        })
        .cloned()
        .unwrap_or_else(|| panic!("no frame with source: {trace}"))
}

async fn scope_var(dap: &mut InProcessDap, frame: &Value, scope: &str, name: &str) -> Value {
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]})).await;
    let reference = scopes["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .find(|s| s["name"] == scope)
        .unwrap_or_else(|| panic!("no {scope}: {scopes}"))["variablesReference"]
        .clone();
    dap.request("variables", json!({"variablesReference": reference}))
        .await["variables"]
        .as_array()
        .expect("variables")
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("no {name}"))["value"]
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_dap_smoke_breakpoints_scopes_steps_exceptions_and_repl_call() {
    let mut dap = InProcessDap::start("python dap smoke");
    let started = dap
        .launch(
            Profile::VsCode,
            &python::interpreter("3.14"),
            json!({
                "args": [python::fixture("stepping.py"), "--editor"],
                "env": {(python::SYSCONFIGDATA_NAME): null},
            }),
            &Configuration {
                sources: vec![(python::fixture("stepping.py"), vec![line("CALLER_CALL")])],
                exceptions: Some(json!({"filters": ["python-uncaught"]})),
                ..Configuration::default()
            },
        )
        .await;
    assert_eq!(started.source_breakpoints[0][0]["verified"], false);

    let stop = dap.stopped(started.mark).await;
    assert_eq!(
        (stop.reason.as_str(), &stop.body["hitBreakpointIds"]),
        ("breakpoint", &json!([1]))
    );
    let frame = focused(&mut dap, &stop).await;
    assert_eq!(
        (&frame["name"], &frame["line"]),
        (&json!("caller"), &json!(line("CALLER_CALL")))
    );
    assert_eq!(scope_var(&mut dap, &frame, "Locals", "start").await, "1");

    // Globals scope is marked expensive and exposes module names.
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]})).await;
    let globals = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Globals")
        .expect("Globals");
    assert_eq!(globals["expensive"], true);

    // Watch rejects `call`; REPL executes `call` in the stopped Python frame.
    let watch_err = dap
        .request_error(
            "evaluate",
            json!({"expression": "call start + 1", "frameId": frame["id"], "context": "watch"}),
        )
        .await;
    assert!(!watch_err.is_empty());
    let call_mark = dap.mark();
    let call_res = dap
        .request(
            "evaluate",
            json!({"expression": "call start + 1", "frameId": frame["id"], "context": "repl"}),
        )
        .await;
    assert_eq!(call_res["result"], "(int) start + 1 = 2");
    let stop = dap.stopped(call_mark).await;

    // Step in -> Arguments scope -> stepOut -> return value -> uncaught exceptionInfo -> exit.
    let mark = dap.mark();
    dap.request("stepIn", json!({"threadId": stop.thread}))
        .await;
    let stop = dap.stopped(mark).await;
    let frame = focused(&mut dap, &stop).await;
    assert_eq!(
        (&frame["name"], &frame["line"]),
        (&json!("callee"), &json!(line("CALLEE_FIRST")))
    );
    assert_eq!(scope_var(&mut dap, &frame, "Arguments", "value").await, "1");

    let mark = dap.mark();
    dap.request("stepOut", json!({"threadId": stop.thread}))
        .await;
    let stop = dap.stopped(mark).await;
    let frame = focused(&mut dap, &stop).await;
    assert_eq!(
        scope_var(&mut dap, &frame, "Locals", "returned callee").await,
        "3"
    );

    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}))
        .await;
    let exc = dap.stopped(mark).await;
    assert_eq!(exc.reason, "exception");
    let info = dap
        .request("exceptionInfo", json!({"threadId": exc.thread}))
        .await;
    assert_eq!(
        (&info["breakMode"], &info["description"]),
        (&json!("unhandled"), &json!("RuntimeError: worker failed"))
    );

    let changes = dap.events(started.mark, "breakpoint");
    assert!(changes.iter().any(|c| c["breakpoint"]["verified"] == true));

    let mark = dap.mark();
    dap.request("continue", json!({"threadId": exc.thread}))
        .await;
    assert_eq!(dap.event(mark, "exited", |_| true).await["exitCode"], 0);
    dap.output_containing(started.mark, "stdout", "STEPPING DONE")
        .await;
    dap.disconnect_and_finish().await;
}
