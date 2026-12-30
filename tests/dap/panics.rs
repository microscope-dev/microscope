use std::io::BufRead as _;

use serde_json::json;

use crate::dap::{Configuration, InProcessDap, Profile, fixture, line_of, source};
use crate::support::ExternalProcess;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_panic_exception_filter_stops_on_launch_and_honors_attach_filters() {
    let mut dap = InProcessDap::start("rust panics");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("tokio-panics-o0"),
            json!({"args": ["unwrap"]}),
            &Configuration::default(),
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    assert_eq!(stop.reason, "exception", "{stop:?}");
    let info = dap
        .request("exceptionInfo", json!({"threadId": stop.thread}))
        .await;
    assert_eq!(
        (&info["description"], &info["breakMode"]),
        (
            &json!("panicked: called `Option::unwrap()` on a `None` value"),
            &json!("always")
        )
    );
    let trace = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await;
    let frames = trace["stackFrames"].as_array().expect("frames");
    let panicked = frames
        .iter()
        .position(|f| f["source"]["presentationHint"] != "deemphasize")
        .unwrap_or_else(|| panic!("{frames:#?}"));
    assert_eq!(
        frames[panicked]["line"],
        line_of(&source("rust/tokio/panics/src/main.rs"), "// PANIC: unwrap")
    );
    dap.disconnect_and_finish().await;

    for (exceptions, stops) in [(None, true), (Some(json!({"filters": []})), false)] {
        let mut program = ExternalProcess::spawn(&fixture("caught-rust"));
        let mut dap = InProcessDap::start(format!("attach with {exceptions:?}"));
        let started = dap
            .begin(
                Profile::VsCode,
                (
                    "attach",
                    json!({"pid": program.process_id().get(), "stopOnEntry": true}),
                ),
                &Configuration {
                    exceptions,
                    ..Configuration::default()
                },
            )
            .await;
        let entry = dap.stopped(started.mark).await;
        let mark = dap.mark();
        let resumed = dap
            .send("continue", json!({"threadId": entry.thread}))
            .await;
        dap.success(resumed).await;
        program.release();

        if stops {
            assert_eq!(dap.stopped(mark).await.reason, "exception");
        } else {
            let mut answer = String::new();
            std::io::BufReader::new(program.take_stdout())
                .read_line(&mut answer)
                .expect("read answer");
            assert_eq!(answer, "caught true\n");
        }
        dap.disconnect_and_finish().await;
    }
}
