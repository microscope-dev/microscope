use microscope::{Evaluation, Expression, SourceLanguage, ThreadId, VariableKind, VariableState};

use crate::session::{LINES, NodeSession};
use crate::support::{ScratchDir, node};
use crate::truth::{Named, threads};

pub async fn select_function(session: &NodeSession, native: u64, function: &str) {
    let handle = session.scenario.handle();
    session
        .scenario
        .operation("select", handle.select_context(ThreadId::new(native)))
        .await;
    let trace = session
        .scenario
        .operation("backtrace", handle.backtrace())
        .await;
    let frame = trace
        .frames
        .iter()
        .find(|frame| {
            frame.recorded.as_ref().is_some_and(|recorded| {
                recorded.language == SourceLanguage::JavaScript
                    && recorded.function.as_ref() == function
            })
        })
        .unwrap_or_else(|| panic!("{}: no frame of {function}", session.context()));
    session
        .scenario
        .operation("select frame", handle.select_frame(frame.id))
        .await;
}

pub async fn presented(session: &NodeSession, text: &str) -> (String, String) {
    let expression = Expression::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"));
    match session.scenario.handle().evaluate(&expression).await {
        Ok(Evaluation::Value { value, .. }) => match value.state {
            VariableState::Available {
                presentation: Some(presentation),
                ..
            } => (
                presentation.summary.to_string(),
                presentation.text().to_string(),
            ),
            state => twice(format!("<{state:?}>")),
        },
        Ok(other) => twice(format!("<{other:?}>")),
        Err(error) => twice(format!("<error: {error}>")),
    }
}

fn twice(text: String) -> (String, String) {
    (text.clone(), text)
}

fn summary_of(value: &Named) -> String {
    match value.line.split_once('\n') {
        None => value.line.clone(),
        Some(_) if value.error => value.text.lines().next().unwrap_or_default().to_owned(),
        Some((first, _)) => format!("{first} …"),
    }
}

pub fn lies_about(context: &str, value: &Named, (summary, text): &(String, String)) -> Vec<String> {
    let mut lies = Vec::new();
    let name = &value.name;
    if text != &value.text {
        lies.push(format!(
            "{context}: `{name}`\n  node:  {:?}\n  shown: {:?}",
            clipped(&value.text),
            clipped(text),
        ));
    }
    let line = summary_of(value);
    if summary != &line {
        lies.push(format!(
            "{context}: `{name}`'s summary\n  node:  {:?}\n  shown: {:?}",
            clipped(&line),
            clipped(summary),
        ));
    }
    lies
}

fn clipped(text: &str) -> String {
    match text.char_indices().nth(300) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

async fn all_values(entry: &str) {
    let scratch = ScratchDir::new("node-values");
    let driver = scratch.path().join("values-driver.js");
    let values_path = serde_json::to_string(
        node::fixture("values.js")
            .to_str()
            .expect("UTF-8 values.js path"),
    )
    .expect("JSON path");
    let interceptors_path = serde_json::to_string(
        node::fixture("interceptors.js")
            .to_str()
            .expect("UTF-8 interceptors.js path"),
    )
    .expect("JSON path");
    std::fs::write(
        &driver,
        format!(
            "'use strict';\n\
             const values = require.resolve({values_path});\n\
             const interceptors = require.resolve({interceptors_path});\n\
             for (const mode of ['inspection', 'elements', 'with']) {{\n\
               process.argv[2] = mode;\n\
               delete require.cache[values];\n\
               require(values);\n\
             }}\n\
             require(interceptors);\n\
             process.argv.length = 2;\n\
             delete require.cache[values];\n\
             require(values);\n"
        ),
    )
    .expect("write values driver");

    let mut lies = Vec::new();
    let mut session =
        NodeSession::launch(entry, driver.to_str().expect("UTF-8 driver path"), &[], &[]).await;

    let reported = threads(&session.stop_at("inspection").await);
    check_inspection(&session, &reported, &mut lies).await;

    session.proceed().await;
    let reported = threads(&session.stop_at("elements").await);
    check_elements(&session, &reported, &mut lies).await;

    session.proceed().await;
    let reported = threads(&session.stop_at("with").await);
    check_with(&session, &reported).await;

    session.proceed().await;
    let reported = threads(&session.stop_at("look").await);
    check_interceptors(&session, &reported, &mut lies).await;

    session.proceed().await;
    let reported = threads(&session.stop_at("gallery").await);
    let printer = reported
        .iter()
        .find(|thread| thread.printer)
        .expect("the printer's thread");
    select_function(&session, printer.native, "gallery").await;
    for value in &printer.values {
        let shown = presented(&session, &value.name).await;
        lies.extend(lies_about(&session.context(), value, &shown));
    }
    let unformatted = presented(&session, "unread").await;
    select_function(&session, printer.native, "gallery").await;
    gallery_variable_scopes(&session, &mut lies).await;
    select_function(&session, printer.native, "gallery").await;
    lengths_sizes_and_typed_elements_are_javascripts(&session, &mut lies).await;
    select_function(&session, printer.native, "gallery").await;
    operators_compute_as_javascript_does(&session, &mut lies).await;

    session.proceed().await;
    let reported = threads(&session.stop_at("unread").await);
    let printer = reported
        .iter()
        .find(|thread| thread.printer)
        .expect("the printer's thread");
    for value in printer.values.iter().filter(|value| value.name == "unread") {
        let context = format!("{}, formatted from its call sites", session.context());
        lies.extend(lies_about(&context, value, &unformatted));
    }

    session.shutdown().await;
    assert!(lies.is_empty(), "{} lies:\n{}", lies.len(), lies.join("\n"));
}

const _: () = assert!(LINES.len() == 3, "a values test for each line");

#[tokio::test]
async fn values_on_26() {
    all_values(LINES[0]).await;
}

#[tokio::test]
async fn values_on_24() {
    all_values(LINES[1]).await;
}

#[tokio::test]
async fn values_on_22() {
    all_values(LINES[2]).await;
}

pub async fn kinds(session: &NodeSession, names: &[&str]) -> Vec<Option<VariableKind>> {
    let snapshot = session
        .scenario
        .operation("variables", session.scenario.handle().variables())
        .await;
    names
        .iter()
        .map(|name| {
            snapshot
                .variables
                .iter()
                .find(|variable| &*variable.name == *name)
                .map(|variable| variable.kind)
        })
        .collect()
}

async fn gallery_variable_scopes(session: &NodeSession, lies: &mut Vec<String>) {
    use VariableKind::{Captured, Global, Local, Parameter, Unnamed};
    let names = [
        "this",
        "arguments[0]",
        "values",
        "truth",
        "globalThis",
        "r0",
    ];
    let expected = [Parameter, Parameter, Local, Captured, Global, Unnamed].map(Some);
    let seen = kinds(session, &names).await;
    if seen != expected {
        lies.push(format!(
            "{}: gallery's {names:?} are {seen:?}",
            session.context()
        ));
    }
    let snapshot = session
        .scenario
        .operation("variables", session.scenario.handle().variables())
        .await;
    let unnamed = snapshot
        .variables
        .iter()
        .filter(|variable| variable.kind == Unnamed)
        .all(|variable| variable.unnamed.is_some());
    if !unnamed {
        lies.push(format!(
            "{}: a register does not say why it has no name",
            session.context()
        ));
    }
}

async fn lengths_sizes_and_typed_elements_are_javascripts(
    session: &NodeSession,
    lies: &mut Vec<String>,
) {
    let cases = [
        ("values.arrays.packedSmi.length", "3"),
        ("values.arrays.long.length", "150"),
        ("values.arrays.dictionary.length", "100001"),
        ("values.strings.oneByte.length", "5"),
        ("values.strings.twoByte.length", "10"),
        ("values.collections.map.size", "2"),
        ("values.collections.set.size", "3"),
        ("values.collections.emptyMap.size", "0"),
        ("values.binary.uint8.length", "3"),
        ("values.binary.uint8[2]", "255"),
        ("values.binary.int32[0]", "-1"),
        ("values.binary.int32[2]", "2147483647"),
        ("values.binary.float64[0]", "0.1"),
        ("values.binary.view.length", "3"),
        ("values.binary.buffer.length", "12"),
        ("values.binary.buffer[0]", "98"),
    ];
    for (text, expected) in cases {
        let (summary, _) = presented(session, text).await;
        if summary != expected {
            lies.push(format!(
                "{}: {text} is {summary}, not {expected}",
                session.context()
            ));
        }
    }
    let (past, _) = presented(session, "values.binary.uint8[3]").await;
    if !past.starts_with("<error") {
        lies.push(format!("{}: uint8[3] is {past}", session.context()));
    }
}

async fn shown(session: &NodeSession, text: &str) -> String {
    let expression = Expression::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"));
    match session.scenario.handle().evaluate(&expression).await {
        Ok(Evaluation::Value { value, .. }) => {
            let summary = microscope::value_summary(value.type_info.as_ref(), &value.state);
            let ty = value
                .type_info
                .map_or_else(String::new, |info| info.name.to_string());
            format!("{summary} : {ty}")
        }
        Ok(other) => format!("<{other:?}>"),
        Err(microscope::Error::Expression(error)) => {
            format!("<{} error: {}>", error.kind.name(), error.message)
        }
        Err(error) => format!("<error: {error}>"),
    }
}

async fn operators_compute_as_javascript_does(session: &NodeSession, lies: &mut Vec<String>) {
    let cases = [
        ("values.numbers.smi / 5", "8.4 : number"),
        ("values.numbers.smi % -5", "2 : number"),
        ("values.numbers.negative % 3", "-1 : number"),
        ("values.numbers.unsafe + 1", "9007199254740996 : number"),
        (
            "values.numbers.smi * values.numbers.smi * 1e20",
            "1.764e+23 : number",
        ),
        ("values.numbers.smi / 0", "Infinity : number"),
        ("-values.numbers.smi / 0", "-Infinity : number"),
        ("values.numbers.negativeZero * 1", "-0 : number"),
        ("values.numbers.large * 1", "1e+21 : number"),
        ("values.numbers.smi | 0x80000000", "-2147483606 : number"),
        ("1 << values.numbers.smi", "1024 : number"),
        (
            "values.bigints.negative * 2n",
            "-24691357802469135780n : bigint",
        ),
        ("-values.bigints.small", "-1n : bigint"),
        (
            "values.bigints.negative / 7n",
            "-1763668414462081127n : bigint",
        ),
        (
            "values.bigints.small + 1",
            "<type error: TypeError: Cannot mix BigInt and other types, use explicit conversions>",
        ),
        ("values.bigints.small == 1", "true : bool"),
        (
            "values.primitives.null == values.primitives.undefined",
            "true : bool",
        ),
        ("values.primitives.undefined + 1", "NaN : number"),
        ("!values.collections.emptyMap", "false : bool"),
        (
            "values.arrays.packedSmi[values.numbers.smi - 40]",
            "3 : number",
        ),
        (
            "values.strings.oneByte + 1",
            "<unsupported error: `+` with a string joins text into a new string, which microscope \
             does not make>",
        ),
    ];
    for (text, expected) in cases {
        let actual = shown(session, text).await;
        if actual != expected {
            lies.push(format!(
                "{}: {text} is {actual}, not {expected}",
                session.context()
            ));
        }
    }
}

async fn check_interceptors(
    session: &NodeSession,
    reported: &[crate::truth::Thread],
    lies: &mut Vec<String>,
) {
    let printer = reported
        .iter()
        .find(|thread| thread.printer)
        .expect("the printer's thread");
    select_function(session, printer.native, "look").await;
    for text in ["env", "env.HOME"] {
        let (summary, _) = presented(session, text).await;
        if !summary.contains("an interceptor gives this object's properties") {
            lies.push(format!("{}: {text} is {summary}", session.context()));
        }
    }
}

pub async fn optimized_frames_show_no_stale_registers(session: &NodeSession, printer: u64) {
    let mut lies = Vec::new();
    for (function, registers) in [
        ("osr", false),
        ("turbofan", false),
        ("sparkplug", true),
        ("deoptimized", true),
    ] {
        select_function(session, printer, function).await;
        let snapshot = session
            .scenario
            .operation("variables", session.scenario.handle().variables())
            .await;
        let shown = snapshot
            .variables
            .iter()
            .any(|variable| variable.kind == VariableKind::Unnamed);
        if shown != registers {
            lies.push(format!(
                "{}: {function} shows registers: {shown}",
                session.context()
            ));
        }
    }
    assert!(lies.is_empty(), "{lies:#?}");
}

async fn check_inspection(
    session: &NodeSession,
    reported: &[crate::truth::Thread],
    lies: &mut Vec<String>,
) {
    let entry = session.entry.as_str();
    let printer = reported.iter().find(|t| t.printer).expect("the printer");
    select_function(session, printer.native, "inspection").await;
    for (expression, expected) in [
        ("keyed[4294967295]", "42"),
        ("keyed[\"4294967295\"]", "42"),
        ("array[4294967295]", "43"),
        ("typed[0]", "2"),
        ("typed[\"01\"]", "98"),
        ("typed[\"-1.0\"]", "97"),
        ("inherited[0]", "2"),
        ("inherited[\"01\"]", "98"),
        ("shadowed[\"-1\"]", "44"),
        ("boxed[2]", "'past string'"),
        ("boxedInherited[2]", "'past string'"),
        ("boxedShadowed[0]", "45"),
    ] {
        let (actual, _) = presented(session, expression).await;
        if actual != expected {
            lies.push(format!("{entry}: {expression} is {actual}, not {expected}"));
        }
    }
    for expression in ["boxed[0]", "boxedInherited[1]"] {
        let (actual, _) = presented(session, expression).await;
        if !actual.contains("string wrapper's character") {
            lies.push(format!(
                "{entry}: {expression} is {actual}, not a character refusal"
            ));
        }
    }
    for key in ["-1", "-0", "1.5", "NaN", "Infinity", "4294967295"] {
        for object in ["typed", "inherited"] {
            let expression = format!("{object}[\"{key}\"]");
            let (actual, _) = presented(session, &expression).await;
            if actual != "<error: the value has no such property>" {
                lies.push(format!("{entry}: {expression} is {actual}, not absent"));
            }
        }
    }
    select_function(session, printer.native, "inspection").await;
    inspection_errors_refuse_replaced_stack_getters(session, lies).await;
    select_function(session, printer.native, "inspection").await;
    let deep = printer
        .values
        .iter()
        .find(|v| v.name == "deep")
        .expect("deep");
    inspection_depth_does_not_follow_hidden_property_chains(session, deep).await;
    select_function(session, printer.native, "inspection").await;
    inspection_children_include_numeric_own_properties_in_pages(session).await;
}

async fn inspection_errors_refuse_replaced_stack_getters(
    session: &NodeSession,
    lies: &mut Vec<String>,
) {
    let entry = &session.entry;
    let (_, custom) = presented(session, "customStack").await;
    if !custom.contains("stack getter is not V8's original") {
        lies.push(format!("{entry}: custom stack getter shows {custom}"));
    }
    let (_, native) = presented(session, "nativeStack").await;
    if !native.starts_with("TypeError: native stack is still readable\n    at inspection (") {
        lies.push(format!("{entry}: original stack getter shows {native}"));
    }
}

async fn inspection_depth_does_not_follow_hidden_property_chains(
    session: &NodeSession,
    deep: &Named,
) {
    let entry = session.entry.as_str();
    let actual = presented(session, "deep").await;
    assert!(
        lies_about(entry, deep, &actual).is_empty(),
        "{entry}: {actual:?}"
    );
    let (proxy, _) = presented(session, "proxies").await;
    assert!(
        proxy.contains("proxy chain is too long")
            || (crate::session::major(entry) < 26 && proxy.contains("a proxy of a proxy")),
        "{entry}: {proxy}"
    );
}

async fn check_elements(
    session: &NodeSession,
    reported: &[crate::truth::Thread],
    lies: &mut Vec<String>,
) {
    let entry = session.entry.as_str();
    let printer = reported.iter().find(|t| t.printer).expect("the printer");
    select_function(session, printer.native, "elementBoundary").await;
    for value in &printer.values {
        let actual = presented(session, &value.name).await;
        lies.extend(lies_about(entry, value, &actual));
    }
    // Only an array with a hole near its start is read past the elements shown.
    for (name, expected) in [
        ("tagged", "0, ... 1048479 more items ]"),
        ("doubles", "elements exceeds the limit of 1048576"),
    ] {
        let (actual, _) = presented(session, name).await;
        if !actual.contains(expected) {
            lies.push(format!("{entry}: {name} shows {actual}, not {expected}"));
        }
    }
}

async fn inspection_children_include_numeric_own_properties_in_pages(session: &NodeSession) {
    use microscope::{ValueChildQuery, ValueChildRelationship, ValueChildren};
    let entry = &session.entry;
    let result = session
        .scenario
        .handle()
        .evaluate(&Expression::parse("keyed").unwrap())
        .await
        .unwrap();
    let Evaluation::Value { value, .. } = result else {
        panic!("{result:?}")
    };
    let VariableState::Available {
        presentation: Some(presentation),
        ..
    } = value.state
    else {
        panic!("{:?}", value.state)
    };
    let ValueChildren::Available(children) = &presentation.children else {
        panic!("no children")
    };
    assert_eq!(children.total(), 3);
    for limit in [1, 2] {
        let mut found = Vec::new();
        for offset in (0..3).step_by(limit as usize) {
            let page = session
                .scenario
                .operation(
                    "children",
                    session.scenario.handle().value_children(
                        std::sync::Arc::clone(children),
                        ValueChildQuery { offset, limit },
                    ),
                )
                .await;
            for child in page.children.iter() {
                let ValueChildRelationship::Field { name } = &child.relationship else {
                    panic!("{:?}", child.relationship)
                };
                let VariableState::Available {
                    presentation: Some(value),
                    ..
                } = &child.state
                else {
                    panic!("{:?}", child.state)
                };
                found.push((name.to_string(), value.summary.to_string()));
            }
        }
        assert_eq!(
            found,
            [
                ("0".into(), "'zero'".into()),
                ("foo".into(), "'bar'".into()),
                ("4294967295".into(), "42".into())
            ],
            "{entry}"
        );
    }
}

async fn check_with(session: &NodeSession, reported: &[crate::truth::Thread]) {
    let entry = session.entry.as_str();
    let printer = reported.iter().find(|t| t.printer).expect("the printer");
    select_function(session, printer.native, "scope").await;
    assert_eq!(presented(session, "inner").await.0, "7", "{entry}");
    for name in ["outer", "globalThis", "console", "missing"] {
        let (outer, _) = presented(session, name).await;
        assert!(outer.contains("with context"), "{entry}: {name}: {outer}");
    }
}

async fn check_context_cells(entry: &str, script: &std::path::Path) {
    let bp = (
        microscope::BreakpointSpec::Source {
            path: script.to_path_buf(),
            line: microscope::LineNumber::new(6).expect("line 6"),
        },
        microscope::BreakpointOptions {
            pending: true,
            ..microscope::BreakpointOptions::default()
        },
    );
    let (mut session, reason, _events) =
        NodeSession::unlaunched_with_node(entry, script.to_str().expect("utf8 path"), &[])
            .run_to_stop(vec![bp])
            .await;
    assert!(
        matches!(reason, microscope::StopReason::Breakpoint { .. }),
        "node {entry}: {reason:?}"
    );
    for (expr, expected) in [
        ("n", "0"),
        ("f", "1.5"),
        ("s", "'start'"),
        ("obj.count", "10"),
    ] {
        assert_eq!(
            presented(&session, expr).await.0,
            expected,
            "node {entry}: initial {expr}"
        );
    }
    let vars = session
        .scenario
        .operation("variables", session.scenario.handle().variables())
        .await;
    let local_n = vars
        .variables
        .iter()
        .find(|v| &*v.name == "n")
        .unwrap_or_else(|| panic!("node {entry}: missing `n` in locals"));
    assert!(
        matches!(
            &local_n.state,
            VariableState::Available { presentation: Some(p), .. } if &*p.summary == "0"
        ),
        "node {entry}: unexpected local `n`: {:?}",
        local_n.state
    );
    let reason = session.scenario.resume_to_stop().await;
    assert!(
        matches!(reason, microscope::StopReason::Breakpoint { .. }),
        "node {entry}: {reason:?}"
    );
    for (expr, expected) in [
        ("n", "1"),
        ("f", "3.25"),
        ("s", "'next'"),
        ("obj.count", "11"),
    ] {
        assert_eq!(
            presented(&session, expr).await.0,
            expected,
            "node {entry}: mutated {expr}"
        );
    }
    session.shutdown().await;
}

#[tokio::test]
async fn context_cell_variables_are_readable_across_mutations() {
    let scratch = ScratchDir::new("node-context-cells");
    let script = scratch.path().join("counter.cjs");
    std::fs::write(
        &script,
        concat!(
            "let n = 0;\n",
            "let f = 1.5;\n",
            "let s = 'start';\n",
            "let obj = { count: 10 };\n",
            "function add() {\n",
            "  n += 1;\n",
            "  f += 1.75;\n",
            "  s = s === 'start' ? 'next' : 'done';\n",
            "  obj.count += n;\n",
            "}\n",
            "add(); add(); add();\n",
        ),
    )
    .expect("write counter.cjs");

    for entry in ["26", "24"] {
        check_context_cells(entry, &script).await;
    }
}
