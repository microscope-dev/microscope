use std::io::BufRead as _;

use serde_json::json;

use crate::dap::{Configuration, Dap, Profile, fixture, line_of, source};
use crate::support::ExternalProcess;

#[test]
fn the_default_filters_stop_on_a_task_panic_at_its_caller() {
    let mut dap = Dap::start("rust panics");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("tokio-panics-o0"),
        json!({"args": ["unwrap"]}),
        &Configuration::default(),
    );
    let stop = dap.stopped(started.mark);
    assert_eq!(stop.reason, "exception", "{stop:?}");
    let info = dap.request("exceptionInfo", json!({"threadId": stop.thread}));
    assert_eq!(
        info["description"], "panicked: called `Option::unwrap()` on a `None` value",
        "{info}"
    );
    assert_eq!(info["breakMode"], "always", "{info}");

    let frames = dap.inspect_as(Profile::VsCode, &stop);
    let panicked = frames
        .iter()
        .position(|frame| frame["source"]["presentationHint"] != "deemphasize")
        .unwrap_or_else(|| panic!("{frames:#?}"));

    let main = source("rust/tokio/panics/src/main.rs");
    assert_eq!(
        frames[panicked]["line"],
        line_of(&main, "// PANIC: unwrap"),
        "{frames:#?}"
    );

    let caller = &frames[panicked + 1]["source"];
    assert!(
        caller.is_object() && caller.get("presentationHint").is_none(),
        "{frames:#?}"
    );

    dap.finish();
}

#[test]
fn an_attached_program_stops_at_a_panic_only_if_the_client_asks() {
    // Without filters of its own the test client asks for the default ones, as VS Code does.
    for (exceptions, stops) in [(None, true), (Some(json!({"filters": []})), false)] {
        let mut program = ExternalProcess::spawn(&fixture("caught-rust"));
        let mut dap = Dap::start(format!("attach with {exceptions:?}"));
        let started = dap.begin(
            Profile::VsCode,
            (
                "attach",
                json!({"pid": program.process_id().get(), "stopOnEntry": true}),
            ),
            &Configuration {
                exceptions,
                ..Configuration::default()
            },
        );
        let entry = dap.stopped(started.mark);

        let mark = dap.mark();
        let resumed = dap.send("continue", json!({"threadId": entry.thread}));
        dap.success(resumed);
        program.release();

        if stops {
            let stop = dap.stopped(mark);
            assert_eq!(stop.reason, "exception", "{stop:?}");
        } else {
            let mut answer = String::new();
            std::io::BufReader::new(program.take_stdout())
                .read_line(&mut answer)
                .expect("read the answer");
            assert_eq!(answer, "caught true\n");
        }

        dap.finish();
    }
}
