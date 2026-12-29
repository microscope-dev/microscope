use serde_json::{Value, json};

use crate::dap::{Configuration, Dap, Profile, fixture, line_of, source};

#[test]
fn modules_and_sources_describe_the_loaded_program() {
    let mut dap = Dap::start("modules");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("basic"),
        json!({"stopOnEntry": true}),
        &Configuration::default(),
    );

    dap.event(started.mark, "progressStart", |body| {
        body["title"]
            .as_str()
            .is_some_and(|title| title.starts_with("Loading "))
    });
    dap.event(started.mark, "progressEnd", |_| true);
    dap.stopped(started.mark);

    let program = dap.event(started.mark, "module", |body| {
        body["module"]["name"] == "basic"
    });
    assert_eq!(program["reason"], "new");
    let modules = dap.request("modules", json!({}));
    let names = modules["modules"]
        .as_array()
        .expect("modules")
        .iter()
        .map(|module| {
            (
                module["name"].as_str().expect("name").to_owned(),
                module["symbolStatus"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        names.contains(&("basic".to_owned(), json!("debug information loaded"))),
        "{names:?}"
    );
    assert!(
        names.iter().any(|(name, _)| {
            name.starts_with("ld-linux") || name.starts_with("libSystem") || name == "dyld"
        }),
        "{names:?}"
    );
    assert_eq!(modules["totalModules"], names.len());
    let page = dap.request("modules", json!({"startModule": 1, "moduleCount": 1}));
    assert_eq!(page["modules"].as_array().expect("page").len(), 1);
    assert_eq!(page["modules"][0], modules["modules"][1]);

    let sources = dap.request("loadedSources", Value::Null);
    assert!(
        sources["sources"]
            .as_array()
            .expect("sources")
            .iter()
            .any(|source| source["path"] == source_path("c/basic.c"))
    );

    let other = json!({"path": "/another-checkout/basic.c"});
    let hints = dap.request(
        "breakpointLocations",
        json!({"source":other, "line":1, "endLine":14}),
    );
    assert_eq!(hints["breakpoints"], json!([]));
    let response = dap.request(
        "setBreakpoints",
        json!({"source":other,"breakpoints":[{"line":10}]}),
    );
    assert_eq!(response["breakpoints"][0]["verified"], false);
    dap.finish();
}

fn source_path(path: &str) -> String {
    source(path).display().to_string()
}

#[test]
fn breakpoint_locations_list_the_lines_with_code() {
    let path = source("c/line-sliding.c");
    let mut dap = Dap::start("breakpoint locations");
    let started = dap.launch(
        Profile::Neovim,
        &fixture("line-sliding"),
        json!({"stopOnEntry": true}),
        &Configuration::default(),
    );
    dap.stopped(started.mark);
    let first = line_of(&path, "int first_function(int value)");
    let last = line_of(&path, "return doubled;");
    let locations = dap.request(
        "breakpointLocations",
        json!({"source": {"path": path}, "line": first, "endLine": last}),
    );
    let lines = locations["breakpoints"]
        .as_array()
        .expect("locations")
        .iter()
        .map(|location| location["line"].as_u64().expect("line"))
        .collect::<Vec<_>>();
    let comment = line_of(&path, "// a comment inside the function");
    assert!(
        lines.contains(&line_of(&path, "sliding_sink = doubled;")),
        "{lines:?}"
    );
    assert!(lines.contains(&last));
    assert!(
        !lines.contains(&comment),
        "comments have no code: {lines:?}"
    );

    let none = dap.request(
        "breakpointLocations",
        json!({"source": {"path": "/elsewhere/x.c"}, "line": 3}),
    );
    assert_eq!(none["breakpoints"], json!([]));
    dap.finish();
}

#[test]
fn stack_frames_show_the_parameters_line_and_module_a_client_asks_for() {
    let mut dap = Dap::start("frame format");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("variables-gcc-o0"),
        json!({}),
        &Configuration {
            functions: vec!["parameter_target".to_owned()],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let trace = dap.request(
        "stackTrace",
        json!({"threadId": stop.thread, "levels": 1, "format": {"parameters": true, "parameterTypes": true, "line": true, "module": true}}),
    );
    let line = trace["stackFrames"][0]["line"].clone();
    assert_eq!(
        trace["stackFrames"][0]["name"],
        format!("parameter_target(int parameter = 4) Line {line} [variables-gcc-o0]")
    );

    let plain = dap.request("stackTrace", json!({"threadId": stop.thread, "levels": 1}));
    assert_eq!(plain["stackFrames"][0]["name"], "parameter_target");
    dap.finish();
}

fn positions(base: u64) -> Vec<u64> {
    let path = source("c/basic.c");
    let line = line_of(&path, "return microscope_value;") - 1 + base;
    let before_first = i64::try_from(base).expect("a small base") - 1;
    let mut dap = Dap::start(format!("lines from {base}"));
    let mark = dap.mark();
    dap.request(
        "initialize",
        json!({"adapterID": "microscope", "linesStartAt1": base == 1, "columnsStartAt1": base == 1}),
    );
    dap.event(mark, "initialized", |_| true);
    let launch = dap.send("launch", json!({"program": fixture("basic")}));
    let set = dap.request(
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": [{"line": line}, {"line": before_first}]}),
    );
    assert_eq!(set["breakpoints"][1]["verified"], false, "{set}");
    assert_eq!(
        set["breakpoints"][1]["message"],
        format!("line {before_first} does not exist")
    );
    dap.request("configurationDone", Value::Null);
    dap.success(launch);
    let stop = dap.stopped(launch.mark);
    let frame =
        dap.request("stackTrace", json!({"threadId": stop.thread, "levels": 1}))["stackFrames"][0]
            .clone();
    let instructions = dap.request(
        "disassemble",
        json!({"memoryReference": frame["instructionPointerReference"], "instructionCount": 1}),
    )["instructions"][0]
        .clone();
    let lines = dap.request(
        "breakpointLocations",
        json!({"source": {"path": path}, "line": line}),
    )["breakpoints"][0]["line"]
        .clone();

    dap.finish();

    let number = |value: &Value| value.as_u64().unwrap_or_else(|| panic!("{value}"));

    vec![
        number(&set["breakpoints"][0]["line"]),
        number(&frame["line"]),
        number(&frame["column"]),
        number(&instructions["line"]),
        number(&instructions["column"]),
        number(&lines),
    ]
}

#[test]
fn clients_counting_lines_and_columns_from_zero_see_every_position_one_less() {
    let ones = positions(1);
    assert!(ones.iter().all(|position| *position > 0), "{ones:?}");
    let zeros = positions(0);
    assert_eq!(
        zeros,
        ones.iter().map(|position| position - 1).collect::<Vec<_>>()
    );
}

#[test]
fn completions_offer_commands_members_registers_and_names() {
    let path = source("c/command-names.c");
    let mut dap = Dap::start("expression completions");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("command-names"),
        json!({}),
        &Configuration {
            sources: vec![(path.clone(), vec![line_of(&path, "volatile int sink")])],
            ..Configuration::default()
        },
    );
    let stop = dap.stopped(started.mark);
    let frame =
        dap.request("stackTrace", json!({"threadId": stop.thread}))["stackFrames"][0]["id"].clone();
    let complete = |dap: &mut Dap, text: &str| {
        let body = dap.request(
            "completions",
            json!({"text": text, "column": text.chars().count() + 1, "frameId": frame}),
        );
        body["targets"]
            .as_array()
            .expect("targets")
            .iter()
            .map(|target| {
                (
                    target["label"].as_str().expect("label").to_owned(),
                    target["type"].as_str().expect("type").to_owned(),
                    target["start"].as_u64().expect("start"),
                    target["length"].as_u64().expect("length"),
                )
            })
            .collect::<Vec<_>>()
    };

    let labels = |targets: &[(String, String, u64, u64)]| {
        targets
            .iter()
            .map(|(label, ..)| label.clone())
            .collect::<Vec<_>>()
    };

    for text in ["origin.", "where->", "where.", "1 + origin.", "(*where)."] {
        let targets = complete(&mut dap, text);
        assert_eq!(labels(&targets), ["x", "y"], "{text}");
        let start = u64::try_from(text.chars().count()).expect("small") + 1;
        assert!(
            targets
                .iter()
                .all(|(_, kind, at, length)| kind == "field" && *at == start && *length == 0),
            "{text}: {targets:?}"
        );
    }

    assert_eq!(complete(&mut dap, "where->z"), []);
    assert_eq!(labels(&complete(&mut dap, "origin.y + where->x")), ["x"]);
    assert_eq!(complete(&mut dap, "x >"), []);
    assert_eq!(complete(&mut dap, "x."), []);
    assert_eq!(complete(&mut dap, "missing."), []);

    #[cfg(target_arch = "x86_64")]
    {
        let registers = labels(&complete(&mut dap, "$r"));
        for register in ["rax", "rip", "rsp"] {
            assert!(registers.contains(&register.to_owned()), "{registers:?}");
        }
        assert!(registers.iter().all(|register| register.starts_with('r')));
    }
    #[cfg(target_arch = "aarch64")]
    {
        let registers = labels(&complete(&mut dap, "$x"));
        for register in ["x0", "x1", "x28"] {
            assert!(registers.contains(&register.to_owned()), "{registers:?}");
        }
        assert!(registers.iter().all(|register| register.starts_with('x')));
    }

    let commands = complete(&mut dap, "wat");
    for command in ["watch", "watchpoints"] {
        assert!(
            commands.contains(&(command.to_owned(), "keyword".to_owned(), 1, 3)),
            "{commands:?}"
        );
    }

    assert_eq!(
        complete(&mut dap, "info sig"),
        [("signals".to_owned(), "value".to_owned(), 6, 3)]
    );
    assert_eq!(
        complete(&mut dap, "info vi"),
        [("view".to_owned(), "value".to_owned(), 6, 2)]
    );

    let names = complete(&mut dap, "x + cou");
    assert_eq!(names, [("counter".to_owned(), "variable".to_owned(), 5, 3)]);
    let names = labels(&complete(&mut dap, "print sh"));
    assert_eq!(names, ["shadowed"]);

    dap.finish();
}
