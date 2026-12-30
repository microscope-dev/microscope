use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, breakpoints, fixture, line_of, source};

async fn set_lines(dap: &mut InProcessDap, path: &std::path::Path, lines: &[u64]) -> Vec<Value> {
    breakpoints(
        &dap.request(
            "setBreakpoints",
            json!({
                "source": {"path": path},
                "breakpoints": lines.iter().map(|line| json!({"line": line})).collect::<Vec<_>>(),
            }),
        )
        .await,
    )
}

async fn call_of(dap: &mut InProcessDap, thread: i64) -> String {
    let trace = dap
        .request("stackTrace", json!({"threadId": thread, "levels": 1}))
        .await;
    let frame = trace["stackFrames"][0]["id"].clone();
    dap.request(
        "evaluate",
        json!({"expression": "call", "frameId": frame, "context": "watch"}),
    )
    .await["result"]
        .as_str()
        .expect("result")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_breakpoints_slide_keep_ids_and_mark_unloaded_pending() {
    let path = source("c/line-sliding.c");
    let comment = line_of(&path, "// a comment inside the function");
    let code = line_of(&path, "sliding_sink = doubled;");
    let between = line_of(&path, "// a comment between the functions");

    let mut dap = InProcessDap::start("source breakpoints");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("line-sliding"),
            json!({"stopOnEntry": true}),
            &Configuration {
                sources: vec![("/nonexistent/unrelated.c".into(), vec![3])],
                ..Configuration::default()
            },
        )
        .await;
    assert_eq!(started.source_breakpoints[0][0]["verified"], false);
    assert_eq!(started.source_breakpoints[0][0]["reason"], "pending");
    let entry = dap.stopped(started.mark).await;

    let first = set_lines(&mut dap, &path, &[comment, between]).await;
    assert_eq!(
        (&first[0]["verified"], &first[0]["line"]),
        (&json!(true), &json!(code))
    );
    assert_eq!(
        (&first[1]["verified"], &first[1]["reason"]),
        (&json!(false), &json!("failed"))
    );
    assert!(
        first[1]["message"]
            .as_str()
            .is_some_and(|m| m.contains("no code"))
    );
    assert_eq!(set_lines(&mut dap, &path, &[comment, between]).await, first);

    let settled = set_lines(&mut dap, &path, &[code]).await;
    assert_eq!(settled[0]["line"], code);
    let resumed = dap
        .send("continue", json!({"threadId": entry.thread}))
        .await;
    dap.success(resumed).await;
    let stop = dap.stopped(resumed.mark).await;
    assert_eq!(stop.body["hitBreakpointIds"], json!([settled[0]["id"]]));

    assert!(set_lines(&mut dap, &path, &[]).await.is_empty());
    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true).await,
        json!({"exitCode": 0})
    );
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_conditions_conditions_errors_and_logpoints() {
    let path = source("c/hit-counts.c");
    let line = line_of(&path, "last_call = call;");

    let mut dap = InProcessDap::start("conditional breakpoints");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("hit-counts-gcc-o0"),
            json!({"stopOnEntry": true}),
            &Configuration::default(),
        )
        .await;
    let entry = dap.stopped(started.mark).await;

    let set = dap
        .request(
            "setFunctionBreakpoints",
            json!({"breakpoints": [
                {"name": "counted", "condition": "call == 2 || call == 39", "hitCondition": ">=2"},
                {"name": "caller", "hitCondition": "5"},
                {"name": "caller", "hitCondition": "%0"},
                {"name": "caller", "condition": "call = 3"},
            ]}),
        )
        .await;
    let [counted, bare, zero, assign] = &breakpoints(&set)[..] else {
        panic!("four breakpoints");
    };
    assert_eq!(counted["verified"], true);
    assert!(
        bare["message"]
            .as_str()
            .is_some_and(|m| m.contains("ambiguous"))
    );
    assert!(zero["message"].as_str().is_some_and(|m| m.contains("%0")));
    assert!(
        assign["message"]
            .as_str()
            .is_some_and(|m| m.contains("compare with `==`"))
    );

    let logs = dap
        .request(
            "setBreakpoints",
            json!({"source": {"path": path}, "breakpoints": [
                {"line": line, "logMessage": "call {call}, {{b}}", "condition": "call <= 3"},
                {"line": line, "logMessage": "bad {call +}"},
            ]}),
        )
        .await;
    let logs = breakpoints(&logs);
    assert_eq!(logs[0]["verified"], true);
    assert_eq!(logs[1]["verified"], false);

    // Hit 1: call == 2 matches condition and hitCondition >=2.
    let cont = dap
        .send("continue", json!({"threadId": entry.thread}))
        .await;
    dap.success(cont).await;
    let stop = dap.stopped(cont.mark).await;
    assert_eq!(stop.body["hitBreakpointIds"], json!([counted["id"]]));
    assert_eq!(call_of(&mut dap, stop.thread).await, "2");

    // Swap to an invalid runtime condition and verify it stops with an `important` explanation.
    let bad = dap
        .request(
            "setFunctionBreakpoints",
            json!({"breakpoints": [{"name": "counted", "condition": "no_such_value > 1"}]}),
        )
        .await;
    let bad_id = breakpoints(&bad)[0]["id"].clone();
    let cont = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(cont).await;
    let err_stop = dap.stopped(cont.mark).await;
    assert_eq!(err_stop.body["hitBreakpointIds"], json!([bad_id]));
    let important = dap
        .output_containing(cont.mark, "important", "no_such_value")
        .await;
    assert!(
        important.contains("condition could not be evaluated"),
        "{important}"
    );

    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}))
        .await;
    let cont = dap
        .send("continue", json!({"threadId": err_stop.thread}))
        .await;
    dap.success(cont).await;
    assert_eq!(
        dap.event(cont.mark, "exited", |_| true).await,
        json!({"exitCode": 0})
    );
    let console = dap.output_text(started.mark, "console");
    assert_eq!(console, "call 1, {b}\ncall 2, {b}\ncall 3, {b}\n");
    dap.disconnect_and_finish().await;
}
