use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, fixture, line_of, source};

async fn frames(dap: &mut InProcessDap, thread: i64) -> Vec<Value> {
    dap.request("stackTrace", json!({"threadId": thread})).await["stackFrames"]
        .as_array()
        .expect("frames")
        .clone()
}

async fn scopes(dap: &mut InProcessDap, frame: &Value) -> BTreeMap<String, Value> {
    dap.request("scopes", json!({"frameId": frame["id"]})).await["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .map(|s| (s["name"].as_str().expect("name").to_owned(), s.clone()))
        .collect()
}

async fn variables(dap: &mut InProcessDap, reference: &Value) -> Vec<Value> {
    dap.request("variables", json!({"variablesReference": reference}))
        .await["variables"]
        .as_array()
        .expect("variables")
        .clone()
}

fn named<'a>(variables: &'a [Value], name: &str) -> &'a Value {
    variables
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("no variable {name} in {variables:?}"))
}

fn values(variables: &[Value]) -> Vec<(String, String)> {
    variables
        .iter()
        .map(|v| {
            (
                v["name"].as_str().expect("name").to_owned(),
                v["value"].as_str().expect("value").to_owned(),
            )
        })
        .collect()
}

async fn check_evaluate_and_hex(
    dap: &mut InProcessDap,
    thread: i64,
    frame: &Value,
    args_ref: &Value,
) {
    for context in ["watch", "hover", "clipboard", "variables", "repl"] {
        let res = dap
            .request(
                "evaluate",
                json!({"expression": "pair.second * 2 + array[0]", "frameId": frame["id"], "context": context}),
            )
            .await;
        assert_eq!(
            (&res["result"], &res["type"]),
            (&json!("64"), &json!("integer")),
            "{context}"
        );
    }
    assert_eq!(
        dap.request_error(
            "evaluate",
            json!({"expression": "pair.second / 0", "frameId": frame["id"], "context": "watch"})
        )
        .await,
        "division by zero"
    );
    assert_eq!(
        dap.request(
            "evaluate",
            json!({"expression": "*pointer", "context": "watch"})
        )
        .await["result"],
        "42"
    );
    let range = dap
        .request(
            "evaluate",
            json!({"expression": "array[0..2]", "frameId": frame["id"], "context": "watch"}),
        )
        .await;
    assert_eq!(range["indexedVariables"], 2);
    assert_eq!(
        values(&variables(dap, &range["variablesReference"]).await),
        [
            ("[0]".to_owned(), "20".to_owned()),
            ("[1]".to_owned(), "22".to_owned())
        ]
    );

    // Session-wide hex format + per-request override + invalidated event
    let mark = dap.mark();
    assert_eq!(
        dap.request("microscope/setValueFormat", json!({"hex": true}))
            .await,
        json!({})
    );
    assert_eq!(
        dap.event(mark, "invalidated", |_| true).await,
        json!({"areas": ["variables"]})
    );
    assert_eq!(variables(dap, args_ref).await[0]["value"], "0x28");
    assert_eq!(
        dap.request(
            "variables",
            json!({"variablesReference": args_ref, "format": {"hex": false}})
        )
        .await["variables"][0]["value"],
        "40"
    );
    let framed = dap
        .request(
            "stackTrace",
            json!({"threadId": thread, "levels": 1, "format": {"parameters": true, "hex": true}}),
        )
        .await["stackFrames"][0]["name"]
        .as_str()
        .expect("name")
        .to_owned();
    assert!(
        framed.starts_with("pointer_target(parameter = 0x28,"),
        "{framed}"
    );
    dap.request("microscope/setValueFormat", json!({"hex": false}))
        .await;
    assert!(
        dap.request_error("microscope/setValueFormat", json!({"hex": "yes"}))
            .await
            .contains("hex")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "batched single-session DAP variables and format test"
)]
async fn scopes_variables_evaluate_formats_and_stale_references() {
    let path = source("c/variables.c");
    let mut dap = InProcessDap::start("variables");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("variables-gcc-o0"),
            json!({}),
            &Configuration {
                sources: vec![(
                    path.clone(),
                    vec![line_of(&path, "return **pointer_pointer")],
                )],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    let frame = frames(&mut dap, stop.thread).await[0].clone();
    assert_eq!(frame["name"], "pointer_target");
    let sc = scopes(&mut dap, &frame).await;
    assert_eq!(
        (
            &sc["Arguments"]["presentationHint"],
            &sc["Locals"]["presentationHint"],
            &sc["Registers"]["expensive"]
        ),
        (&json!("arguments"), &json!("locals"), &json!(true))
    );

    let args_ref = sc["Arguments"]["variablesReference"].clone();
    let args = variables(&mut dap, &args_ref).await;
    let param = named(&args, "parameter");
    assert_eq!(
        (
            &param["value"],
            &param["type"],
            &param["evaluateName"],
            &param["variablesReference"]
        ),
        (&json!("40"), &json!("int"), &json!("parameter"), &json!(0))
    );
    let ptr = named(&args, "pointer_parameter");
    assert_eq!(
        values(&variables(&mut dap, &ptr["variablesReference"]).await),
        [("*pointer_parameter".to_owned(), "42".to_owned())]
    );

    let locals_ref = sc["Locals"]["variablesReference"].clone();
    let locals = variables(&mut dap, &locals_ref).await;
    let pair = named(&locals, "pair");
    let array = named(&locals, "array");
    assert_eq!(
        (&pair["namedVariables"], &array["indexedVariables"]),
        (&json!(2), &json!(2))
    );
    assert_eq!(
        dap.request(
            "variables",
            json!({"variablesReference": array["variablesReference"], "filter": "indexed"})
        )
        .await["variables"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        dap.request(
            "variables",
            json!({"variablesReference": array["variablesReference"], "filter": "named"})
        )
        .await["variables"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        dap.request(
            "variables",
            json!({"variablesReference": pair["variablesReference"], "filter": "named"})
        )
        .await["variables"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    check_evaluate_and_hex(&mut dap, stop.thread, &frame, &args_ref).await;

    // Resuming invalidates earlier stop references and never reuses frame ids.
    let pair_ref = pair["variablesReference"].clone();
    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    let again = dap.stopped(resumed.mark).await;
    assert_ne!(frames(&mut dap, again.thread).await[0]["id"], frame["id"]);
    assert!(
        dap.request_error("scopes", json!({"frameId": frame["id"]}))
            .await
            .contains("is stale")
    );
    assert!(
        dap.request_error("variables", json!({"variablesReference": locals_ref}))
            .await
            .contains("is stale")
    );
    assert!(
        dap.request_error("variables", json!({"variablesReference": pair_ref}))
            .await
            .contains("is stale")
    );

    let resumed = dap
        .send("continue", json!({"threadId": again.thread}))
        .await;
    dap.success(resumed).await;
    dap.event(resumed.mark, "terminated", |_| true).await;
    assert_eq!(
        dap.request_error("variables", json!({"variablesReference": pair_ref}))
            .await,
        "the program is not running"
    );
    dap.disconnect_and_finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variables_paging_raw_views_and_element_writes() {
    let path = source("rust/containers.rs");
    let mut dap = InProcessDap::start("views and paging");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("containers-rust-o0"),
            json!({}),
            &Configuration {
                sources: vec![(path.clone(), vec![line_of(&path, "barrier(std::ptr")])],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    let frame = frames(&mut dap, stop.thread).await[0].clone();
    let locals_ref = scopes(&mut dap, &frame).await["Locals"]["variablesReference"].clone();
    let locals = variables(&mut dap, &locals_ref).await;

    let text = named(&locals, "text");
    assert_eq!(text["value"], r#""hello, world""#);
    assert!(
        text["presentationHint"]["attributes"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("rawString")))
    );

    let many = named(&locals, "many");
    assert_eq!(
        (&many["indexedVariables"], &many["namedVariables"]),
        (&json!(300), &json!(2))
    );
    for (start, count, expected) in [
        (0, 1, 1),
        (100, 50, 50),
        (295, 20, 5),
        (290, 0, 10),
        (300, 10, 0),
    ] {
        let page = dap
            .request(
                "variables",
                json!({"variablesReference": many["variablesReference"], "filter": "indexed", "start": start, "count": count}),
            )
            .await["variables"]
            .as_array()
            .expect("page")
            .clone();
        assert_eq!(page.len(), expected, "start={start} count={count}");
        if expected > 0 {
            assert_eq!(page[0]["name"], format!("[{start}]"));
            assert_eq!(page[0]["evaluateName"], format!("many[{start}]"));
        }
    }

    let named_rows = dap
        .request("variables", json!({"variablesReference": many["variablesReference"], "filter": "named", "start": 0, "count": 10}))
        .await["variables"]
        .as_array()
        .expect("named")
        .clone();
    assert_eq!(
        values(&named_rows),
        [
            ("capacity".to_owned(), "300".to_owned()),
            ("[raw]".to_owned(), "{<2 fields>}".to_owned())
        ]
    );
    let raw = variables(&mut dap, &named_rows[1]["variablesReference"]).await;
    assert_eq!(
        raw.iter().map(|r| r["name"].clone()).collect::<Vec<_>>(),
        [json!("buf"), json!("len")]
    );

    let ints = named(&locals, "ints");
    assert_eq!(
        dap.request(
            "setVariable",
            json!({"variablesReference": ints["variablesReference"], "name": "[1]", "value": "20"})
        )
        .await["value"],
        "20"
    );
    assert_eq!(
        dap.request(
            "evaluate",
            json!({"expression": "ints", "frameId": frame["id"], "context": "watch"})
        )
        .await["result"],
        "len=3 [1, 20, 3]"
    );
    dap.disconnect_and_finish().await;
}
