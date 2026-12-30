use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, fixture, line_of, source};

async fn top(dap: &mut InProcessDap, thread: i64) -> (String, Value, Value) {
    let trace = dap
        .request("stackTrace", json!({"threadId": thread, "levels": 1}))
        .await;
    let frame = &trace["stackFrames"][0];
    (
        frame["name"].as_str().expect("name").to_owned(),
        frame["line"].clone(),
        frame["instructionPointerReference"].clone(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_in_targets_and_step_out() {
    // stepInTargets + stepIn(targetId) + stale target error + stepOut (Linux step-targets-gcc-o0).
    let path = source("c/step-targets.c");
    let mut dap = InProcessDap::start("step targets");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("step-targets-gcc-o0"),
            json!({}),
            &Configuration {
                sources: vec![(path.clone(), vec![line_of(&path, "targets: calls")])],
                ..Configuration::default()
            },
        )
        .await;
    let thread = dap.stopped(started.mark).await.thread;
    let frames = dap.request("stackTrace", json!({"threadId": thread})).await["stackFrames"]
        .as_array()
        .expect("frames")
        .clone();
    let targets = dap
        .request("stepInTargets", json!({"frameId": frames[0]["id"]}))
        .await["targets"]
        .as_array()
        .expect("targets")
        .clone();
    let labels: Vec<&str> = targets
        .iter()
        .map(|t| t["label"].as_str().expect("label"))
        .collect();
    assert_eq!(labels, ["inc", "twice", "add"], "{targets:?}");
    if let Some(caller) = frames.get(1) {
        assert_eq!(
            dap.request("stepInTargets", json!({"frameId": caller["id"]}))
                .await["targets"],
            json!([])
        );
    }

    let add = targets[2]["id"].clone();
    let sent = dap
        .send("stepIn", json!({"threadId": thread, "targetId": add}))
        .await;
    dap.success(sent).await;
    assert_eq!(dap.stopped(sent.mark).await.reason, "step");
    let (func, line, _) = top(&mut dap, thread).await;
    assert_eq!(
        (func.as_str(), line),
        ("add", json!(line_of(&path, "targets: add")))
    );
    assert_eq!(
        dap.request_error("stepIn", json!({"threadId": thread, "targetId": add}))
            .await,
        "the step-in target belongs to an earlier stop"
    );

    let out = dap.send("stepOut", json!({"threadId": thread})).await;
    dap.success(out).await;
    assert_eq!(
        dap.event(out.mark, "continued", |_| true).await,
        json!({"threadId": thread, "allThreadsContinued": true})
    );
    assert_eq!(dap.stopped(out.mark).await.reason, "step");
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched cross-platform DAP execution test"
)]
async fn instruction_steps_pause_and_fatal_exception_info() {
    // 1. Instruction-granularity stepping on cross-platform `basic`.
    let mut dap = InProcessDap::start("instruction step");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("basic"),
            json!({}),
            &Configuration {
                functions: vec!["main".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let thread = dap.stopped(started.mark).await.thread;
    let (_, _, before) = top(&mut dap, thread).await;
    let insn = dap
        .send(
            "next",
            json!({"threadId": thread, "granularity": "instruction"}),
        )
        .await;
    dap.success(insn).await;
    assert_eq!(dap.stopped(insn.mark).await.reason, "step");
    let (_, _, after) = top(&mut dap, thread).await;
    assert_ne!(before, after);
    dap.disconnect_and_finish().await;

    // 2. pause stops a running program, rejects stackTrace while running, and is idempotent.
    let mut dap = InProcessDap::start("pause");
    let started = dap
        .launch(
            Profile::Helix,
            &fixture("spin"),
            json!({}),
            &Configuration {
                functions: vec!["main".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let entered = dap.stopped(started.mark).await;
    dap.request("setFunctionBreakpoints", json!({"breakpoints": []}))
        .await;
    let running = dap
        .send("continue", json!({"threadId": entered.thread}))
        .await;
    dap.success(running).await;
    assert_eq!(
        dap.request_error("stackTrace", json!({"threadId": 1}))
            .await,
        "the program is running; this request needs it stopped"
    );
    let paused = dap.send("pause", json!({"threadId": 1})).await;
    dap.success(paused).await;
    let stop = dap.stopped(paused.mark).await;
    assert_eq!(
        (
            stop.reason.as_str(),
            top(&mut dap, stop.thread).await.0.as_str()
        ),
        ("pause", "main")
    );
    dap.request("pause", json!({"threadId": stop.thread})).await;
    dap.disconnect_and_finish().await;

    // 3. fatal signal exceptionInfo & exit reporting on cross-platform `fatal-signal`.
    let mut dap = InProcessDap::start("fatal signal");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("fatal-signal"),
            json!({}),
            &Configuration::default(),
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    assert_eq!(
        (stop.reason.as_str(), &stop.body["text"]),
        ("exception", &json!("SIGSEGV"))
    );
    let info = dap
        .request("exceptionInfo", json!({"threadId": stop.thread}))
        .await;
    assert!(
        info["description"]
            .as_str()
            .is_some_and(|d| d.starts_with("SIGSEGV")),
        "{info:?}"
    );
    assert_eq!(top(&mut dap, stop.thread).await.0, "fault");
    assert!(
        dap.request_error("exceptionInfo", json!({"threadId": stop.thread + 1}))
            .await
            .contains("did not cause the stop")
    );
    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true).await,
        json!({"exitCode": 128 + 11})
    );
    assert!(
        dap.output_text(resumed.mark, "important")
            .contains("terminated by SIGSEGV")
    );
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multithread_interrupted_step_and_single_thread_requests() {
    // 1. Another thread's breakpoint interrupts `next` and threads list labels it.
    let path = source("c/thread-steps.c");
    let mut dap = InProcessDap::start("interrupted step");
    let started = dap
        .launch(
            Profile::Neovim,
            &fixture("thread-steps-gcc-o0"),
            json!({}),
            &Configuration {
                sources: vec![(path.clone(), vec![line_of(&path, "joins the gated worker")])],
                functions: vec!["worker_reached".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let worker_bp = started.function_breakpoints[0]["id"].clone();
    let stop = dap.stopped(started.mark).await;
    let next = dap.send("next", json!({"threadId": stop.thread})).await;
    dap.success(next).await;
    let interrupted = dap.stopped(next.mark).await;
    assert_eq!(interrupted.reason, "function breakpoint");
    assert_ne!(interrupted.thread, stop.thread);
    assert_eq!(interrupted.body["hitBreakpointIds"], json!([worker_bp]));
    let threads = dap.request("threads", Value::Null).await;
    let worker = threads["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|t| t["id"] == interrupted.thread)
        .expect("worker listed");
    assert_eq!(
        worker["name"],
        format!(
            "gated-worker ({}) — at breakpoint {worker_bp}",
            interrupted.thread
        )
    );
    dap.disconnect_and_finish().await;

    // 2. singleThread execution requests run only the named thread.
    let mut dap = InProcessDap::start("single thread");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("hot-calls"),
            json!({}),
            &Configuration {
                functions: vec!["hot_function".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    assert_eq!(
        started.capabilities["supportsSingleThreadExecutionRequests"],
        true
    );
    let first = dap.stopped(started.mark).await;
    for _ in 0..3 {
        let resumed = dap
            .send(
                "continue",
                json!({"threadId": first.thread, "singleThread": true}),
            )
            .await;
        assert_eq!(
            dap.success(resumed).await,
            json!({"allThreadsContinued": false})
        );
        assert_eq!(dap.stopped(resumed.mark).await.thread, first.thread);
    }
    let stepped = dap
        .send(
            "next",
            json!({"threadId": first.thread, "singleThread": true}),
        )
        .await;
    dap.success(stepped).await;
    let stop = dap.stopped(stepped.mark).await;
    assert_eq!((stop.reason.as_str(), stop.thread), ("step", first.thread));
    dap.disconnect_and_finish().await;
}

async fn signal_stops(exceptions: Value) -> (Vec<String>, Value, String) {
    let mut dap = InProcessDap::start(format!("signals {exceptions}"));
    let started = dap
        .launch(
            Profile::Neovim,
            &fixture("c-signals"),
            json!({"args": ["policy"], "follow": "none"}),
            &Configuration {
                exceptions: Some(exceptions),
                ..Configuration::default()
            },
        )
        .await;
    let mut mark = started.mark;
    let mut stops = Vec::new();
    let exit = loop {
        let (kind, body) = dap.next_event(mark, &["stopped", "exited"]).await;
        if kind == "exited" {
            break body["exitCode"].clone();
        }
        assert_eq!(body["reason"], "exception");
        let thread = body["threadId"].clone();
        let info = dap
            .request("exceptionInfo", json!({"threadId": thread}))
            .await;
        assert_eq!(
            (&info["exceptionId"], &info["breakMode"]),
            (&body["text"], &json!("always"))
        );
        stops.push(info["exceptionId"].as_str().expect("id").to_owned());
        let resumed = dap.send("continue", json!({"threadId": thread})).await;
        dap.success(resumed).await;
        mark = resumed.mark;
    };
    let console = dap.output_text(started.mark, "console");
    dap.disconnect_and_finish().await;
    (stops, exit, console)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_exception_filters() {
    let (stops, exit, console) =
        signal_stops(json!({"filters": ["fatal", "interrupt", "other"]})).await;
    assert_eq!(
        (stops, exit),
        (vec!["SIGUSR1".to_owned(), "SIG35".to_owned()], json!(63))
    );
    assert!(!console.contains("SIGALRM"), "{console}");

    let (stops, exit, console) = signal_stops(json!({"filters": []})).await;
    assert!(stops.is_empty() && exit == 63);
    assert!(
        console.contains("received SIGUSR1") && console.contains("received SIG35"),
        "{console}"
    );
}
