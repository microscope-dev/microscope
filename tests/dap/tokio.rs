use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Mark, Profile, fixture};

async fn stopped_at_checkpoint(name: &str, program: &str) -> (InProcessDap, i64, Vec<Value>) {
    let mut dap = InProcessDap::start(name);
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture(program),
            json!({}),
            &Configuration {
                functions: vec!["truth_reached".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    assert_eq!(stop.reason, "function breakpoint", "{stop:?}");
    let listed = dap.request("threads", Value::Null).await["threads"]
        .as_array()
        .expect("threads")
        .clone();
    (dap, stop.thread, listed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokio_tasks_await_chains_kinds_and_elided_type_names() {
    let (mut dap, stopped, threads) =
        stopped_at_checkpoint("tokio tasks", "tokio-workers-o0").await;
    assert_eq!(threads[0]["id"], stopped);
    assert_eq!(threads.len(), 12);

    let (leaves, others): (Vec<_>, Vec<_>) = threads
        .iter()
        .partition(|t| t["name"].as_str().is_some_and(|n| n.contains("] leaf — ")));
    assert_eq!(leaves.len(), 8);
    assert!(leaves.iter().all(|t| t["kind"] == "task"));
    assert!(others.iter().any(|t| t["kind"] == "thread"));

    // Suspended task stack shows awaiting chain without Registers scope, and evaluates locals.
    let task_id = leaves[0]["id"].as_i64().expect("task id");
    let trace = dap
        .request("stackTrace", json!({"threadId": task_id}))
        .await;
    let frames = trace["stackFrames"].as_array().expect("frames");
    assert!(
        frames[0]["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("awaiting "))
    );
    assert!(frames[0].get("instructionPointerReference").is_none());
    let own: Vec<&str> = frames
        .iter()
        .filter(|f| f.get("presentationHint").is_none())
        .map(|f| f["name"].as_str().expect("name"))
        .collect();
    assert_eq!(own, ["async leaf", "async middle", "async top"]);

    let leaf = frames
        .iter()
        .find(|f| f["name"] == "async leaf")
        .expect("leaf frame");
    let scopes = dap.request("scopes", json!({"frameId": leaf["id"]})).await;
    assert!(
        !scopes["scopes"]
            .as_array()
            .expect("scopes")
            .iter()
            .any(|s| s["name"] == "Registers")
    );
    let local = dap
        .request(
            "evaluate",
            json!({"expression": "leaf_local", "frameId": leaf["id"], "context": "watch"}),
        )
        .await;
    assert_eq!(local["result"], (task_id * 100 + 3).to_string());

    // Long generic type arguments are elided on the stopped thread's stack.
    let stopped_trace = dap
        .request("stackTrace", json!({"threadId": stopped}))
        .await;
    let names: Vec<&str> = stopped_trace["stackFrames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|f| f["name"].as_str().expect("name"))
        .collect();
    assert!(names.iter().any(|n| n.ends_with("<…>")), "{names:#?}");
    assert!(names.iter().map(|n| n.chars().count()).max() < Some(100));
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_thread_stack_labels_driven_future() {
    let (mut dap, stopped, threads) =
        stopped_at_checkpoint("tokio driven", "tokio-drivers-o0").await;
    let main = dap.event(Mark::START, "process", |_| true).await["systemProcessId"]
        .as_i64()
        .expect("pid");
    assert!(main != stopped && threads.iter().any(|t| t["id"] == main));

    let trace = dap.request("stackTrace", json!({"threadId": main})).await;
    let frames = trace["stackFrames"].as_array().expect("frames");
    let names: Vec<&str> = frames
        .iter()
        .map(|f| f["name"].as_str().expect("name"))
        .collect();
    let label = names
        .iter()
        .position(|n| *n == "in the future the next frame drives")
        .unwrap_or_else(|| panic!("{trace}"));
    assert_eq!(
        names[label + 1],
        "awaiting tokio::sync::oneshot::Receiver<u32> — empty"
    );
    assert_eq!(
        names[label + 2..label + 5],
        [
            "async waiting",
            "async driven",
            "async tokio_main::{async block#0}"
        ]
    );
    assert_eq!(names[label + 5], "on the thread's stack");
    assert_eq!(
        dap.request("evaluate", json!({"expression": "waiting_local", "frameId": frames[label + 2]["id"], "context": "watch"}))
            .await["result"],
        "7"
    );
    dap.disconnect_and_finish().await;
}
