use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Profile, Stopped, line_of, source};
use crate::support::node;

fn line(marker: &str) -> u64 {
    line_of(&source("node/uat.js"), &format!("// {marker}"))
}

fn top(dap: &mut Dap, stop: &Stopped) -> Value {
    let trace = dap.request(
        "stackTrace",
        json!({"threadId": stop.thread, "startFrame": 0, "levels": 64}),
    );
    let regardless = ["breakpoint", "step"].contains(&stop.reason.as_str());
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

fn scope(dap: &mut Dap, frame: &Value, scope: &str) -> (Vec<String>, Vec<Value>) {
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]}));
    let scopes = scopes["scopes"].as_array().expect("scopes").clone();
    let names = scopes
        .iter()
        .filter_map(|found| found["name"].as_str().map(str::to_owned))
        .collect();
    let reference = scopes
        .iter()
        .find(|found| found["name"] == scope)
        .unwrap_or_else(|| panic!("no {scope} scope: {scopes:?}"))["variablesReference"]
        .clone();
    let variables = dap.request("variables", json!({"variablesReference": reference}));
    (
        names,
        variables["variables"]
            .as_array()
            .expect("variables")
            .clone(),
    )
}

fn value<'a>(variables: &'a [Value], name: &str) -> &'a Value {
    &variables
        .iter()
        .find(|variable| variable["name"] == name)
        .unwrap_or_else(|| panic!("no {name}: {variables:?}"))["value"]
}

#[test]
fn a_launched_node_program_breaks_steps_and_stops_where_it_throws() {
    let mut dap = Dap::start("node launch");
    let script = node::fixture("uat.js");
    let started = dap.launch(
        Profile::VsCode,
        &node::node("26"),
        json!({"args": [script]}),
        &Configuration {
            sources: vec![(script.clone(), vec![line("AREA_LINE")])],
            exceptions: Some(json!({"filters": []})),
            ..Configuration::default()
        },
    );

    let filters: Vec<&str> = started.capabilities["exceptionBreakpointFilters"]
        .as_array()
        .expect("filters")
        .iter()
        .filter_map(|filter| filter["filter"].as_str())
        .collect();
    for filter in ["javascript-thrown", "javascript-uncaught"] {
        assert!(filters.contains(&filter), "no {filter}: {filters:?}");
    }

    let stop = dap.stopped(started.mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    let frame = top(&mut dap, &stop);
    assert_eq!(frame["name"], "area", "{frame}");
    assert_eq!(frame["line"], line("AREA_LINE"), "{frame}");
    assert!(
        frame["source"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("tests/fixtures/node/uat.js")),
        "{frame}"
    );
    let column = std::fs::read_to_string(&script)
        .expect("the fixture")
        .lines()
        .find(|text| text.contains("// AREA_LINE"))
        .and_then(|text| text.find("side * side"))
        .expect("the multiplication");
    assert_eq!(frame["column"], column + 1, "{frame}");

    let mark = dap.mark();
    dap.request("next", json!({"threadId": stop.thread}));
    let stop = dap.stopped(mark);
    assert_eq!(stop.reason, "step", "{stop:?}");
    let frame = top(&mut dap, &stop);
    assert_eq!(frame["name"], "area", "{frame}");
    assert_eq!(frame["line"], line("RETURN_LINE"), "{frame}");

    let (names, locals) = scope(&mut dap, &frame, "Locals");
    assert_eq!(value(&locals, "result"), "16", "{locals:?}");
    let (_, arguments) = scope(&mut dap, &frame, "Arguments");
    assert_eq!(value(&arguments, "side"), "4", "{arguments:?}");
    assert_eq!(
        names,
        ["Arguments", "Locals", "Global", "Registers"],
        "{names:?}"
    );

    dap.request(
        "setExceptionBreakpoints",
        json!({"filters": ["javascript-thrown"]}),
    );
    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let stop = dap.stopped(mark);
    assert_eq!(stop.reason, "exception", "{stop:?}");
    let frame = top(&mut dap, &stop);
    assert_eq!(frame["name"], "fail", "{frame}");
    assert_eq!(frame["line"], line("THROW_LINE"), "{frame}");
    let info = dap.request("exceptionInfo", json!({"threadId": stop.thread}));
    assert!(
        info["description"]
            .as_str()
            .is_some_and(|text| text.contains("the shape is wrong")),
        "{info}"
    );

    dap.request("setExceptionBreakpoints", json!({"filters": []}));
    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let exited = dap.event(mark, "exited", |_| true);
    assert_eq!(exited["exitCode"], 0, "{exited}");
    dap.output_containing(started.mark, "stdout", "DONE");
    dap.finish();
}

#[test]
fn a_node_cores_event_loop_work_is_listed_as_threads() {
    let mut dap = Dap::start("node tasks");
    let started = dap.begin(
        Profile::VsCode,
        (
            "attach",
            json!({"coreFile": crate::dap::fixture("node-tasks-26.core")}),
        ),
        &Configuration::default(),
    );
    dap.stopped(started.mark);

    let threads = dap.request("threads", Value::Null)["threads"]
        .as_array()
        .expect("threads")
        .clone();
    let ids: std::collections::BTreeSet<i64> = threads
        .iter()
        .map(|thread| thread["id"].as_i64().expect("an integer id"))
        .collect();
    assert_eq!(ids.len(), threads.len(), "{threads:#?}");
    assert!(
        ids.iter().all(|id| (1..=i64::from(i32::MAX)).contains(id)),
        "{ids:?}"
    );
    let named = |prefix: &str| {
        threads
            .iter()
            .find(|thread| {
                thread["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .unwrap_or_else(|| panic!("no thread named {prefix}: {threads:#?}"))
            .clone()
    };
    let timer = named("[2] timeout 30000 ms — callback sessionTimeout at ");
    assert!(
        timer["name"]
            .as_str()
            .is_some_and(|name| name.ends_with("tests/fixtures/node/tasks.js:52 {type: Timeout}")),
        "{timer}"
    );
    let trace = dap.request("stackTrace", json!({"threadId": timer["id"], "levels": 16}));
    assert_eq!(trace["stackFrames"], json!([]), "{trace}");

    let job = threads
        .iter()
        .find(|thread| {
            thread["name"]
                .as_str()
                .is_some_and(|name| name.contains("— thread-pool job (thread "))
        })
        .unwrap_or_else(|| panic!("no pool job: {threads:#?}"));
    let trace = dap.request("stackTrace", json!({"threadId": job["id"], "levels": 64}));
    assert!(
        trace["stackFrames"]
            .as_array()
            .is_some_and(|frames| frames.iter().any(|frame| frame["name"]
                .as_str()
                .is_some_and(|name| name.contains("worker")))),
        "{trace}"
    );
    dap.finish();
}

#[test]
fn loaded_sources_and_console_breakpoints_work_for_node() {
    let scratch = crate::support::ScratchDir::new("dap-node-sources");
    let helper = scratch.path().join("helper.cjs");
    let main = scratch.path().join("main.cjs");
    std::fs::write(
        &helper,
        "function double(x) {\n  const out = x * 2;\n  return out;\n}\nmodule.exports = { double };\n",
    )
    .expect("write helper.cjs");
    std::fs::write(
        &main,
        "const { double } = require('./helper.cjs');\nconsole.log(double(21));\n",
    )
    .expect("write main.cjs");
    let helper_canon = std::fs::canonicalize(&helper).expect("canonicalize helper");
    let main_canon = std::fs::canonicalize(&main).expect("canonicalize main");

    let mut dap = Dap::start("node loadedSources");
    let mark = dap.mark();
    dap.request(
        "initialize",
        json!({"adapterID": "microscope", "linesStartAt1": true, "columnsStartAt1": true}),
    );
    dap.event(mark, "initialized", |_| true);

    let launch = dap.send(
        "launch",
        json!({
            "program": node::node("26"),
            "args": ["main.cjs"],
            "cwd": scratch.path(),
        }),
    );

    // Before configurationDone (program not started yet), loadedSources already lists
    // the launch entry script first, and marks Node's native DWARF sources as runtime.
    let initial = dap.request("loadedSources", Value::Null);
    let initial_sources = initial["sources"].as_array().expect("sources");
    assert!(!initial_sources.is_empty(), "{initial}");
    assert_eq!(initial_sources[0]["path"], main_canon.display().to_string());
    assert_eq!(initial_sources[0]["origin"], "script");
    assert_eq!(initial_sources[0]["presentationHint"], "normal");
    assert!(initial_sources[0].get("sourceReference").is_none());
    for source in &initial_sources[1..] {
        assert_eq!(
            source["presentationHint"], "deemphasize",
            "non-script native Node source must be deemphasized: {source}"
        );
        assert_eq!(source["origin"], "runtime", "{source}");
    }

    // Set a breakpoint via the debug console before running; verify "new" event carries source+line.
    let bp_mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"context": "repl", "expression": "break helper.cjs:2"}),
    );
    let added = dap.event(bp_mark, "breakpoint", |body| body["reason"] == "new");
    let console_bp_id = added["breakpoint"]["id"].as_i64().expect("bp id");
    assert_eq!(added["breakpoint"]["line"], 2, "{added}");
    assert_eq!(
        added["breakpoint"]["source"]["path"],
        helper_canon.display().to_string(),
        "{added}"
    );

    let run_mark = dap.mark();
    dap.request("configurationDone", Value::Null);
    dap.success(launch);

    // Live loadedSource event fires when V8 parses helper.cjs.
    let loaded_helper = dap.event(run_mark, "loadedSource", |body| {
        body["reason"] == "new" && body["source"]["path"] == helper_canon.display().to_string()
    });
    assert_eq!(loaded_helper["source"]["origin"], "script");
    assert_eq!(loaded_helper["source"]["presentationHint"], "normal");

    // Execution stops at the console breakpoint in helper.cjs:2.
    let stop = dap.stopped(run_mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    let frame = top(&mut dap, &stop);
    assert_eq!(frame["line"], 2, "{frame}");
    assert_eq!(
        frame["source"]["path"],
        helper_canon.display().to_string(),
        "{frame}"
    );

    // loadedSources now lists both user JS scripts first, followed by deemphasized runtime sources.
    let after = dap.request("loadedSources", Value::Null);
    let after_sources = after["sources"].as_array().expect("sources");
    let script_paths: Vec<&str> = after_sources
        .iter()
        .take_while(|source| source["presentationHint"] != "deemphasize")
        .filter_map(|source| source["path"].as_str())
        .collect();
    assert_eq!(
        script_paths,
        vec![
            helper_canon.display().to_string().as_str(),
            main_canon.display().to_string().as_str(),
        ],
        "user scripts must appear first before deemphasized runtime sources: {script_paths:?}"
    );

    // Removing the console breakpoint via microscope/removeBreakpoint emits "removed".
    let rm_mark = dap.mark();
    dap.request("microscope/removeBreakpoint", json!({"id": console_bp_id}));
    let removed = dap.event(rm_mark, "breakpoint", |body| {
        body["reason"] == "removed" && body["breakpoint"]["id"] == console_bp_id
    });
    assert_eq!(removed["breakpoint"]["id"], console_bp_id);

    let cont_mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let exited = dap.event(cont_mark, "exited", |_| true);
    assert_eq!(exited["exitCode"], 0, "{exited}");
    dap.finish();
}

#[test]
fn console_breakpoint_prefers_user_script_over_node_modules() {
    let scratch = crate::support::ScratchDir::new("dap-amb-script");
    let src_dir = scratch.path().join("src");
    let dep_dir = scratch.path().join("node_modules/a");
    std::fs::create_dir_all(&src_dir).expect("create src");
    std::fs::create_dir_all(&dep_dir).expect("create node_modules/a");

    let user_util = src_dir.join("util.js");
    let dep_util = dep_dir.join("util.js");
    let main_js = scratch.path().join("main.js");
    std::fs::write(
        &user_util,
        "exports.f = () => {\n  return 'from my code';\n};\n",
    )
    .expect("write src/util.js");
    std::fs::write(
        &dep_util,
        "exports.f = () => {\n  return 'from the library';\n};\n",
    )
    .expect("write node_modules/a/util.js");
    std::fs::write(
        &main_js,
        "const a = require('a/util.js'), b = require('./src/util.js');\nb.f();\n",
    )
    .expect("write main.js");

    let user_canon = std::fs::canonicalize(&user_util).expect("canonical src/util.js");

    let mut dap = Dap::start("node amb breakpoint link");
    let started = dap.launch(
        Profile::VsCode,
        &node::node("26"),
        json!({"args": [&main_js], "stopOnEntry": true}),
        &Configuration::default(),
    );
    let entry_stop = dap.stopped(started.mark);
    let _ = dap.request("loadedSources", Value::Null);

    let eval_mark = dap.mark();
    dap.request(
        "evaluate",
        json!({"expression": "break util.js:2", "context": "repl"}),
    );
    let added = dap.event(eval_mark, "breakpoint", |body| body["reason"] == "new");
    let bp_id = added["breakpoint"]["id"].as_u64().expect("bp id");

    let run_mark = dap.mark();
    dap.request("continue", json!({"threadId": entry_stop.thread}));
    let stop = dap.stopped(run_mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");

    let changed = dap.event(eval_mark, "breakpoint", |body| {
        body["reason"] == "changed"
            && body["breakpoint"]["id"] == bp_id
            && body["breakpoint"]["verified"] == true
            && body["breakpoint"]["source"]["path"] == user_canon.display().to_string()
    });
    assert_eq!(
        changed["breakpoint"]["source"]["path"],
        user_canon.display().to_string(),
        "breakpoint link must point to user src/util.js, not node_modules/a/util.js: {changed}"
    );

    let cont_mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let exited = dap.event(cont_mark, "exited", |_| true);
    assert_eq!(exited["exitCode"], 0, "{exited}");
    dap.finish();
}

#[test]
fn node_frames_above_selected_js_frame_are_subtle_at_breakpoint_and_after_step() {
    let scratch = crate::support::ScratchDir::new("dap-node-subtle-frames");
    let plain = scratch.path().join("plainjs.cjs");
    std::fs::write(
        &plain,
        concat!(
            "'use strict';\n",
            "function add(a, b) {\n",
            "  const sum = a + b;\n",
            "  return sum;\n",
            "}\n",
            "setTimeout(() => {\n", // sleep-ok: workload
            "  const x = add(2, 3);\n",
            "  console.log(x);\n",
            "}, 50);\n",
        ),
    )
    .expect("write plainjs.cjs");

    let assert_web_opens_on_js_frame = |dap: &mut Dap, stop: &Stopped, want_line: u64| {
        let trace = dap.request(
            "stackTrace",
            json!({"threadId": stop.thread, "levels": 200}),
        );
        let frames = trace["stackFrames"].as_array().expect("stackFrames");
        let picked = frames
            .iter()
            .position(|frame| {
                frame.get("presentationHint").and_then(Value::as_str) != Some("subtle")
            })
            .unwrap_or(0);
        let js_index = frames
            .iter()
            .position(|frame| {
                frame
                    .pointer("/source/path")
                    .and_then(Value::as_str)
                    .is_some_and(|path| path.ends_with("plainjs.cjs"))
            })
            .unwrap_or_else(|| panic!("no JS frame in stackTrace: {trace}"));
        assert_eq!(
            picked, js_index,
            "web debugger must open on JS frame {js_index}, not frame {picked} ({})",
            frames[picked]
        );
        assert_eq!(frames[picked]["line"], want_line, "{}", frames[picked]);
        let scopes = dap.request("scopes", json!({"frameId": frames[picked]["id"]}));
        assert!(scopes["scopes"].is_array(), "scopes failed: {scopes}");
    };

    let mut dap = Dap::start("node web frame selection");
    let started = dap.launch(
        Profile::VsCode,
        &node::node("26"),
        json!({"args": [&plain]}),
        &Configuration {
            sources: vec![(plain, vec![3])],
            ..Configuration::default()
        },
    );

    let stop = dap.stopped(started.mark);
    assert_eq!(stop.reason, "breakpoint", "{stop:?}");
    assert_web_opens_on_js_frame(&mut dap, &stop, 3);

    let mark = dap.mark();
    dap.request("next", json!({"threadId": stop.thread}));
    let stop = dap.stopped(mark);
    assert_eq!(stop.reason, "step", "{stop:?}");
    assert_web_opens_on_js_frame(&mut dap, &stop, 4);

    let mark = dap.mark();
    dap.request("continue", json!({"threadId": stop.thread}));
    let exited = dap.event(mark, "exited", |_| true);
    assert_eq!(exited["exitCode"], 0, "{exited}");
    dap.finish();
}
