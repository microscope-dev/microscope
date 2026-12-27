use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Mark, Profile, Stopped, line_of, source};
use crate::support::{ExternalProcess, python};

fn line(marker: &str) -> u64 {
    line_of(&source("python/stepping.py"), &format!("# {marker}"))
}

fn configuration(markers: &[&str]) -> Configuration {
    Configuration {
        sources: vec![(
            python::fixture("stepping.py"),
            markers.iter().map(|marker| line(marker)).collect(),
        )],
        exceptions: Some(json!({"filters": ["python-uncaught"]})),
        ..Configuration::default()
    }
}

fn focused(dap: &mut Dap, stop: &Stopped) -> Value {
    let trace = dap.request(
        "stackTrace",
        json!({"threadId": stop.thread, "startFrame": 0, "levels": 64}),
    );

    let regardless = ["breakpoint", "step", "function breakpoint"].contains(&stop.reason.as_str());
    trace["stackFrames"]
        .as_array()
        .expect("frames")
        .iter()
        .find(|frame| {
            let hint = frame
                .get("presentationHint")
                .unwrap_or_else(|| &frame["source"]["presentationHint"]);
            frame["source"].is_object()
                && (regardless || (hint != "subtle" && hint != "deemphasize"))
        })
        .cloned()
        .unwrap_or_else(|| panic!("no frame has source to focus: {trace}"))
}

fn assert_focused(dap: &mut Dap, stop: &Stopped, function: &str, marker: &str) -> Value {
    let frame = focused(dap, stop);
    assert_eq!(frame["name"], function, "at {marker}: {frame}");
    assert_eq!(frame["line"], line(marker), "at {marker}: {frame}");
    assert!(
        frame["source"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("tests/fixtures/python/stepping.py")),
        "{frame}"
    );
    frame
}

fn resume(dap: &mut Dap, command: &str, stop: &Stopped) -> Stopped {
    let mark = dap.mark();
    dap.request(command, json!({"threadId": stop.thread}));
    dap.stopped(mark)
}

fn variable(dap: &mut Dap, frame: &Value, scope: &str, name: &str) -> Value {
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]}));
    let locals = scopes["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .find(|found| found["name"] == scope)
        .unwrap_or_else(|| panic!("no {scope} scope: {scopes}"))["variablesReference"]
        .clone();

    let variables = dap.request("variables", json!({"variablesReference": locals}));
    variables["variables"]
        .as_array()
        .expect("variables")
        .iter()
        .find(|variable| variable["name"] == name)
        .unwrap_or_else(|| panic!("no local {name}: {variables}"))["value"]
        .clone()
}

fn assert_verified_once_confirmed(dap: &mut Dap, since: Mark) {
    let changes = dap.events(since, "breakpoint");
    let first = changes
        .iter()
        .position(|change| change["breakpoint"]["verified"] == true)
        .unwrap_or_else(|| panic!("the breakpoint was never confirmed: {changes:#?}"));
    let unverified = changes[first..]
        .iter()
        .filter(|change| change["breakpoint"]["verified"] != true)
        .collect::<Vec<_>>();
    assert!(unverified.is_empty(), "{unverified:#?}");
}

#[test]
fn a_launched_python_program_breaks_steps_and_stops_at_an_uncaught_exception() {
    let mut dap = Dap::start("python launch");
    let started = dap.launch(
        Profile::VsCode,
        &python::interpreter("3.14"),
        json!({
            "args": [python::fixture("stepping.py"), "--editor"],
            "env": {(python::SYSCONFIGDATA_NAME): null},
        }),
        &configuration(&["CALLER_CALL"]),
    );

    assert_eq!(started.source_breakpoints[0][0]["verified"], false);

    let stop = dap.stopped(started.mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    assert_eq!(stop.body["hitBreakpointIds"], json!([1]), "{stop:?}");
    let frame = assert_focused(&mut dap, &stop, "caller", "CALLER_CALL");
    let caller_scopes = dap.request("scopes", json!({"frameId": frame["id"]}));
    assert_eq!(
        caller_scopes["scopes"][0]["line"],
        line_of(&source("python/stepping.py"), "def caller():"),
        "scopes should report function first line: {caller_scopes}"
    );
    assert_eq!(variable(&mut dap, &frame, "Locals", "start"), "1");
    let globals_scope = caller_scopes["scopes"]
        .as_array()
        .expect("scopes array")
        .iter()
        .find(|scope| scope["name"] == "Globals")
        .unwrap_or_else(|| panic!("expected Globals scope in Python function: {caller_scopes}"));
    assert_eq!(globals_scope["expensive"], true);
    let globals_vars = dap.request(
        "variables",
        json!({"variablesReference": globals_scope["variablesReference"]}),
    );
    assert!(
        globals_vars["variables"]
            .as_array()
            .expect("globals variables")
            .iter()
            .any(|v| v["name"] == "caller"),
        "Globals scope should list module-level names: {globals_vars}"
    );

    let stop = resume(&mut dap, "stepIn", &stop);
    assert_eq!(stop.reason, "step", "{stop:?}");
    let frame = assert_focused(&mut dap, &stop, "callee", "CALLEE_FIRST");
    let inner_scopes = dap.request("scopes", json!({"frameId": frame["id"]}));
    assert_eq!(
        inner_scopes["scopes"][0]["line"],
        line_of(&source("python/stepping.py"), "def callee(value):"),
        "scopes should report callee first line: {inner_scopes}"
    );
    assert_eq!(variable(&mut dap, &frame, "Arguments", "value"), "1");
    let stop = resume(&mut dap, "stepOut", &stop);
    let frame = assert_focused(&mut dap, &stop, "caller", "CALLER_CALL");
    assert_eq!(variable(&mut dap, &frame, "Locals", "returned callee"), "3");
    let stop = resume(&mut dap, "next", &stop);
    assert_focused(&mut dap, &stop, "caller", "CALLER_AFTER");

    let stop = resume(&mut dap, "continue", &stop);
    assert_eq!(stop.reason, "exception", "{stop:?}");
    assert_eq!(stop.body["text"], "unhandled exception", "{stop:?}");
    let raised = format!(
        "RuntimeError: worker failed, raised in worker at {}:{}",
        python::fixture("stepping.py").display(),
        line("WORKER_RAISE")
    );
    assert_eq!(stop.body["description"], raised, "{stop:?}");
    let info = dap.request("exceptionInfo", json!({"threadId": stop.thread}));
    assert_eq!(info["breakMode"], "unhandled", "{info}");
    assert_eq!(info["description"], raised, "{info}");
    let frame = focused(&mut dap, &stop);
    assert_eq!(frame["name"], "Thread.run", "{frame}");

    assert_verified_once_confirmed(&mut dap, started.mark);

    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let exited = dap.event(mark, "exited", |_| true);
    assert_eq!(exited["exitCode"], 0, "{exited}");
    dap.output_containing(started.mark, "stdout", "STEPPING DONE");
    dap.finish();
}

#[test]
fn an_attached_python_program_breaks_and_steps() {
    let mut process = ExternalProcess::spawn_command(
        python::command("3.15t")
            .arg(python::fixture("stepping.py"))
            .args(["--editor", "--attach"]),
    );
    let mut dap = Dap::start("python attach");
    let started = dap.begin(
        Profile::VsCode,
        (
            "attach",
            json!({"pid": process.process_id().get().to_string()}),
        ),
        &configuration(&["CALLER_START"]),
    );

    let mark = dap.mark();
    process.release();
    let stop = dap.stopped(mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    assert_focused(&mut dap, &stop, "caller", "CALLER_START");
    let stop = resume(&mut dap, "next", &stop);
    assert_eq!(stop.reason, "step", "{stop:?}");
    let frame = assert_focused(&mut dap, &stop, "caller", "CALLER_CALL");
    assert_eq!(variable(&mut dap, &frame, "Locals", "start"), "1");
    assert_verified_once_confirmed(&mut dap, started.mark);

    dap.finish();
    assert_eq!(process.wait().code(), Some(0));
}

#[test]
fn dap_call_evaluates_in_repl_and_never_runs_on_hover() {
    let scratch = crate::support::ScratchDir::new("dap-py-call");
    let script = scratch.path().join("dap_call.py");
    std::fs::write(
        &script,
        "\
hits = 0

class Box:
    def label(self):
        return f'ok:{hits}'
    def __repr__(self):
        global hits
        hits += 1
        return 'line1\\nline2'

def work():
    obj = Box()
    marker = 1
    return marker

work()
",
    )
    .expect("write script");

    let mut dap = Dap::start("python call");
    let started = dap.launch(
        Profile::VsCode,
        &python::interpreter("3.14"),
        json!({
            "args": [&script],
            "env": {(python::SYSCONFIGDATA_NAME): null},
        }),
        &Configuration {
            sources: vec![(script, vec![13])],
            ..Configuration::default()
        },
    );

    let stop = dap.stopped(started.mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    let frame = focused(&mut dap, &stop);
    let frame_id = frame["id"].clone();

    // Hover and watch must never execute Python code or dispatch `call`.
    let _ = dap.request(
        "evaluate",
        json!({"expression": "obj", "frameId": frame_id, "context": "hover"}),
    );
    let watch_err = dap.request_error(
        "evaluate",
        json!({"expression": "call obj.label()", "frameId": frame_id, "context": "watch"}),
    );
    assert!(!watch_err.is_empty(), "watch must reject `call` command");
    assert_eq!(variable(&mut dap, &frame, "Globals", "hits"), "0");

    // Explicit `call` in the debug console (context = "repl") runs Python in the stopped frame.
    let mark = dap.mark();
    let label = dap.request(
        "evaluate",
        json!({"expression": "call obj.label()", "frameId": frame_id, "context": "repl"}),
    );
    assert_eq!(label["result"], "(str) obj.label() = 'ok:0'");
    let stop = dap.stopped(mark);
    let frame = focused(&mut dap, &stop);

    let mark = dap.mark();
    let repr = dap.request(
        "evaluate",
        json!({"expression": "call obj", "frameId": frame["id"], "context": "repl"}),
    );
    assert_eq!(repr["result"], "(Box) obj =\nline1\nline2");
    let stop = dap.stopped(mark);
    let frame = focused(&mut dap, &stop);
    assert_eq!(variable(&mut dap, &frame, "Globals", "hits"), "1");

    let mark = dap.mark();
    let div_err = dap.request_error(
        "evaluate",
        json!({"expression": "call 1 / 0", "frameId": frame["id"], "context": "repl"}),
    );
    assert!(
        div_err.contains("ZeroDivisionError"),
        "expected ZeroDivisionError, got: {div_err}"
    );
    let _ = dap.stopped(mark);

    dap.finish();
}
