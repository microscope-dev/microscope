use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Profile, breakpoints, fixture, line_of, source};

fn set_lines(dap: &mut Dap, path: &std::path::Path, lines: &[u64]) -> Vec<Value> {
    breakpoints(&dap.request(
        "setBreakpoints",
        json!({
            "source": {"path": path},
            "breakpoints": lines.iter().map(|line| json!({"line": line})).collect::<Vec<_>>(),
        }),
    ))
}

#[test]
fn source_breakpoints_move_to_code_keep_their_ids_and_explain_failures() {
    let path = source("c/line-sliding.c");
    let comment = line_of(&path, "// a comment inside the function");
    let code = line_of(&path, "sliding_sink = doubled;");
    let between = line_of(&path, "// a comment between the functions");
    let mut dap = Dap::start("source breakpoints");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("line-sliding"),
        json!({"stopOnEntry": true}),
        &Configuration::default(),
    );
    let entry = dap.stopped(started.mark);

    let first = set_lines(&mut dap, &path, &[comment, between]);
    assert_eq!(first[0]["verified"], true);
    assert_eq!(
        first[0]["line"], code,
        "a line without code moves to the next"
    );
    assert_eq!(first[1]["verified"], false);
    assert_eq!(first[1]["reason"], "failed");
    assert_eq!(first[1]["line"], between);
    assert!(
        first[1]["message"]
            .as_str()
            .is_some_and(|message| message.contains("no code")),
        "{first:?}"
    );

    let again = set_lines(&mut dap, &path, &[comment, between]);
    assert_eq!(again, first);

    let settled = set_lines(&mut dap, &path, &[code]);
    assert_eq!(settled[0]["line"], code);
    assert_eq!(set_lines(&mut dap, &path, &[code]), settled);

    let resumed = dap.send("continue", json!({"threadId": entry.thread}));
    dap.success(resumed);
    let stop = dap.stopped(resumed.mark);
    assert_eq!(stop.body["hitBreakpointIds"], json!([settled[0]["id"]]));
    let frames = dap.inspect_as(Profile::VsCode, &stop);
    assert_eq!(
        (frames[0]["name"].clone(), frames[0]["line"].clone()),
        (json!("first_function"), json!(code))
    );

    assert!(set_lines(&mut dap, &path, &[]).is_empty());
    let resumed = dap.send("continue", json!({"threadId": stop.thread}));
    dap.success(resumed);
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true),
        json!({"exitCode": 0})
    );
    dap.finish();
}

#[test]
fn hit_conditions_choose_which_hits_stop_and_reject_ambiguous_counts() {
    let mut dap = Dap::start("hit conditions");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("hit-counts-gcc-o0"),
        json!({"stopOnEntry": true}),
        &Configuration::default(),
    );
    let entry = dap.stopped(started.mark);
    let set = dap.request(
        "setFunctionBreakpoints",
        json!({"breakpoints": [
            {"name": "counted", "hitCondition": ">=38"},
            {"name": "caller", "hitCondition": "5"},
            {"name": "caller", "hitCondition": "%0"},
        ]}),
    );
    let [counted, bare, zero] = &breakpoints(&set)[..] else {
        panic!("three breakpoints");
    };

    assert_eq!(counted["verified"], true);
    assert_eq!(
        bare["message"],
        "invalid hit condition: a bare count is ambiguous; write ==5 to stop only at that hit or >=5 to stop at it and every later hit"
    );
    assert_eq!(
        zero["message"],
        "invalid hit condition: no hit can satisfy %0"
    );

    let mut mark = dap.send("continue", json!({"threadId": entry.thread})).mark;
    for call in 38..=40 {
        let stop = dap.stopped(mark);
        assert_eq!(stop.body["hitBreakpointIds"], json!([counted["id"]]));
        let trace = dap.request("stackTrace", json!({"threadId": stop.thread}));
        let frame = trace["stackFrames"][0]["id"].clone();
        let value = dap.request(
            "evaluate",
            json!({"expression": "call", "frameId": frame, "context": "watch"}),
        );
        assert_eq!(value["result"], call.to_string());
        let resumed = dap.send("continue", json!({"threadId": stop.thread}));
        dap.success(resumed);
        mark = resumed.mark;
    }

    assert_eq!(dap.event(mark, "exited", |_| true), json!({"exitCode": 0}));
    dap.finish();
}

#[test]
fn breakpoints_in_files_no_loaded_module_has_wait_pending() {
    let mut dap = Dap::start("unrelated files");
    let started = dap.launch(
        Profile::Helix,
        &fixture("basic"),
        json!({"stopOnEntry": true}),
        &Configuration {
            sources: vec![
                ("/nonexistent/unrelated.c".into(), vec![3]),
                (source("c/spin.c"), vec![10]),
            ],
            ..Configuration::default()
        },
    );
    for breakpoints in &started.source_breakpoints {
        assert_eq!(breakpoints[0]["verified"], false);
        assert_eq!(breakpoints[0]["reason"], "pending");
        assert!(
            breakpoints[0]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("no loaded module has code for "))
        );
    }

    dap.stopped(started.mark);
    dap.finish();
}

fn counting(dap: &mut Dap) -> crate::dap::Stopped {
    let started = dap.launch(
        Profile::VsCode,
        &fixture("hit-counts-gcc-o0"),
        json!({"stopOnEntry": true}),
        &Configuration::default(),
    );
    dap.stopped(started.mark)
}

fn call_of(dap: &mut Dap, thread: i64) -> String {
    let trace = dap.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let frame = trace["stackFrames"][0]["id"].clone();
    dap.request(
        "evaluate",
        json!({"expression": "call", "frameId": frame, "context": "watch"}),
    )["result"]
        .as_str()
        .expect("result")
        .to_owned()
}

#[test]
fn conditions_stop_only_where_they_hold() {
    let mut dap = Dap::start("conditions");
    let entry = counting(&mut dap);
    let set = dap.request(
        "setFunctionBreakpoints",
        json!({"breakpoints": [
            {"name": "counted", "condition": "call % 10 == 0 || (call > 37 && last_call == call - 1)"},
            {"name": "caller", "condition": "call = 3"},
        ]}),
    );
    let [counted, invalid] = &breakpoints(&set)[..] else {
        panic!("two breakpoints");
    };

    assert_eq!(counted["verified"], true);
    assert_eq!(invalid["verified"], false);
    assert_eq!(
        invalid["message"],
        "invalid condition: conditions and log messages cannot assign; compare with `==`"
    );

    let mut mark = dap.send("continue", json!({"threadId": entry.thread})).mark;

    for expected in ["10", "20", "30", "38", "39", "40"] {
        let stop = dap.stopped(mark);
        assert_eq!(stop.body["hitBreakpointIds"], json!([counted["id"]]));
        assert_eq!(call_of(&mut dap, stop.thread), expected);
        let resumed = dap.send("continue", json!({"threadId": stop.thread}));
        dap.success(resumed);
        mark = resumed.mark;
    }

    assert_eq!(dap.event(mark, "exited", |_| true), json!({"exitCode": 0}));
    dap.finish();
}

#[test]
fn logpoints_log_values_instead_of_stopping() {
    let path = source("c/hit-counts.c");
    let line = line_of(&path, "last_call = call;");
    let mut dap = Dap::start("logpoints");
    let entry = counting(&mut dap);
    let set = dap.request(
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": [
            {"line": line, "logMessage": "call {call} after {last_call}, {{braces}}"},
            {"line": line, "logMessage": "seven", "condition": "call == 7"},
            {"line": line, "logMessage": "bad {call +}"},
        ]}),
    );
    let set = breakpoints(&set);
    assert_eq!(
        (&set[0]["verified"], &set[1]["verified"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(
        set[2]["message"],
        "invalid log message: expected an operand, found the end of the expression"
    );
    let resumed = dap.send("continue", json!({"threadId": entry.thread}));
    dap.success(resumed);
    assert_eq!(
        dap.event(resumed.mark, "exited", |_| true),
        json!({"exitCode": 0})
    );
    let console = dap.output_text(resumed.mark, "console");
    let expected = (1..=40)
        .map(|call| {
            let mut line = format!("call {call} after {}, {{braces}}\n", call - 1);
            if call == 7 {
                line.push_str("seven\n");
            }

            line
        })
        .collect::<String>();

    assert_eq!(console, expected);
    dap.finish();
}

#[test]
fn a_condition_that_cannot_be_evaluated_stops_and_says_why() {
    let mut dap = Dap::start("condition errors");
    let entry = counting(&mut dap);
    let set = dap.request(
        "setFunctionBreakpoints",
        json!({"breakpoints": [{"name": "counted", "condition": "no_such_value > 1"}]}),
    );
    let id = breakpoints(&set)[0]["id"].clone();
    let resumed = dap.send("continue", json!({"threadId": entry.thread}));
    dap.success(resumed);
    let stop = dap.stopped(resumed.mark);
    assert_eq!(stop.body["hitBreakpointIds"], json!([id]));
    assert_eq!(call_of(&mut dap, stop.thread), "1");
    let important = dap.output_containing(resumed.mark, "important", "condition");
    assert_eq!(
        important,
        format!(
            "breakpoint {id} stopped because its condition could not be evaluated: \
             no variable is named `no_such_value` here\n"
        )
    );
    dap.finish();
}
