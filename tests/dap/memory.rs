use serde_json::{Value, json};

use crate::dap::{Configuration, InProcessDap, Profile, breakpoints, fixture};

fn address(value: &Value) -> u64 {
    let text = value.as_str().expect("an address string");
    u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("hexadecimal address")
}

async fn disassemble(
    dap: &mut InProcessDap,
    reference: &Value,
    offset: i64,
    count: i64,
) -> Vec<Value> {
    dap.request(
        "disassemble",
        json!({"memoryReference": reference, "instructionOffset": offset, "instructionCount": count, "resolveSymbols": true}),
    )
    .await["instructions"]
        .as_array()
        .expect("instructions")
        .clone()
}

async fn check_read_memory(dap: &mut InProcessDap, frame: &Value) {
    let scopes = dap.request("scopes", json!({"frameId": frame["id"]})).await;
    let statics = scopes["scopes"]
        .as_array()
        .expect("scopes")
        .iter()
        .find(|scope| scope["name"] == "Statics")
        .expect("Statics scope")
        .clone();
    assert_eq!(statics["expensive"], true);
    let globals = dap
        .request(
            "variables",
            json!({"variablesReference": statics["variablesReference"]}),
        )
        .await;
    let value = globals["variables"]
        .as_array()
        .expect("statics")
        .iter()
        .find(|v| v["name"] == "microscope_value")
        .expect("microscope_value")
        .clone();
    assert_eq!(value["value"], "1234605616436508552");

    let read = dap
        .request(
            "readMemory",
            json!({"memoryReference": value["memoryReference"], "count": 8}),
        )
        .await;
    assert_eq!(
        (&read["data"], &read["address"]),
        (&json!("iHdmVUQzIhE="), &value["memoryReference"])
    );
    let decimal = address(&value["memoryReference"]).to_string();
    let offset = dap
        .request(
            "readMemory",
            json!({"memoryReference": decimal, "offset": 4, "count": 4}),
        )
        .await;
    assert_eq!(offset["data"], "RDMiEQ==");

    #[cfg(target_os = "linux")]
    {
        let pid = dap.process_id().expect("process");
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("maps");
        let ranges: Vec<(u64, u64)> = maps
            .lines()
            .map(|line| {
                let (s, e) = line
                    .split_whitespace()
                    .next()
                    .expect("range")
                    .split_once('-')
                    .expect("dash");
                (
                    u64::from_str_radix(s, 16).expect("start"),
                    u64::from_str_radix(e, 16).expect("end"),
                )
            })
            .collect();
        let end = ranges
            .iter()
            .map(|(_, e)| *e)
            .find(|e| !ranges.iter().any(|(s, _)| s == e))
            .expect("isolated mapping end");
        let edge = dap
            .request(
                "readMemory",
                json!({"memoryReference": format!("{:#x}", end - 8), "count": 64}),
            )
            .await;
        assert_eq!(
            (
                edge["data"].as_str().expect("data").len(),
                &edge["unreadableBytes"]
            ),
            (12, &json!(56))
        );
        assert_eq!(
            dap.request(
                "readMemory",
                json!({"memoryReference": format!("{:#x}", end - 8), "count": 0})
            )
            .await["data"],
            ""
        );
    }
    assert!(
        dap.request_error(
            "readMemory",
            json!({"memoryReference": "nowhere", "count": 4})
        )
        .await
        .contains("invalid memory reference 'nowhere'")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_memory_disassemble_and_instruction_breakpoints() {
    let mut dap = InProcessDap::start("memory and disassemble");
    let started = dap
        .launch(
            Profile::VsCode,
            &fixture("basic"),
            json!({}),
            &Configuration {
                functions: vec!["breakpoint_target".to_owned()],
                ..Configuration::default()
            },
        )
        .await;
    let stop = dap.stopped(started.mark).await;
    let trace = dap
        .request("stackTrace", json!({"threadId": stop.thread}))
        .await;
    let frame = trace["stackFrames"][0].clone();
    let pointer = frame["instructionPointerReference"].clone();
    let caller = trace["stackFrames"][1]["instructionPointerReference"].clone();

    check_read_memory(&mut dap, &frame).await;

    let rows = disassemble(&mut dap, &pointer, -20, 40).await;
    assert_eq!(
        (rows.len(), &rows[20]["address"], &rows[20]["symbol"]),
        (40, &pointer, &json!("breakpoint_target"))
    );
    assert!(
        rows.windows(2)
            .all(|p| address(&p[0]["address"]) < address(&p[1]["address"]))
    );
    let call = disassemble(&mut dap, &caller, -1, 1).await;
    let text = call[0]["instruction"].as_str().expect("text");
    assert!(
        (text.starts_with("call") || text.starts_with("bl")) && text.contains("<breakpoint_target"),
        "{text}"
    );
    let nowhere = disassemble(&mut dap, &json!("0x10"), -2, 4).await;
    assert_eq!(nowhere.len(), 4);
    assert!(nowhere.iter().all(|r| r["presentationHint"] == "invalid"));
    assert_eq!(
        disassemble(&mut dap, &pointer, 0, 0).await,
        Vec::<Value>::new()
    );

    let ahead = disassemble(&mut dap, &pointer, 0, 3).await;
    let target = ahead[2]["address"].clone();
    let offset = i64::try_from(address(&target) - address(&pointer)).expect("small offset");
    let set = dap
        .request(
            "setInstructionBreakpoints",
            json!({"breakpoints": [{"instructionReference": pointer, "offset": offset}, {"instructionReference": "bogus"}]}),
        )
        .await;
    let [valid, invalid] = &breakpoints(&set)[..] else {
        panic!("two breakpoints");
    };
    assert_eq!(
        (&valid["verified"], &valid["instructionReference"]),
        (&json!(true), &target)
    );
    assert_eq!(invalid["verified"], false);

    let resumed = dap.send("continue", json!({"threadId": stop.thread})).await;
    dap.success(resumed).await;
    let hit = dap.stopped(resumed.mark).await;
    assert_eq!(
        (hit.reason.as_str(), &hit.body["hitBreakpointIds"]),
        ("instruction breakpoint", &json!([valid["id"]]))
    );
    let after = dap
        .request("stackTrace", json!({"threadId": hit.thread, "levels": 1}))
        .await;
    assert_eq!(
        after["stackFrames"][0]["instructionPointerReference"],
        target
    );
    dap.disconnect_and_finish().await;
}
