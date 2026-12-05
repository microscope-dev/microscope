use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Profile, Stopped, fixture, line_of, source};

fn stopped_at(dap: &mut Dap, program: &str, path: &str, marker: &str) -> Stopped {
    let path = source(path);
    let started = dap.launch(
        Profile::VsCode,
        &fixture(program),
        json!({}),
        &Configuration {
            sources: vec![(path.clone(), vec![line_of(&path, marker)])],
            ..Configuration::default()
        },
    );
    dap.stopped(started.mark)
}

fn frames(dap: &mut Dap, thread: i64) -> Vec<Value> {
    dap.request("stackTrace", json!({"threadId": thread}))["stackFrames"]
        .as_array()
        .expect("frames")
        .clone()
}

fn scopes(dap: &mut Dap, frame: &Value) -> BTreeMap<String, Value> {
    dap.request("scopes", json!({"frameId": frame["id"]}))["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .map(|scope| {
            (
                scope["name"].as_str().expect("name").to_owned(),
                scope.clone(),
            )
        })
        .collect()
}

fn variables(dap: &mut Dap, reference: &Value) -> Vec<Value> {
    dap.request("variables", json!({"variablesReference": reference}))["variables"]
        .as_array()
        .expect("variables")
        .clone()
}

fn named<'a>(variables: &'a [Value], name: &str) -> &'a Value {
    variables
        .iter()
        .find(|variable| variable["name"] == name)
        .unwrap_or_else(|| panic!("no variable {name} in {variables:?}"))
}

fn values(variables: &[Value]) -> Vec<(String, String)> {
    variables
        .iter()
        .map(|variable| {
            (
                variable["name"].as_str().expect("name").to_owned(),
                variable["value"].as_str().expect("value").to_owned(),
            )
        })
        .collect()
}

#[test]
fn a_stop_shows_its_variables_expressions_and_formats() {
    let mut dap = Dap::start("variables");
    let stop = stopped_at(
        &mut dap,
        "variables-gcc-o0",
        "c/variables.c",
        "return **pointer_pointer",
    );
    variables_show_values_and_types_and_expand_aggregates(&mut dap, &stop);
    pointers_expand_to_what_they_point_to_or_say_why_not(&mut dap, &stop);
    caller_frames_registers_and_hexadecimal_values(&mut dap, &stop);
    expressions_evaluate_for_watches_hovers_ranges_and_without_a_frame(&mut dap, &stop);
    hexadecimal_is_a_session_default_each_request_may_override(&mut dap, &stop);
    function_pointers_link_to_the_function_they_point_to(&mut dap, &stop);
    dap.finish();
}

fn variables_show_values_and_types_and_expand_aggregates(dap: &mut Dap, stop: &Stopped) {
    let frame = frames(dap, stop.thread)[0].clone();
    assert_eq!(frame["name"], "pointer_target");
    let scopes = scopes(dap, &frame);
    assert_eq!(scopes["Arguments"]["presentationHint"], "arguments");
    assert_eq!(scopes["Locals"]["presentationHint"], "locals");
    assert_eq!(scopes["Registers"]["expensive"], true);

    let arguments = variables(dap, &scopes["Arguments"]["variablesReference"]);
    assert_eq!(
        values(&arguments)[0],
        ("parameter".to_owned(), "40".to_owned())
    );
    let parameter = named(&arguments, "parameter");
    assert_eq!(
        (&parameter["type"], &parameter["evaluateName"]),
        (&json!("int"), &json!("parameter"))
    );
    assert_eq!(parameter["variablesReference"], 0);

    let pointer = named(&arguments, "pointer_parameter");
    assert_eq!(pointer["type"], "int *");
    assert_eq!(
        values(&variables(dap, &pointer["variablesReference"])),
        [("*pointer_parameter".to_owned(), "42".to_owned())]
    );

    let locals = variables(dap, &scopes["Locals"]["variablesReference"]);

    let pair = named(&locals, "pair");
    assert_eq!(
        (&pair["value"], &pair["namedVariables"]),
        (&json!("{<2 fields>}"), &json!(2))
    );
    let fields = variables(dap, &pair["variablesReference"]);
    assert_eq!(
        values(&fields),
        [
            ("first".to_owned(), "20".to_owned()),
            ("second".to_owned(), "22".to_owned())
        ]
    );
    assert_eq!(fields[1]["evaluateName"], "pair.second");
    let array = named(&locals, "array");
    assert_eq!(
        (&array["value"], &array["indexedVariables"]),
        (&json!("[<2 elements>]"), &json!(2))
    );
    let elements = variables(dap, &array["variablesReference"]);
    assert_eq!(
        values(&elements),
        [
            ("[0]".to_owned(), "20".to_owned()),
            ("[1]".to_owned(), "22".to_owned())
        ]
    );
    assert_eq!(elements[1]["evaluateName"], "array[1]");
    for child in fields.iter().chain(&elements) {
        assert_evaluates(dap, &frame, child);
    }

    let mut filtered = |reference: &Value, filter: &str| {
        dap.request(
            "variables",
            json!({"variablesReference": reference, "filter": filter}),
        )["variables"]
            .as_array()
            .expect("variables")
            .len()
    };

    assert_eq!(filtered(&array["variablesReference"], "indexed"), 2);
    assert_eq!(filtered(&array["variablesReference"], "named"), 0);
    assert_eq!(filtered(&pair["variablesReference"], "named"), 2);
    assert_eq!(filtered(&pair["variablesReference"], "indexed"), 0);
    assert_eq!(
        filtered(&scopes["Locals"]["variablesReference"], "indexed"),
        0
    );
}

fn pointers_expand_to_what_they_point_to_or_say_why_not(dap: &mut Dap, stop: &Stopped) {
    let frame = frames(dap, stop.thread)[0].clone();
    let reference = scopes(dap, &frame)["Locals"]["variablesReference"].clone();
    let locals = variables(dap, &reference);

    let structure = named(&locals, "structure_pointer");
    let members = variables(dap, &structure["variablesReference"]);
    assert_eq!(
        values(&members),
        [
            ("first".to_owned(), "20".to_owned()),
            ("second".to_owned(), "22".to_owned())
        ]
    );
    assert_eq!(members[0]["evaluateName"], "(*structure_pointer).first");

    let mut node = named(&locals, "recursive_pointer").clone();
    for expected in ["40", "41", "42"] {
        let fields = variables(dap, &node["variablesReference"]);
        assert_eq!(named(&fields, "value")["value"], expected);
        node = named(&fields, "next").clone();
    }

    assert_eq!(
        node["variablesReference"], 0,
        "the last node's next is null"
    );

    let null = named(&locals, "null_pointer");
    assert_eq!(
        (&null["value"], &null["variablesReference"]),
        (&json!("0x0000000000000000"), &json!(0))
    );
    let invalid = named(&locals, "invalid_pointer");
    let target = variables(dap, &invalid["variablesReference"]);
    assert_eq!(target[0]["name"], "*invalid_pointer");
    assert!(
        target[0]["value"]
            .as_str()
            .is_some_and(|value| value.starts_with("<unavailable")),
        "{target:?}"
    );

    for child in &members {
        assert_evaluates(dap, &frame, child);
    }
}

fn assert_evaluates(dap: &mut Dap, frame: &Value, variable: &Value) {
    let result = dap.request(
        "evaluate",
        json!({"expression": variable["evaluateName"], "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(result["result"], variable["value"], "{variable}");
}

fn caller_frames_registers_and_hexadecimal_values(dap: &mut Dap, stop: &Stopped) {
    let frames = frames(dap, stop.thread);
    assert_eq!(frames[1]["name"], "main");
    let caller = scopes(dap, &frames[1]);
    assert!(!caller.contains_key("Arguments"), "main takes no arguments");
    let locals = variables(dap, &caller["Locals"]["variablesReference"]);
    for (name, value, type_name) in [
        ("boolean", "true", "_Bool"),
        ("character", "65 'A'", "char"),
        ("signed_int", "-1234567", "int"),
        ("single", "1.25", "float"),
        ("extended", "3.125", "long double"),
    ] {
        let variable = named(&locals, name);
        assert_eq!(
            (&variable["value"], &variable["type"]),
            (&json!(value), &json!(type_name)),
            "{name}"
        );
    }

    let innermost = scopes(dap, &frames[0]);
    let registers = variables(dap, &innermost["Registers"]["variablesReference"]);
    let rip = named(&registers, "rip")["value"]
        .as_str()
        .expect("rip")
        .to_owned();
    let pointer = frames[0]["instructionPointerReference"]
        .as_str()
        .expect("pointer")
        .to_owned();
    let number = |text: &str| u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("hex");
    assert_eq!(number(&rip), number(&pointer));

    let row = named(&registers, "rip");
    assert_eq!(row["evaluateName"], "$rip");
    assert_eq!(row["presentationHint"]["attributes"], json!([]));
    let watched = dap.request(
        "evaluate",
        json!({"expression": "$rip", "frameId": frames[0]["id"], "context": "watch", "format": {"hex": true}}),
    );
    assert_eq!(
        number(watched["result"].as_str().expect("result")),
        number(&rip)
    );

    let caller_registers = variables(dap, &caller["Registers"]["variablesReference"]);
    assert_eq!(named(&caller_registers, "rax")["value"], "<not saved>");

    let reference = innermost["Arguments"]["variablesReference"].clone();
    let arguments = dap.request(
        "variables",
        json!({"variablesReference": reference, "format": {"hex": true}}),
    );
    assert_eq!(arguments["variables"][0]["value"], "0x28");
}

#[test]
fn large_arrays_are_read_in_the_pages_clients_ask_for() {
    let mut dap = Dap::start("paging");
    let stop = stopped_at(
        &mut dap,
        "records-c-gcc-o0",
        "c/records.c",
        "volatile int marker",
    );
    let frames = frames(&mut dap, stop.thread);
    let caller = scopes(&mut dap, &frames[1]);
    let locals = variables(&mut dap, &caller["Locals"]["variablesReference"]);
    let large = variables(&mut dap, &named(&locals, "large")["variablesReference"]);
    let padding = named(&large, "padding");
    assert_eq!(padding["indexedVariables"], 2048);

    let page = dap.request(
        "variables",
        json!({"variablesReference": padding["variablesReference"], "filter": "indexed", "start": 1000, "count": 100}),
    )["variables"]
        .as_array()
        .expect("page")
        .clone();
    assert_eq!(page.len(), 100);
    assert_eq!(page[0]["name"], "[1000]");
    assert_eq!(page[99]["name"], "[1099]");
    assert_eq!(page[99]["evaluateName"], "large.padding[1099]");
    assert!(page.iter().all(|element| element["value"] == "0"));

    for (start, count, expected) in [
        (0, 1, 1),
        (7, 13, 13),
        (1999, 1, 1),
        (2040, 100, 8),
        (2000, 0, 48),
    ] {
        let window = dap.request(
            "variables",
            json!({"variablesReference": padding["variablesReference"], "filter": "indexed", "start": start, "count": count}),
        )["variables"]
            .as_array()
            .expect("window")
            .clone();
        let names = window
            .iter()
            .map(|element| element["name"].as_str().expect("name").to_owned())
            .collect::<Vec<_>>();
        let wanted = (start..start + expected)
            .map(|index| format!("[{index}]"))
            .collect::<Vec<_>>();
        assert_eq!(names, wanted, "start {start}, count {count}");
    }

    let past = dap.request(
        "variables",
        json!({"variablesReference": padding["variablesReference"], "start": 2048, "count": 10}),
    );
    assert_eq!(past["variables"], json!([]));
    dap.finish();
}

#[test]
fn optimized_out_values_explain_themselves_as_values() {
    let mut dap = Dap::start("optimized");
    let started = dap.launch(
        Profile::Neovim,
        &fixture("variables-gcc-o2"),
        json!({}),
        &Configuration {
            functions: vec!["pointer_target".to_owned()],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let reference = scopes(&mut dap, &frame)["Locals"]["variablesReference"].clone();
    let locals = variables(&mut dap, &reference);
    let unavailable = named(&locals, "pointer_pointer");
    assert_eq!(
        unavailable["value"],
        "<unavailable: the value is unavailable at the current instruction>"
    );
    assert_eq!(unavailable["variablesReference"], 0);

    let result = dap.request(
        "evaluate",
        json!({"expression": "*pointer_pointer", "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(result["result"], unavailable["value"]);
    assert_eq!(result["variablesReference"], 0);
    dap.finish();
}

fn expressions_evaluate_for_watches_hovers_ranges_and_without_a_frame(
    dap: &mut Dap,
    stop: &Stopped,
) {
    let frame = frames(dap, stop.thread)[0]["id"].clone();
    for context in ["watch", "hover", "clipboard", "variables"] {
        let result = dap.request(
            "evaluate",
            json!({"expression": "pair.second", "frameId": frame, "context": context}),
        );
        assert_eq!(
            (&result["result"], &result["type"]),
            (&json!("22"), &json!("int")),
            "{context}"
        );
    }

    for context in ["watch", "hover", "clipboard", "variables", "repl"] {
        let result = dap.request(
            "evaluate",
            json!({"expression": "pair.second * 2 + array[0]", "frameId": frame, "context": context}),
        );
        assert_eq!(
            (&result["result"], &result["type"]),
            (&json!("64"), &json!("integer")),
            "{context}"
        );
    }

    assert_eq!(
        dap.request(
            "evaluate",
            json!({"expression": "(char)(pair.second + 300)", "frameId": frame, "context": "hover"})
        )["type"],
        "char"
    );
    assert_eq!(
        dap.request_error(
            "evaluate",
            json!({"expression": "pair.second / 0", "frameId": frame, "context": "watch"})
        ),
        "division by zero"
    );

    assert_eq!(
        dap.request(
            "evaluate",
            json!({"expression": "*pointer", "context": "watch"})
        )["result"],
        "42"
    );

    let range = dap.request(
        "evaluate",
        json!({"expression": "array[0..2]", "frameId": frame, "context": "watch"}),
    );
    assert_eq!(
        (&range["result"], &range["indexedVariables"]),
        (&json!("[<2 elements>]"), &json!(2))
    );
    assert_eq!(
        values(&variables(dap, &range["variablesReference"])),
        [
            ("[0]".to_owned(), "20".to_owned()),
            ("[1]".to_owned(), "22".to_owned())
        ]
    );
    assert_eq!(
        dap.request_error(
            "evaluate",
            json!({"expression": "pair.", "frameId": frame, "context": "watch"})
        ),
        "expected a member name, found the end of the expression"
    );

    let unknown = dap.request_error(
        "evaluate",
        json!({"expression": "nonexistent", "frameId": frame, "context": "hover"}),
    );
    assert!(unknown.contains("nonexistent"), "{unknown}");
}

#[test]
fn references_from_an_earlier_stop_are_refused_after_resuming() {
    let mut dap = Dap::start("stale references");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("variables-gcc-o0"),
        json!({}),
        &Configuration {
            functions: vec!["pointer_target".to_owned()],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let locals = scopes(&mut dap, &frame)["Locals"]["variablesReference"].clone();
    let pair = named(&variables(&mut dap, &locals), "pair")["variablesReference"].clone();
    let resumed = dap.send("continue", json!({"threadId": stop.thread}));
    dap.success(resumed);

    let again = dap.stopped(resumed.mark);
    let new_frame = frames(&mut dap, again.thread)[0].clone();
    assert_ne!(new_frame["id"], frame["id"], "references are never reused");
    let stale = |kind: &str, id: &Value| {
        format!("{kind} reference {id} is stale: it belongs to an earlier stop, or never existed")
    };

    assert_eq!(
        dap.request_error("scopes", json!({"frameId": frame["id"]})),
        stale("frame", &frame["id"])
    );
    assert_eq!(
        dap.request_error("variables", json!({"variablesReference": locals})),
        stale("variables", &locals)
    );
    assert_eq!(
        dap.request_error("variables", json!({"variablesReference": pair})),
        stale("variables", &pair)
    );
    assert_eq!(
        dap.request_error(
            "evaluate",
            json!({"expression": "pair", "frameId": frame["id"]})
        ),
        stale("frame", &frame["id"])
    );

    let resumed = dap.send("continue", json!({"threadId": again.thread}));
    dap.success(resumed);
    dap.event(resumed.mark, "terminated", |_| true);
    assert_eq!(
        dap.request_error("variables", json!({"variablesReference": pair})),
        "the program is not running"
    );
    dap.finish();
}

#[test]
fn strings_show_their_text_and_still_expand() {
    let mut dap = Dap::start("strings");
    let stop = stopped_at(
        &mut dap,
        "strings-c-gcc-o0",
        "c/strings.c",
        "strings stop here",
    );
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let arguments = variables(&mut dap, &scopes["Arguments"]["variablesReference"]);
    let greeting = named(&arguments, "greeting");
    let value = greeting["value"].as_str().expect("value");
    assert!(
        value.starts_with("0x") && value.ends_with(r#" "hello, world""#),
        "{value}"
    );

    let pointee = variables(&mut dap, &greeting["variablesReference"]);
    assert_eq!(
        values(&pointee),
        [("*greeting".to_owned(), "104".to_owned())]
    );
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    let buffer = named(&locals, "buffer");
    assert_eq!(
        (&buffer["value"], &buffer["indexedVariables"]),
        (&json!(r#""abc""#), &json!(16))
    );
    let evaluated = dap.request(
        "evaluate",
        json!({"expression": "edge", "frameId": frame["id"], "context": "hover"}),
    );
    assert!(
        evaluated["result"]
            .as_str()
            .is_some_and(|result| result.contains(r#""eeeee"... <unreadable at 0x"#))
    );
    dap.finish();
}

#[test]
fn rows_lead_to_their_declarations_and_statics_past_a_shadowing_local() {
    let path = source("c/command-names.c");
    let mut dap = Dap::start("declarations and statics");
    let stop = stopped_at(
        &mut dap,
        "command-names",
        "c/command-names.c",
        "volatile int sink",
    );
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let mut rows = variables(&mut dap, &scopes["Arguments"]["variablesReference"]);
    rows.extend(variables(&mut dap, &scopes["Locals"]["variablesReference"]));
    rows.extend(variables(
        &mut dap,
        &scopes["Statics"]["variablesReference"],
    ));

    for (name, marker) in [
        ("n", "static int names(int n)"),
        ("x", "int x = n * 2"),
        ("where", "struct point *where"),
        ("counter", "static int counter"),
    ] {
        let row = named(&rows, name);
        let location = dap.request(
            "locations",
            json!({"locationReference": row["declarationLocationReference"]}),
        );
        assert_eq!(location["source"]["path"], json!(path), "{name}");
        assert_eq!(location["line"], line_of(&path, marker), "{name}");
    }

    let origin = named(&rows, "origin")["variablesReference"].clone();
    let members = variables(&mut dap, &origin);
    assert!(members[0].get("declarationLocationReference").is_none());

    let statics = variables(&mut dap, &scopes["Statics"]["variablesReference"]);
    let row = named(&statics, "shadowed");
    assert_eq!(row["value"], "7");
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    assert_eq!(named(&locals, "shadowed")["value"], "-1");

    let evaluate_name = row["evaluateName"].clone();
    let watched = dap.request(
        "evaluate",
        json!({"expression": evaluate_name, "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(watched["result"], "7", "{evaluate_name}");
    let changed = dap.request(
        "setVariable",
        json!({"variablesReference": scopes["Statics"]["variablesReference"], "name": "shadowed", "value": "8"}),
    );
    assert_eq!(changed["value"], "8");
    let statics = variables(&mut dap, &scopes["Statics"]["variablesReference"]);
    assert_eq!(named(&statics, "shadowed")["value"], "8");
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    assert_eq!(named(&locals, "shadowed")["value"], "-1");
    let info = dap.request(
        "dataBreakpointInfo",
        json!({"variablesReference": scopes["Statics"]["variablesReference"], "name": "shadowed", "frameId": frame["id"]}),
    );
    assert!(
        info["description"]
            .as_str()
            .is_some_and(|text| !text.contains("until its function returns")),
        "{info}"
    );
    dap.finish();
}

#[test]
fn statics_that_files_share_a_name_with_evaluate_to_their_own_files_value() {
    let mut dap = Dap::start("statics of two files");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("globals-c-gcc-o0"),
        json!({}),
        &Configuration {
            functions: vec![
                "inspect_globals".to_owned(),
                "file_one_value".to_owned(),
                "file_two_value".to_owned(),
            ],
            ..Configuration::default()
        },
    );
    let mut mark = started.mark;

    for (variable, value) in [
        ("external_value", "101"),
        ("duplicate", "201"),
        ("duplicate", "202"),
    ] {
        let stop = dap.stopped(mark);
        let frame = frames(&mut dap, stop.thread)[0].clone();
        let scopes = scopes(&mut dap, &frame);
        let statics = variables(&mut dap, &scopes["Statics"]["variablesReference"]);
        let row = named(&statics, variable);
        assert_eq!(row["value"], value);
        let watched = dap.request(
            "evaluate",
            json!({"expression": row["evaluateName"], "frameId": frame["id"], "context": "watch"}),
        );
        assert_eq!(watched["result"], value, "{}", row["evaluateName"]);
        let resumed = dap.send("continue", json!({"threadId": stop.thread}));
        dap.success(resumed);
        mark = resumed.mark;
    }

    dap.event(mark, "exited", |_| true);
    dap.finish();
}

fn function_pointers_link_to_the_function_they_point_to(dap: &mut Dap, stop: &Stopped) {
    let frame = frames(dap, stop.thread)[0].clone();
    let scopes = scopes(dap, &frame);
    let locals = variables(dap, &scopes["Locals"]["variablesReference"]);
    let function = named(&locals, "function_pointer");
    assert_eq!(function["type"], json!("int (*)(int)"), "{function}");
    assert!(
        function["value"]
            .as_str()
            .is_some_and(|value| value.ends_with(" <pointer_identity>")),
        "{function}"
    );
    let reference = function["valueLocationReference"].clone();
    assert!(reference.as_i64().is_some_and(|id| id > 0), "{function}");
    let location = dap.request("locations", json!({"locationReference": reference}));
    let path = source("c/variables.c");
    assert_eq!(location["source"]["path"], json!(path));
    assert_eq!(
        location["line"],
        line_of(&path, "static int pointer_identity(int value)")
    );

    let evaluated = dap.request(
        "evaluate",
        json!({"expression": "function_pointer", "frameId": frame["id"], "context": "watch"}),
    );
    let again = dap.request(
        "locations",
        json!({"locationReference": evaluated["valueLocationReference"]}),
    );
    assert_eq!(again, location);
    for name in ["pointer", "null_pointer", "invalid_pointer", "void_pointer"] {
        assert!(
            named(&locals, name).get("valueLocationReference").is_none(),
            "{name}"
        );
    }

    let message = dap.request_error("locations", json!({"locationReference": 999_999}));
    assert!(message.contains("stale"), "{message}");

    let resumed = dap.send("next", json!({"threadId": stop.thread}));
    dap.success(resumed);
    dap.stopped(resumed.mark);
    let message = dap.request_error("locations", json!({"locationReference": reference}));
    assert!(message.contains("stale"), "{message}");
}

fn hexadecimal_is_a_session_default_each_request_may_override(dap: &mut Dap, stop: &Stopped) {
    let frame = frames(dap, stop.thread)[0].clone();
    let parameters = |dap: &mut Dap, hex: bool| {
        dap.request(
            "stackTrace",
            json!({"threadId": stop.thread, "levels": 1, "format": {"parameters": true, "hex": hex}}),
        )["stackFrames"][0]["name"]
            .clone()
    };

    let starts = |name: Value, prefix: &str| {
        assert!(
            name.as_str().is_some_and(|name| name.starts_with(prefix)),
            "{name} does not start with {prefix}"
        );
    };

    starts(
        parameters(dap, true),
        "pointer_target(parameter = 0x28, pointer_parameter = 0x",
    );

    let scopes = scopes(dap, &frame);
    let arguments = scopes["Arguments"]["variablesReference"].clone();
    let parameter = |dap: &mut Dap, format: Value| {
        let mut arguments = json!({"variablesReference": arguments});
        if !format.is_null() {
            arguments["format"] = format;
        }

        dap.request("variables", arguments)["variables"][0]["value"].clone()
    };

    let watched = |dap: &mut Dap| {
        dap.request(
            "evaluate",
            json!({"expression": "parameter + 1", "frameId": frame["id"], "context": "watch"}),
        )["result"]
            .clone()
    };

    assert_eq!(parameter(dap, Value::Null), "40");

    let mark = dap.mark();
    assert_eq!(
        dap.request("microscope/setValueFormat", json!({"hex": true})),
        json!({})
    );
    assert_eq!(
        dap.event(mark, "invalidated", |_| true),
        json!({"areas": ["variables"]})
    );
    assert_eq!(parameter(dap, Value::Null), "0x28");
    assert_eq!(watched(dap), "0x29");
    assert_eq!(parameter(dap, json!({"hex": false})), "40");
    starts(
        parameters(dap, false),
        "pointer_target(parameter = 40, pointer_parameter = 0x",
    );

    let mark = dap.mark();
    dap.request("microscope/setValueFormat", json!({"hex": true}));
    dap.request("threads", Value::Null);
    assert!(dap.events(mark, "invalidated").is_empty());
    dap.request("microscope/setValueFormat", json!({"hex": false}));
    assert_eq!(parameter(dap, Value::Null), "40");
    assert!(
        dap.request_error("microscope/setValueFormat", json!({"hex": "yes"}))
            .contains("hex")
    );
}

#[test]
fn a_variable_an_inner_block_hides_cannot_be_named() {
    let mut dap = Dap::start("hidden variables");
    let stop = stopped_at(
        &mut dap,
        "variables-gcc-o0",
        "c/variables.c",
        "shadowed += 1;",
    );
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    let rows = locals
        .iter()
        .filter(|row| row["name"] == "shadowed")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2, "{locals:?}");
    let (hidden, visible) = if rows[0]["value"] == "100" {
        (rows[0], rows[1])
    } else {
        (rows[1], rows[0])
    };

    assert_eq!(
        (&hidden["value"], &visible["value"]),
        (&json!("100"), &json!("200"))
    );

    assert_eq!(visible["evaluateName"], "shadowed");
    assert!(hidden.get("evaluateName").is_none(), "{hidden}");
    assert!(
        hidden["presentationHint"]["attributes"]
            .as_array()
            .is_some_and(|attributes| attributes.contains(&json!("readOnly"))),
        "{hidden}"
    );
    let changed = dap.request(
        "setVariable",
        json!({"variablesReference": scopes["Locals"]["variablesReference"], "name": "shadowed", "value": "7"}),
    );
    assert_eq!(changed["value"], "7");
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    let mut values = locals
        .iter()
        .filter(|row| row["name"] == "shadowed")
        .map(|row| row["value"].as_str().expect("value").to_owned())
        .collect::<Vec<_>>();
    values.sort();
    assert_eq!(values, ["100", "7"]);
    dap.finish();
}

#[test]
fn views_present_containers_with_paged_elements_and_raw_one_step_away() {
    let mut dap = Dap::start("views");
    let stop = stopped_at(
        &mut dap,
        "containers-rust-o0",
        "rust/containers.rs",
        "barrier(std::ptr",
    );
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);

    let text = named(&locals, "text");
    assert_eq!(text["value"], r#""hello, world""#);
    assert!(
        text["presentationHint"]["attributes"]
            .as_array()
            .is_some_and(|attributes| attributes.contains(&json!("rawString"))),
        "{text}"
    );

    let many = named(&locals, "many");
    assert_eq!(
        many["value"],
        "len=300 [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, …]"
    );
    assert_eq!(
        (&many["indexedVariables"], &many["namedVariables"]),
        (&json!(300), &json!(2))
    );
    let page = |dap: &mut Dap, filter: &str, start: u64, count: u64| {
        dap.request(
            "variables",
            json!({
                "variablesReference": many["variablesReference"],
                "filter": filter,
                "start": start,
                "count": count,
            }),
        )["variables"]
            .as_array()
            .expect("variables")
            .clone()
    };

    let indexed = page(&mut dap, "indexed", 100, 50);
    assert_eq!(indexed.len(), 50);
    for (offset, row) in indexed.iter().enumerate() {
        let index = 100 + offset;
        assert_eq!(
            (&row["name"], &row["value"], &row["evaluateName"]),
            (
                &json!(format!("[{index}]")),
                &json!(index.to_string()),
                &json!(format!("many[{index}]"))
            ),
        );
    }

    let named_rows = page(&mut dap, "named", 0, 10);
    assert_eq!(
        values(&named_rows),
        [
            ("capacity".to_owned(), "300".to_owned()),
            ("[raw]".to_owned(), "{<2 fields>}".to_owned()),
        ]
    );
    let raw = variables(&mut dap, &named_rows[1]["variablesReference"]);
    assert_eq!(
        raw.iter()
            .map(|row| row["name"].clone())
            .collect::<Vec<_>>(),
        [json!("buf"), json!("len")]
    );

    let ints = named(&locals, "ints");
    let elements = variables(&mut dap, &ints["variablesReference"]);
    assert_eq!(
        values(&elements[..3]),
        [
            ("[0]".to_owned(), "1".to_owned()),
            ("[1]".to_owned(), "2".to_owned()),
            ("[2]".to_owned(), "3".to_owned()),
        ]
    );
    let changed = dap.request(
        "setVariable",
        json!({"variablesReference": ints["variablesReference"], "name": "[1]", "value": "20"}),
    );
    assert_eq!(changed["value"], "20");
    let evaluated = dap.request(
        "evaluate",
        json!({"expression": "ints", "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(
        (&evaluated["result"], &evaluated["indexedVariables"]),
        (&json!("len=3 [1, 20, 3]"), &json!(3))
    );
    dap.finish();
}

#[test]
fn views_present_maps_as_entries_named_by_their_keys() {
    let mut dap = Dap::start("maps");
    let stop = stopped_at(
        &mut dap,
        "containers-cpp-gcc-o0",
        "cpp/containers.cpp",
        "barrier(&text)",
    );
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);

    let ordered = named(&locals, "ordered");
    assert_eq!(ordered["value"], "len=3 {1: 10, 2: 20, 3: 30}");
    assert_eq!(
        (&ordered["indexedVariables"], &ordered["namedVariables"]),
        (&json!(3), &json!(1))
    );
    let entries = dap.request(
        "variables",
        json!({"variablesReference": ordered["variablesReference"], "filter": "indexed", "start": 0, "count": 3}),
    )["variables"]
        .as_array()
        .expect("variables")
        .clone();
    assert_eq!(
        values(&entries),
        [
            ("1".to_owned(), "10".to_owned()),
            ("2".to_owned(), "20".to_owned()),
            ("3".to_owned(), "30".to_owned()),
        ]
    );
    let place = entries[1]["evaluateName"]
        .as_str()
        .expect("an evaluateName");
    assert!(place.starts_with("*(int*)"), "{place}");
    let again = dap.request(
        "evaluate",
        json!({"expression": place, "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(again["result"], "20");
    let changed = dap.request(
        "setVariable",
        json!({"variablesReference": ordered["variablesReference"], "name": "2", "value": "25"}),
    );
    assert_eq!(changed["value"], "25");
    let evaluated = dap.request(
        "evaluate",
        json!({"expression": "ordered", "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(evaluated["result"], "len=3 {1: 10, 2: 25, 3: 30}");

    let linked = named(&locals, "linked");
    let elements = variables(&mut dap, &linked["variablesReference"]);
    assert_eq!(
        (&elements[2]["name"], &elements[2]["evaluateName"]),
        (&json!("[2]"), &json!("linked[2]"))
    );
    let third = dap.request(
        "evaluate",
        json!({"expression": "linked[2] + len(linked)", "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(third["result"], "6");
    dap.finish();
}

#[test]
fn launch_view_files_present_values_and_report_their_errors() {
    let directory = crate::support::ScratchDir::new("dap-view-files");
    let views = directory.path().join("launch.views");
    std::fs::write(
        &views,
        "microscope-views 1\nview c point {\n    show empty(\"from the launch\")\n}\nview c intvec {\n    show nothing\n}\n",
    )
    .expect("write the launch's views");

    let mut dap = Dap::start("view files");
    let path = source("c/embedded-views/main.c");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("embedded-views"),
        json!({"viewFiles": [views], "cwd": directory.path()}),
        &Configuration {
            sources: vec![(path.clone(), vec![line_of(&path, "barrier(&numbers)")])],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes["Locals"]["variablesReference"]);
    assert_eq!(named(&locals, "here")["value"], "from the launch");

    assert_eq!(named(&locals, "numbers")["value"], "len=3 [1, 2, 3]");
    let said = dap
        .events(started.mark, "output")
        .iter()
        .filter_map(|event| event["output"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(
        said.iter()
            .any(|output| output.contains("launch.views:6:10: expected a shape")),
        "{said:?}"
    );

    dap.finish();
}

#[test]
fn chess_views_format_moves_squares_pieces_and_castling_and_still_draw_board() {
    let mut dap = Dap::start("chess views");
    let path = source("rust/chess/main.rs");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("chess"),
        json!({}),
        &Configuration {
            sources: vec![(path.clone(), vec![line_of(&path, "println!")])],
            ..Configuration::default()
        },
    );

    // Hit 1: e2e4
    let stop = dap.stopped(started.mark);
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes_map = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes_map["Locals"]["variablesReference"]);

    let mv = named(&locals, "mv");
    assert_eq!(mv["value"], "e2 -> e4");
    let mv_children = variables(&mut dap, &mv["variablesReference"]);
    let from = named(&mv_children, "from");
    let to = named(&mv_children, "to");
    assert_eq!(from["value"], "e2");
    assert_eq!(to["value"], "e4");
    let from_children = variables(&mut dap, &from["variablesReference"]);
    assert_eq!(named(&from_children, "file")["value"], "'e'");
    assert_eq!(named(&from_children, "rank")["value"], "2");

    let board = named(&locals, "board");
    let board_children = variables(&mut dap, &board["variablesReference"]);
    assert_eq!(named(&board_children, "en_passant")["value"], "Some(e3)");
    let castling = named(&board_children, "castling");
    assert_eq!(castling["value"], "KQkq");
    let castling_children = variables(&mut dap, &castling["variablesReference"]);
    assert_eq!(named(&castling_children, "white_kingside")["value"], "true");
    assert_eq!(
        named(&castling_children, "black_queenside")["value"],
        "true"
    );

    let mailbox = variables(
        &mut dap,
        &named(&board_children, "mailbox")["variablesReference"],
    );
    assert_eq!(named(&mailbox, "[0]")["value"], "Some(White Rook)");

    let drawn = dap.request(
        "microscope/draw",
        json!({"frameId": frame["id"], "expression": "board", "renderer": "chess-board"}),
    );
    let squares = drawn["inputs"]
        .as_array()
        .expect("inputs")
        .iter()
        .find(|input| input["name"] == "squares")
        .expect("squares input")["value"]["items"]
        .as_array()
        .expect("64 squares");
    assert_eq!(squares.len(), 64);
    assert_eq!(squares[0]["variant"], "Some");
    assert_eq!(
        squares[0]["value"]["members"],
        json!([
            ["color", {"name": "White", "t": "enum", "value": {"i": 0, "t": "int"}}],
            ["kind", {"name": "Rook", "t": "enum", "value": {"i": 3, "t": "int"}}],
        ])
    );

    // Continue to hit 7: b5c6 (captures Black Knight)
    let mut stop = stop;
    for _ in 0..6 {
        let mark = dap.mark();
        dap.request("continue", json!({"threadId": stop.thread}));
        stop = dap.stopped(mark);
    }
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes_map = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes_map["Locals"]["variablesReference"]);
    assert_eq!(named(&locals, "mv")["value"], "b5 -> c6");
    assert_eq!(named(&locals, "captured")["value"], "Some(Black Knight)");

    // Continue to hit 9: e1g1 (White castles, losing KQ rights)
    for _ in 0..2 {
        let mark = dap.mark();
        dap.request("continue", json!({"threadId": stop.thread}));
        stop = dap.stopped(mark);
    }
    let frame = frames(&mut dap, stop.thread)[0].clone();
    let scopes_map = scopes(&mut dap, &frame);
    let locals = variables(&mut dap, &scopes_map["Locals"]["variablesReference"]);
    let board_children = variables(&mut dap, &named(&locals, "board")["variablesReference"]);
    let castling = named(&board_children, "castling");
    assert_eq!(castling["value"], "kq");
    let castling_children = variables(&mut dap, &castling["variablesReference"]);
    assert_eq!(
        named(&castling_children, "white_kingside")["value"],
        "false"
    );
    assert_eq!(named(&castling_children, "black_kingside")["value"], "true");

    dap.finish();
}
