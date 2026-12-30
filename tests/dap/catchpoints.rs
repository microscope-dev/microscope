use serde_json::json;

use crate::dap::{Configuration, InProcessDap, Profile, fixture};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_system_call_filter_stops_at_the_calls_it_names_until_turned_off() {
    let mut dap = InProcessDap::start("system calls");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("catch-gcc-o0"),
            json!({}),
            &Configuration {
                exceptions: Some(json!({
                    "filters": [],
                    "filterOptions": [{"filterId": "syscalls", "condition": "write"}],
                })),
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    assert_eq!(stop.reason, "exception", "{stop:?}");
    let info = dap
        .request("exceptionInfo", json!({"threadId": stop.thread}))
        .await;
    assert_eq!(
        (&info["exceptionId"], &info["description"]),
        (
            &json!("system call"),
            &json!(r#"write(2, "to stderr\n", 10)"#)
        ),
        "{info}"
    );

    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    let stop = dap.stopped(resumed.mark).await;
    let info = dap
        .request("exceptionInfo", json!({"threadId": stop.thread}))
        .await;
    assert_eq!(
        info["description"],
        json!(r#"write(2, "to stderr\n", 10) = 10"#),
        "{info}"
    );

    dap.request("setExceptionBreakpoints", json!({"filters": []}))
        .await;
    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true).await,
        json!({"exitCode": 0})
    );
    dap.disconnect_and_finish().await;
}
