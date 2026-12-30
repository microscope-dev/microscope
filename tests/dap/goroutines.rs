use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, fixture};

async fn at_checkpoint(extra: Value) -> (InProcessDap, i64) {
    let mut dap = InProcessDap::start("goroutines");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("workers-go-o0"),
            extra,
            &Configuration {
                functions: vec!["main.reached".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    assert_eq!(stop.reason, "function breakpoint", "{stop:?}");
    (dap, stop.thread)
}

async fn threads(dap: &mut InProcessDap) -> Vec<(i64, String)> {
    dap.request("threads", Value::Null).await["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .map(|t| {
            (
                t["id"].as_i64().expect("id"),
                t["name"].as_str().expect("name").to_owned(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goroutines_map_to_threads_and_honor_task_launch_options() {
    let (mut dap, stopped) = at_checkpoint(json!({})).await;
    assert_eq!(stopped, 1);
    let listed = threads(&mut dap).await;
    assert!(
        listed[0]
            .1
            .starts_with("[1] main.reached — at breakpoint 1 (thread ")
    );
    let workers: Vec<_> = listed
        .iter()
        .filter(|(_, n)| n.contains("main.worker"))
        .collect();
    assert_eq!(workers.len(), 4, "{listed:?}");
    assert!(
        !listed
            .iter()
            .any(|(_, n)| n.contains("runtime.forcegchelper"))
    );

    let worker = workers[0].0;
    let trace = dap.request("stackTrace", json!({"threadId": worker})).await;
    let frames = trace["stackFrames"].as_array().expect("frames");
    assert_eq!(
        (&frames[0]["name"], &frames[0]["presentationHint"]),
        (&json!("runtime.gopark"), &json!("subtle"))
    );
    let frame = frames
        .iter()
        .find(|f| f["name"] == "main.worker")
        .expect("worker frame");
    assert!(frame.get("presentationHint").is_none());
    let task = dap
        .request(
            "evaluate",
            json!({"expression": "$task", "frameId": frame["id"], "context": "watch"}),
        )
        .await;
    assert_eq!(task["result"], worker.to_string());
    dap.disconnect_and_finish().await;

    // runtimeTasks, maxTasks truncation sentinel, and system threads mode.
    let (mut dap, _) = at_checkpoint(json!({"runtimeTasks": true})).await;
    assert!(
        threads(&mut dap)
            .await
            .iter()
            .any(|(_, n)| n.contains("runtime.forcegchelper"))
    );
    dap.disconnect_and_finish().await;

    let (mut dap, _) = at_checkpoint(json!({"maxTasks": 3})).await;
    let cut = threads(&mut dap).await;
    assert_eq!(cut.len(), 4);
    assert!(cut[3].1.starts_with("8 more goroutines not shown"));
    assert!(
        dap.request_error("stackTrace", json!({"threadId": cut[3].0}))
            .await
            .contains("not a thread")
    );
    dap.disconnect_and_finish().await;

    let (mut dap, stopped) = at_checkpoint(json!({"threads": "system"})).await;
    let process = i64::from(dap.process_id().expect("process"));
    assert_eq!(stopped, process);
    assert!(threads(&mut dap).await.iter().all(|(id, _)| *id >= process));
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_crossing_runtime_boundary_emits_label_frames_and_pages() {
    let mut dap = InProcessDap::start("stack labels");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("stacks-go-o0"),
            json!({}),
            &Configuration {
                functions: vec!["runtime.readmemstats_m".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    assert_eq!(dap.stopped(started.mark).await.thread, 1);

    let trace = dap.request("stackTrace", json!({"threadId": 1})).await;
    let names: Vec<String> = trace["stackFrames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|f| {
            let name = f["name"].as_str().expect("name");
            if f["presentationHint"] == "label" {
                format!("<{name}>")
            } else {
                name.to_owned()
            }
        })
        .collect();
    assert_eq!(
        names[..6],
        [
            "<on the runtime's stack>",
            "runtime.readmemstats_m",
            "runtime.ReadMemStats.func1",
            "runtime.systemstack",
            "<on the task's stack>",
            "runtime.ReadMemStats",
        ]
    );
    assert_eq!(trace["totalFrames"].as_u64(), Some(names.len() as u64));

    let page = dap
        .request(
            "stackTrace",
            json!({"threadId": 1, "startFrame": 4, "levels": 2}),
        )
        .await;
    assert_eq!(
        (
            &page["stackFrames"][0]["name"],
            &page["stackFrames"][1]["name"]
        ),
        (
            &json!("on the task's stack"),
            &json!("runtime.ReadMemStats")
        )
    );
    dap.disconnect_and_finish().await;
}
