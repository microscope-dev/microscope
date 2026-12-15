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
    expressions_evaluate_for_watches_hovers_ranges_and_without_a_frame(&mut dap, &stop);
    hexadecimal_is_a_session_default_each_request_may_override(&mut dap, &stop);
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

fn assert_evaluates(dap: &mut Dap, frame: &Value, variable: &Value) {
    let result = dap.request(
        "evaluate",
        json!({"expression": variable["evaluateName"], "frameId": frame["id"], "context": "watch"}),
    );
    assert_eq!(result["result"], variable["value"], "{variable}");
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
