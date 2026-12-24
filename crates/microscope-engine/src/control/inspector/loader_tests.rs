use serde_json::{Value, json};

use super::super::cdp::Incoming;
use super::scripted_tests::{Request, Scripted, begin_step, paused};
use crate::StepKind;
use crate::protocol::StopReason;
use microscope_lang_node::inspector_protocol as cdp;

/// What V8 calls the breakpoint in each function.
const COMPILES: &str = "b:compileFunctionForCJSLoader";
const COMPILED: &str = "b:dirname";
const COMMONJS: &str = "b:maybeCacheSourceMap";
const ES_MODULE: &str = "b:evaluateSync";
const VM_SCRIPT: &str = "b:constructor";

/// Where V8 can pause in the one function of script 7.
const PLACES: [(u64, u64, &str); 7] = [
    (1, 0, ""),
    (5, 0, "call"),
    (5, 9, "call"),
    (7, 0, ""),
    (7, 9, "call"),
    (8, 0, "debuggerStatement"),
    (9, 0, "return"),
];

/// Script 8. V8 can pause at both calls of its first line, and twice in the function.
const FUNCTIONS: &str = "f(`target() { ${g()} }`);\nfunction target() { return 1; }\n";

/// The places of script 8 in a range, which are all in the function that the range starts in.
fn places_of_functions(params: &Value) -> Value {
    let at = |place: &Value| {
        Some((
            place["lineNumber"].as_u64()?,
            place["columnNumber"].as_u64()?,
        ))
    };
    let start = at(&params["start"]).expect("a start");
    let end = at(&params["end"]).unwrap_or((u64::MAX, 0));
    let places = if start.0 == 1 {
        [(1, 20), (1, 30)]
    } else {
        [(0, 0), (0, 16)]
    };
    let within = places
        .iter()
        .filter(|&&place| start <= place && place < end);
    let listed = within.map(
        |(line, column)| json!({ "scriptId": "8", "lineNumber": line, "columnNumber": column }),
    );
    json!({ "locations": listed.collect::<Vec<_>>() })
}

/// Answers a search for the loader's functions as Node 24 does, and one for functions of script 8.
fn answer(request: &Request) -> Option<Value> {
    let object = |id: &str| json!({ "type": "object", "objectId": id });
    let property = |name: &str| json!({ "name": name, "value": object(name) });
    let params = &request.params;
    Some(match request.method.as_str() {
        cdp::EVALUATE => {
            let expression = params["expression"].as_str().expect("an expression");
            let known = [
                "createRequire",
                "'path'",
                "findSourceMap",
                "register",
                "compileFunction",
                "Script",
                "AsyncFunction",
            ];
            let name = known.into_iter().find(|name| expression.contains(name));
            json!({ "result": object(name.expect("a known object")) })
        }
        cdp::GET_PROPERTIES => match params["objectId"].as_str().expect("an object") {
            of @ ("createRequire" | "findSourceMap" | "register") => json!({
                "result": [property("length")],
                "internalProperties": [{ "name": "[[Scopes]]", "value": object(&format!("{of} scopes")) }],
            }),
            function @ "compileFunction" => json!({
                "result": [],
                "internalProperties": [{
                    "name": cdp::FUNCTION_LOCATION,
                    "value": { "type": "object", "value": { "scriptId": function } },
                }],
            }),
            "createRequire scopes" => {
                json!({ "result": [{ "name": "0", "value": object("modules") }] })
            }
            "modules" => {
                json!({ "result": [property("other"), property("compileFunctionForCJSLoader")] })
            }
            "'path'" => json!({ "result": [property("dirname")] }),
            "Script" => json!({ "result": [property("constructor")] }),
            "AsyncFunction" => {
                json!({ "result": [property("Function"), property("AsyncFunction")] })
            }
            "findSourceMap scopes" => {
                json!({ "result": [{ "name": "0", "value": object("map cache") }] })
            }
            "register scopes" => json!({ "result": [{ "name": "0", "value": object("loader") }] }),
            "map cache" => {
                json!({ "result": [property("other"), property("maybeCacheSourceMap")] })
            }
            "loader" => json!({ "result": [property("ModuleWrap")] }),
            "ModuleWrap" => json!({ "result": [property("prototype")] }),
            "prototype" => json!({ "result": [property("evaluate"), property("evaluateSync")] }),
            other => panic!("the properties of {other}"),
        },
        cdp::SEARCH_SCRIPT if params["scriptId"] == "8" => {
            json!({ "result": [{ "lineNumber": 0, "lineContent": FUNCTIONS.lines().next() }] })
        }
        cdp::SEARCH_SCRIPT => json!({ "result": [] }),
        cdp::SCRIPT_SOURCE => json!({ "scriptSource": FUNCTIONS }),
        cdp::POSSIBLE_BREAKPOINTS if params["start"]["scriptId"] == "8" => {
            places_of_functions(params)
        }
        cdp::POSSIBLE_BREAKPOINTS => {
            let place = |line: u64, kind: &str| {
                json!({
                    "scriptId": params["start"]["scriptId"],
                    "lineNumber": line, "columnNumber": 2, "type": kind,
                })
            };
            if params["start"]["scriptId"] == "7" {
                return Some(json!({ "locations": PLACES.map(|(line, column, kind)| {
                    json!({ "scriptId": "7", "lineNumber": line, "columnNumber": column, "type": kind })
                }) }));
            }
            json!({ "locations": [place(4, "call"), place(9, "return")] })
        }
        cdp::SET_BREAKPOINT_ON_CALL => {
            json!({ "breakpointId": format!("b:{}", params["objectId"].as_str()?) })
        }
        cdp::SET_BREAKPOINT_AT => {
            let script = params["location"]["scriptId"].as_str()?;
            let id = if script == "7" {
                let at = &params["location"];
                format!("b:7:{}:{}", at["lineNumber"], at["columnNumber"])
            } else {
                format!("b:{script}")
            };
            json!({ "breakpointId": id, "actualLocation": params["location"] })
        }
        cdp::SET_BREAKPOINT => json!({ "breakpointId": "b:url", "locations": [] }),
        cdp::SET_INSTRUMENTATION => json!({ "breakpointId": "b:instrumentation" }),
        _ => return None,
    })
}

/// Answers every request until none is left, and returns all of them.
fn settle(scripted: &mut Scripted) -> Vec<Request> {
    let mut all = Vec::new();
    loop {
        let sent = scripted.sent();
        if sent.is_empty() {
            return all;
        }
        for request in &sent {
            if let Some(result) = answer(request) {
                scripted.inspector.reply(request, result);
                scripted.pump_reply();
            }
        }
        all.extend(sent);
    }
}

/// Connects to a Node that has the loader's functions, with a breakpoint on a line of `path`.
fn connected_with_line(path: &str) -> Scripted {
    let mut scripted = Scripted::connecting(1);
    assert_eq!(scripted.pump(), Incoming::Connected);
    scripted.add_line(path, 1, crate::BreakpointOptions::default());
    settle(&mut scripted);
    scripted
}

fn names(requests: &[Request]) -> Vec<&str> {
    let names = requests.iter().map(|request| request.method.as_str());
    names.collect()
}

fn event(scripted: &mut Scripted, method: &str, params: Value) {
    scripted.inspector.event(&[], method, params);
    scripted.pump_event(method);
}

/// V8 reports a script whose ten lines are those of `app.scripted`.
fn report(scripted: &mut Scripted, url: &str) {
    // {"version":3,"sources":["app.scripted"],"names":[],
    // "mappings":"AAAA;AACA;AACA;AACA;AACA;AACA;AACA;AACA;AACA;AACA"}
    let map = "data:application/json;base64,\
               eyJ2ZXJzaW9uIjozLCJzb3VyY2VzIjpbImFwcC5zY3JpcHRlZCJdLCJuYW1lcyI6W10sIm1hcHBpbmdz\
               IjoiQUFBQTtBQUNBO0FBQ0E7QUFDQTtBQUNBO0FBQ0E7QUFDQTtBQUNBO0FBQ0E7QUFDQSJ9";
    let script = json!({ "scriptId": "7", "url": url, "sourceMapURL": map });
    event(scripted, cdp::SCRIPT_PARSED, script);
}

fn pause_at(scripted: &mut Scripted, breakpoint: &str) -> Vec<Request> {
    event(scripted, cdp::PAUSED, paused("other", &[breakpoint], 3));
    settle(scripted)
}

#[test]
fn a_program_runs_once_the_loader_s_breakpoints_are_set() {
    let mut scripted = Scripted::connecting(1);
    assert_eq!(scripted.pump(), Incoming::Connected);
    scripted.add_line("app.scripted", 1, crate::BreakpointOptions::default());
    let begun = scripted.sent();
    event(&mut scripted, cdp::WAITING, json!({}));
    assert_eq!(scripted.sent_names(), [""; 0], "the program waits");

    for request in &begun {
        if let Some(result) = answer(request) {
            scripted.inspector.reply(request, result);
            scripted.pump_reply();
        }
    }
    let rest = settle(&mut scripted);
    let searched = [cdp::GET_PROPERTIES, cdp::POSSIBLE_BREAKPOINTS];
    let set = rest
        .iter()
        .skip_while(|request| searched.contains(&request.method.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        set.iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        [
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT_AT,
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT_ON_CALL,
            cdp::SET_BREAKPOINT,
            cdp::RELEASE,
        ]
    );
    let returns = json!({ "scriptId": "compileFunction", "lineNumber": 9, "columnNumber": 2 });
    assert!(
        set.iter()
            .any(|request| request.params["location"] == returns),
        "{set:?}"
    );
    let sentinel = &set[set.len() - 2];
    assert_eq!(
        sentinel.params["urlRegex"], "^/(?!.*/node_modules/)",
        "the sentinel leaves files to the loader"
    );
}

#[test]
fn a_mapped_script_s_breakpoints_are_set_before_the_loader_goes_on() {
    let mut scripted = connected_with_line("app.scripted");
    let plain = json!({ "scriptId": "6", "url": "file:///srv/plain.js", "sourceMapURL": "" });
    event(&mut scripted, cdp::SCRIPT_PARSED, plain);
    assert_eq!(
        scripted.sent_names(),
        [""; 0],
        "a plain script costs nothing"
    );

    report(&mut scripted, "file:///srv/app.js");
    let set = settle(&mut scripted);
    assert_eq!(names(&set), [cdp::SET_BREAKPOINT_AT]);
    assert_eq!(set[0].params["location"]["scriptId"], "7");
    assert_eq!(names(&pause_at(&mut scripted, COMMONJS)), [cdp::RESUME]);
}

#[test]
fn v8_s_own_pause_waits_for_a_script_it_reports_late() {
    let mut scripted = connected_with_line("app.scripted");
    assert_eq!(names(&pause_at(&mut scripted, ES_MODULE)), [cdp::RESUME]);

    // A script in `node_modules` does not stand for the one that the loader compiles next.
    report(&mut scripted, "file:///srv/node_modules/lib/x.js");
    settle(&mut scripted);
    let sent = pause_at(&mut scripted, VM_SCRIPT);
    assert_eq!(names(&sent), [cdp::SET_INSTRUMENTATION, cdp::RESUME]);
    assert_eq!(names(&pause_at(&mut scripted, VM_SCRIPT)), [cdp::RESUME]);

    let late = paused(cdp::INSTRUMENTATION, &[], 0);
    event(&mut scripted, cdp::PAUSED, late);
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
}

#[test]
fn the_loader_s_breakpoints_follow_the_line_breakpoints() {
    let mut scripted = connected_with_line("app.scripted");
    let inside = scripted.add_line(
        "/srv/node_modules/lib/x.scripted",
        1,
        crate::BreakpointOptions::default(),
    );
    let loader = |sent: &[Request], node_modules| {
        let wanted = cdp::Wanted {
            mapped: Some(node_modules),
            text: None,
        };
        let condition = cdp::Loads::Mapped.condition(&wanted).expect("a condition");
        let set = |request: &&Request| request.params["condition"] == *condition;
        sent.iter().filter(set).count()
    };
    let sent = settle(&mut scripted);
    assert_eq!(loader(&sent, true), 1, "{sent:?}");

    let remove = |scripted: &mut Scripted, id| {
        scripted
            .harness
            .edit(|reply| super::super::Edit::RemoveBreakpoint { id, reply })
            .try_recv()
            .expect("a reply")
            .expect("removed");
        settle(scripted)
    };
    let sent = remove(&mut scripted, inside.id);
    assert_eq!(loader(&sent, false), 1);

    let last = scripted.harness.controller.snapshot().breakpoints[0].id;
    let sent = remove(&mut scripted, last);
    let removed = |id: &str| {
        sent.iter().any(|request| {
            request.method == cdp::REMOVE_BREAKPOINT && request.params["breakpointId"] == id
        })
    };
    assert!([COMMONJS, ES_MODULE, VM_SCRIPT].into_iter().all(removed));
}

#[test]
fn the_sentinel_stands_in_for_a_loader_breakpoint_v8_refuses() {
    let mut scripted = Scripted::connecting(1);
    assert_eq!(scripted.pump(), Incoming::Connected);
    scripted.add_line("app.scripted", 1, crate::BreakpointOptions::default());
    let refused = loop {
        let sent = scripted.sent();
        for request in &sent {
            if let Some(result) = answer(request)
                && request.method != cdp::SET_BREAKPOINT_ON_CALL
            {
                scripted.inspector.reply(request, result);
                scripted.pump_reply();
            }
        }
        let mut calls = sent.into_iter();
        if let Some(call) = calls.find(|request| request.method == cdp::SET_BREAKPOINT_ON_CALL) {
            break call;
        }
    };
    scripted.inspector.refuse(&refused);
    scripted.pump_reply();
    let sent = scripted.sent();
    let sentinel = sent.last().expect("a sentinel");
    assert_eq!(
        sentinel.params["urlRegex"],
        "^(?:file://)?/(?!.*/node_modules/)"
    );
}

/// Reports a pause at breakpoints in script 7, on these lines from the innermost frame out.
fn pause_in(scripted: &mut Scripted, hits: &[&str], lines: &[u64]) -> Vec<Request> {
    let depth = u64::try_from(lines.len()).expect("a depth");
    let mut pause = paused("other", hits, depth);
    for (frame, line) in lines.iter().enumerate() {
        let frame = &mut pause["callFrames"][frame];
        frame["location"]["lineNumber"] = json!(line);
        frame["functionLocation"] = json!({ "scriptId": "7", "lineNumber": 0, "columnNumber": 0 });
    }
    event(scripted, cdp::PAUSED, pause);
    scripted.harness.settle_requested_stops();
    settle(scripted)
}

/// Stops the program on line 5 of script 7, called from line 7, and steps from there. Returns
/// where breakpoints are set once V8 pauses in the loader.
fn step_over_a_load(kind: StepKind) -> (Scripted, Vec<Value>) {
    let mut scripted = connected_with_line("app.scripted");
    report(&mut scripted, "file:///srv/app.js");
    settle(&mut scripted);
    scripted.harness.start_continue();
    pause_in(&mut scripted, &["b:7:0:0"], &[5, 7]);
    assert_eq!(scripted.stops().len(), 1, "the breakpoint stops");

    begin_step(&mut scripted, kind);
    settle(&mut scripted);
    let mut sent = pause_at(&mut scripted, COMMONJS);
    assert_eq!(sent.pop().expect("a command").method, cdp::RESUME);
    let places = sent.iter().map(|request| {
        assert_eq!(request.method, cdp::SET_BREAKPOINT_AT);
        let at = &request.params["location"];
        json!([at["lineNumber"], at["columnNumber"]])
    });
    let places = places.collect();
    (scripted, places)
}

fn ends_the_step(scripted: &mut Scripted, hit: &str, lines: &[u64], kind: StepKind) {
    assert_eq!(scripted.stops(), []);
    let sent = pause_in(scripted, &[hit], lines);
    let removed = |request: &Request| request.method == cdp::REMOVE_BREAKPOINT;
    assert!(sent.len() > 2 && sent.iter().all(removed), "{sent:?}");
    let main = super::super::debug_thread_id(scripted.main());
    assert_eq!(scripted.stops(), [(main, StopReason::Step { kind })]);
}

#[test]
fn a_step_over_a_load_ends_in_the_function_it_began_in() {
    let (mut scripted, places) = step_over_a_load(StepKind::OverSource);
    // Line 5 may go on with the same statement, and V8 stops at the one on line 8 by itself.
    assert_eq!(places, [json!([1, 0]), json!([7, 0]), json!([9, 0])]);

    let sent = pause_at(&mut scripted, ES_MODULE);
    assert_eq!(names(&sent), [cdp::RESUME], "the breakpoints stay");
    let sent = pause_in(&mut scripted, &["b:7:7:0"], &[7, 5, 7]);
    assert_eq!(names(&sent), [cdp::RESUME], "a deeper call of the function");
    ends_the_step(&mut scripted, "b:7:7:0", &[7, 7], StepKind::OverSource);
}

#[test]
fn a_step_out_of_a_load_ends_in_the_caller() {
    let (mut scripted, places) = step_over_a_load(StepKind::Out);
    let expected = [[7, 0], [5, 0], [1, 0], [7, 9], [9, 0]].map(|place| json!(place));
    assert_eq!(places, expected);

    let sent = pause_in(&mut scripted, &["b:7:7:9"], &[7, 7]);
    assert_eq!(names(&sent), [cdp::RESUME], "the callee runs on");
    ends_the_step(&mut scripted, "b:7:7:9", &[7], StepKind::Out);
}

#[test]
fn an_interrupt_in_node_s_loader_stops_there() {
    let mut scripted = connected_with_line("app.scripted");
    scripted.harness.start_continue();
    let process = crate::ProcessId::new(scripted.main().get());
    super::super::run_control::begin_pause(&mut scripted.harness.controller, process)
        .expect("the pause begins");
    assert_eq!(scripted.sent_names(), [cdp::PAUSE]);

    event(
        &mut scripted,
        cdp::PAUSED,
        paused("ambiguous", &[COMMONJS], 3),
    );
    scripted.harness.settle_requested_stops();
    let main = super::super::debug_thread_id(scripted.main());
    assert_eq!(scripted.stops(), [(main, StopReason::Pause)]);
}

/// Connects to a Node that has the loader's functions, with a breakpoint in the function `target`.
fn connected_with_function() -> Scripted {
    let mut scripted = Scripted::connecting(1);
    assert_eq!(scripted.pump(), Incoming::Connected);
    add_function(&mut scripted);
    settle(&mut scripted);
    scripted
}

fn add_function(scripted: &mut Scripted) {
    scripted.add(
        crate::protocol::BreakpointSpec::Function("js:target".to_owned()),
        crate::BreakpointOptions::default(),
    );
}

fn report_plain(scripted: &mut Scripted, id: &str) {
    let url = format!("file:///srv/{id}.js");
    let script = json!({ "scriptId": id, "url": url, "sourceMapURL": "" });
    event(scripted, cdp::SCRIPT_PARSED, script);
}

#[test]
fn a_function_s_breakpoint_is_set_before_its_module_runs() {
    let mut scripted = connected_with_function();
    // Neither has the name, so V8 did not pause.
    report_plain(&mut scripted, "5");
    report_plain(&mut scripted, "6");
    assert_eq!(scripted.sent_names(), [""; 0], "a script costs nothing");

    let sent = pause_at(&mut scripted, COMPILES);
    let searches = [cdp::SEARCH_SCRIPT; 2];
    let compiled = [cdp::SET_BREAKPOINT_ON_CALL, cdp::RESUME];
    assert_eq!(names(&sent), [&searches[..], &compiled].concat());

    report_plain(&mut scripted, "8");
    let sent = pause_at(&mut scripted, COMPILED);
    let expected = [
        cdp::SEARCH_SCRIPT,
        cdp::SCRIPT_SOURCE,
        cdp::POSSIBLE_BREAKPOINTS,
        cdp::POSSIBLE_BREAKPOINTS,
        cdp::POSSIBLE_BREAKPOINTS,
        cdp::POSSIBLE_BREAKPOINTS,
        cdp::SET_BREAKPOINT_AT,
        cdp::REMOVE_BREAKPOINT,
        cdp::RESUME,
    ];
    assert_eq!(names(&sent), expected);
    let place = json!({ "scriptId": "8", "lineNumber": 1, "columnNumber": 20 });
    assert_eq!(sent[6].params["location"], place, "not in the template");
    assert_eq!(sent[7].params["breakpointId"], COMPILED);
    assert_eq!(names(&pause_at(&mut scripted, ES_MODULE)), [cdp::RESUME]);
}

#[test]
fn v8_s_own_pause_waits_for_a_text_with_the_function() {
    let mut scripted = connected_with_function();
    let sent = pause_at(&mut scripted, VM_SCRIPT);
    assert_eq!(names(&sent), [cdp::SET_INSTRUMENTATION, cdp::RESUME]);
    assert_eq!(sent[0].params["instrumentation"], cdp::SCRIPT_RUNS);

    report_plain(&mut scripted, "8");
    event(
        &mut scripted,
        cdp::PAUSED,
        paused(cdp::INSTRUMENTATION, &[], 0),
    );
    let sent = names(&settle(&mut scripted)).join(" ");
    let ending = format!("{} {}", cdp::SET_BREAKPOINT_AT, cdp::RESUME);
    assert!(sent.ends_with(&ending), "{sent}");
}

#[test]
fn a_stopped_program_goes_on_once_a_new_function_breakpoint_is_set() {
    let mut scripted = connected_with_line("app.scripted");
    report_plain(&mut scripted, "8");
    report(&mut scripted, "file:///srv/app.js");
    settle(&mut scripted);
    scripted.harness.start_continue();
    pause_in(&mut scripted, &["b:7:0:0"], &[5]);
    assert_eq!(scripted.stops().len(), 1, "the breakpoint stops");

    add_function(&mut scripted);
    begin_step(&mut scripted, StepKind::OverSource);
    let sent = settle(&mut scripted);
    let sent = names(&sent);
    assert_eq!(sent.last(), Some(&cdp::STEP_OVER), "{sent:?}");
    let placed = sent
        .iter()
        .rposition(|&name| name == cdp::SET_BREAKPOINT_AT);
    let found = sent.iter().position(|&name| name == cdp::SCRIPT_SOURCE);
    assert!(found.is_some() && found < placed, "{sent:?}");
}
