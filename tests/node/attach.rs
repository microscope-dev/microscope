use std::process::{Command, Stdio};

use microscope::{BreakpointOptions, BreakpointSpec, Debugger, ExitStatus, LineNumber, StopReason};

use crate::oracle;
use crate::session::MATRIX;
use crate::support::{ExternalProcess, Scenario, ScratchDir, node};

const FIXTURE: &str = "attach.js";
const SERVED: u32 = 7;

pub async fn attach_lies(entry: &str) -> Vec<String> {
    attach_with_inspector(entry, false).await
}

async fn attach_with_inspector(entry: &str, existing: bool) -> Vec<String> {
    let mut lies = Vec::new();
    let scratch = ScratchDir::new("node-attach");
    let errors = scratch.path().join("stderr");
    let mut command = Command::new(node::node(entry));
    command.arg("--inspect-port=0");
    if existing {
        command.arg("--inspect=127.0.0.1:0");
    }
    let mut child =
        ExternalProcess::spawn_command(command.arg(node::fixture(FIXTURE)).env_clear().stderr(
            Stdio::from(std::fs::File::create(&errors).expect("the fixture's errors")),
        ));
    let before = std::fs::read_to_string(&errors).expect("the initial stderr");
    let debugger = Debugger::attach(child.process_id())
        .await
        .expect("attach the node");
    let mut scenario = Scenario::attached(format!("node {entry} attach"), debugger);
    scenario
        .operation(
            "add breakpoint",
            scenario.handle().add_breakpoint_with(
                BreakpointSpec::Source {
                    path: node::fixture(FIXTURE),
                    line: LineNumber::new(u64::from(SERVED)).expect("a line"),
                },
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            ),
        )
        .await;
    let mut running = scenario.start_resuming().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let snapshot = scenario.snapshot().await;
        let breakpoint = &snapshot.breakpoints[0];
        if !breakpoint.locations.is_empty() && breakpoint.pending_locations.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node {entry}: the breakpoint stays pending: {breakpoint:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    }
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(child.process_id().get()).expect("native PID")),
        nix::sys::signal::Signal::SIGUSR1,
    )
    .expect("send an application signal after inspector activation");
    assert!(matches!(
        tokio::time::timeout(crate::support::DEADLINE, running)
            .await.expect("the external SIGUSR1 must stop").expect("the run task").expect("the run"),
        StopReason::Exception(info) if info.code == 10
    ));
    running = scenario.start_resuming().await;
    child.release();
    let reason = running.await.expect("the run task").expect("the run");
    let mut seen = Vec::new();
    let mut reason = reason;
    while let StopReason::Breakpoint { address: None, .. } = reason {
        let pause = oracle::selected(&scenario).await;
        seen.push(pause.line);
        assert!(seen.len() < 4, "node {entry}: too many stops");
        reason = scenario.resume_to_stop().await;
    }
    let printed = std::fs::read_to_string(&errors).unwrap_or_default();
    if seen != [SERVED, SERVED]
        || reason != StopReason::Exited(ExitStatus::Code(0))
        || printed
            .strip_prefix(&before)
            .unwrap_or(&printed)
            .contains("Debugger listening")
    {
        lies.push(format!(
            "node {entry}: stopped at lines {seen:?}, then {reason:?}; stderr:\n{printed}"
        ));
    }
    scenario.shutdown().await;
    lies
}

#[tokio::test]
async fn an_attached_node_stops_in_javascript_and_in_a_new_worker() {
    let mut lies = Vec::new();
    for entry in MATRIX {
        lies.extend(attach_lies(entry).await);
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

#[tokio::test]
async fn attaching_finds_an_existing_inspector_beside_an_application_listener() {
    let mut lies = Vec::new();
    for entry in MATRIX {
        lies.extend(attach_with_inspector(entry, true).await);
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

#[tokio::test]
async fn attaching_does_not_invoke_a_javascript_sigusr1_handler() {
    let entry = "26";
    let scratch = ScratchDir::new("node-attach-signal");
    let report = scratch.path().join("signals");
    let mut child = ExternalProcess::spawn_command(
        Command::new(node::node(entry))
            .arg("--inspect-port=0")
            .arg(node::fixture("attach-signal.js"))
            .arg(&report)
            .env_clear(),
    );
    let debugger = child.attach().await;
    let mut scenario = Scenario::attached(format!("node {entry} custom SIGUSR1"), debugger);
    let running = scenario.start_resuming().await;
    child.release();
    assert_eq!(
        running.await.expect("the run task").expect("the run"),
        StopReason::Exited(ExitStatus::Code(0)),
        "node {entry} exits normally"
    );
    scenario.shutdown().await;
    assert_eq!(
        std::fs::read_to_string(&report).expect("the signal report"),
        "",
        "node {entry}: attach invoked the application's SIGUSR1 listener"
    );
}

#[tokio::test]
async fn detach_closes_only_the_inspector_server_created_by_attach() {
    for entry in MATRIX {
        for borrowed in [false, true] {
            let scratch = ScratchDir::new("node-detach");
            let report = scratch.path().join("report");
            let mut command = Command::new(node::node(entry));
            command.arg("--inspect-port=0");
            if borrowed {
                command.arg("--inspect=127.0.0.1:0");
            }
            let mut child = ExternalProcess::spawn_command(
                command
                    .arg(node::fixture("attach-detach.js"))
                    .arg(&report)
                    .env_clear(),
            );
            let debugger = child.attach().await;
            let mut scenario =
                Scenario::attached(format!("node {entry} detach borrowed={borrowed}"), debugger);
            scenario
                .operation(
                    "add breakpoint",
                    scenario.handle().add_breakpoint_with(
                        BreakpointSpec::Source {
                            path: node::fixture("attach-detach.js"),
                            line: LineNumber::new(9).expect("a line"),
                        },
                        BreakpointOptions {
                            pending: true,
                            ..BreakpointOptions::default()
                        },
                    ),
                )
                .await;
            let running = scenario.start_resuming().await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let snapshot = scenario.snapshot().await;
                if !snapshot.breakpoints[0].locations.is_empty()
                    && snapshot.breakpoints[0].pending_locations.is_empty()
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "node {entry}: breakpoint never arms"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
            }
            child.release();
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(20), running)
                    .await
                    .expect("breakpoint deadline")
                    .expect("run task")
                    .expect("run"),
                StopReason::Breakpoint { .. }
            ));
            let before: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&report).expect("before report"))
                    .expect("JSON");
            let old = before["before"]
                .as_str()
                .expect("inspector open at breakpoint");
            let address: std::net::SocketAddr = old
                .strip_prefix("ws://")
                .expect("URL")
                .split('/')
                .next()
                .expect("authority")
                .parse()
                .expect("address");
            scenario.shutdown().await;
            assert_eq!(
                std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
                    .is_ok(),
                borrowed,
                "node {entry}: old listener borrowed={borrowed}"
            );
            child.release();
            let after = detached_report(&report, entry, borrowed).await;
            let status = child.wait();
            assert!(
                status.success(),
                "node {entry}: detached process borrowed={borrowed} exited with {status}"
            );
            assert_eq!(
                after["after"],
                if borrowed {
                    before["before"].clone()
                } else {
                    serde_json::Value::Null
                },
                "node {entry}: inspector state after detach"
            );
        }
    }
}

#[tokio::test]
async fn shutdown_before_first_resume_does_not_leave_an_inspector() {
    for entry in MATRIX {
        let scratch = ScratchDir::new("node-early-detach");
        let report = scratch.path().join("report");
        let mut child = ExternalProcess::spawn_command(
            Command::new(node::node(entry))
                .arg("--inspect-port=0")
                .arg(node::fixture("attach-detach.js"))
                .arg(&report)
                .env_clear(),
        );
        let debugger = child.attach().await;
        let scenario = Scenario::attached(format!("node {entry} early detach"), debugger);
        scenario
            .operation(
                "add breakpoint",
                scenario.handle().add_breakpoint_with(
                    BreakpointSpec::Source {
                        path: node::fixture("attach-detach.js"),
                        line: LineNumber::new(9).expect("a line"),
                    },
                    BreakpointOptions {
                        pending: true,
                        ..BreakpointOptions::default()
                    },
                ),
            )
            .await;
        scenario.shutdown().await;
        child.release();
        let deadline = std::time::Instant::now() + crate::support::DEADLINE;
        while !report.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "node {entry}: no first report"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
        }
        child.release();
        let after = detached_report(&report, entry, false).await;
        assert!(child.wait().success(), "node {entry}: process survives");
        assert_eq!(after, serde_json::json!({"before": null, "after": null}));
    }
}

#[tokio::test]
async fn shutdown_finishes_an_inspector_start_already_requested() {
    for entry in MATRIX {
        let scratch = ScratchDir::new("node-starting-detach");
        let report = scratch.path().join("report");
        let mut child = ExternalProcess::spawn_command(
            Command::new(node::node(entry))
                .arg("--inspect-port=0")
                .arg(node::fixture("attach-detach.js"))
                .arg(&report)
                .env_clear(),
        );
        let debugger = child.attach().await;
        let mut scenario = Scenario::attached(format!("node {entry} starting detach"), debugger);
        scenario
            .operation(
                "stop the inspector watchdog before it requests startup",
                scenario
                    .handle()
                    .add_breakpoint(BreakpointSpec::Function("uv_async_send".into())),
            )
            .await;
        assert!(matches!(
            scenario.resume_to_stop().await,
            StopReason::Breakpoint {
                address: Some(_),
                ..
            }
        ));
        scenario.shutdown().await;
        child.release();
        let deadline = std::time::Instant::now() + crate::support::DEADLINE;
        while !report.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "node {entry}: no report"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
        }
        child.release();
        let after = detached_report(&report, entry, false).await;
        assert!(child.wait().success(), "node {entry}: process survives");
        assert_eq!(after, serde_json::json!({"before": null, "after": null}));
    }
}

async fn detached_report(
    report: &std::path::Path,
    entry: &str,
    borrowed: bool,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + crate::support::DEADLINE;
    loop {
        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(report).expect("live report"))
                .unwrap_or(serde_json::Value::Null);
        if report.get("after").is_some() {
            return report;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node {entry}: detached fixture cannot progress, borrowed={borrowed}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    }
}

const SIGKILL_SCRIPT: &str = r"'use strict';
const fs = require('fs');
const http = require('http');
const inspector = require('inspector');
const [ready, go, resumed, done] = process.argv.slice(2);
function tick() {
  const x = 1;
  if (fs.existsSync(go) && !fs.existsSync(resumed)) fs.writeFileSync(resumed, String(x));
  if (!fs.existsSync(done)) return;
  clearInterval(timer);
  const url = inspector.url();
  if (!url) {
    process.exit(0);
  }
  const { port } = new URL(url);
  http.get({ host: '127.0.0.1', port, path: '/json/list' }, (res) => {
    res.resume();
    res.on('end', () => process.exit(0));
  }).on('error', () => process.exit(0));
}
fs.writeFileSync(ready, 'ok');
const timer = setInterval(tick, 10);
";

async fn wait_for_file(
    path: &std::path::Path,
    mut dbg_child: Option<&mut std::process::Child>,
    mut node_child: Option<&mut std::process::Child>,
    context: &str,
) {
    let deadline = std::time::Instant::now() + crate::support::DEADLINE;
    while !path.exists() {
        if let Some(dbg) = dbg_child.as_deref_mut()
            && let Some(status) = dbg.try_wait().expect("poll debugger")
        {
            if let Some(node) = node_child.as_deref_mut() {
                let _ = node.kill();
                let _ = node.wait();
            }
            panic!("microscope exited unexpectedly ({context}): {status}");
        }
        assert!(std::time::Instant::now() < deadline, "timed out: {context}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await; // sleep-ok: poll
    }
}

#[tokio::test]
async fn sigkill_on_debugger_leaves_attached_node_alive() {
    let entry = "24";
    let scratch = ScratchDir::new("node-attach-sigkill");
    let script = scratch.path().join("srv.cjs");
    let ready = scratch.path().join("ready");
    let go = scratch.path().join("go");
    let resumed = scratch.path().join("resumed");
    let done = scratch.path().join("done");
    let dbg_out = scratch.path().join("dbg.out");
    std::fs::write(&script, SIGKILL_SCRIPT).expect("write script");

    let mut node_child = Command::new(node::node(entry))
        .arg("--inspect-port=0")
        .args([&script, &ready, &go, &resumed, &done])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn node");
    wait_for_file(&ready, None, None, "node ready").await;

    let out_file = std::fs::File::create(&dbg_out).expect("create dbg out");
    let bp = format!("break {}:7", script.display());
    let mut dbg_child = Command::new(crate::support::microscope_bin())
        .args([
            "debug",
            "--batch",
            "-p",
            &node_child.id().to_string(),
            "-e",
            &bp,
            "-e",
            "continue",
            "-e",
            "print 1234567",
            "-e",
            "delete 1",
            "-e",
            "continue",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn microscope");

    let deadline = std::time::Instant::now() + crate::support::DEADLINE;
    while !std::fs::read_to_string(&dbg_out)
        .unwrap_or_default()
        .contains("1234567")
    {
        if let Some(status) = dbg_child.try_wait().expect("poll debugger") {
            let _ = node_child.kill();
            let _ = node_child.wait();
            panic!(
                "microscope exited before hitting JS breakpoint: {status}\n{}",
                std::fs::read_to_string(&dbg_out).unwrap_or_default()
            );
        }
        assert!(
            std::time::Instant::now() < deadline,
            "microscope never connected and hit JS breakpoint"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await; // sleep-ok: poll
    }

    std::fs::write(&go, "ok").expect("write go");
    wait_for_file(
        &resumed,
        Some(&mut dbg_child),
        Some(&mut node_child),
        "resumed after delete",
    )
    .await;

    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(dbg_child.id()).expect("debugger pid")),
        nix::sys::signal::Signal::SIGKILL,
    )
    .expect("SIGKILL debugger");
    let _ = dbg_child.wait();

    std::fs::write(&done, "ok").expect("write done");
    let deadline = std::time::Instant::now() + crate::support::DEADLINE;
    let status = loop {
        if let Some(status) = node_child.try_wait().expect("poll node") {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "attached node hung after debugger SIGKILL"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await; // sleep-ok: poll
    };
    assert!(
        status.success(),
        "attached node died after debugger SIGKILL (expected clean exit 0, got {status:?})"
    );
}

#[tokio::test]
async fn attaching_with_occupied_inspector_port_fails_fast() {
    let entry = "24";
    let occupier = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupying listener");
    let port = occupier.local_addr().expect("occupier addr").port();

    let mut child = ExternalProcess::spawn_command(
        Command::new(node::node(entry))
            .arg(format!("--inspect-port={port}"))
            .arg(node::fixture(FIXTURE))
            .env_clear(),
    );
    let debugger = Debugger::attach(child.process_id())
        .await
        .expect("attach node");
    let mut scenario = Scenario::attached(format!("node {entry} occupied port {port}"), debugger);
    scenario
        .operation(
            "add pending JS breakpoint",
            scenario.handle().add_breakpoint_with(
                BreakpointSpec::Source {
                    path: node::fixture(FIXTURE),
                    line: LineNumber::new(u64::from(SERVED)).expect("a line"),
                },
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            ),
        )
        .await;

    let running = scenario.start_resuming().await;
    let stop = tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("occupied inspector port must fail fast, not hang")
        .expect("run task")
        .expect("run");

    match stop {
        StopReason::RuntimeEvent { description } => {
            assert!(
                description.contains(&port.to_string())
                    && description.contains("--inspect-port=0")
                    && description.contains("--inspect=127.0.0.1:0"),
                "unexpected runtime event description: {description}"
            );
        }
        other => panic!("expected StopReason::RuntimeEvent on occupied port, got {other:?}"),
    }

    let snapshot = scenario.snapshot().await;
    let reason = &snapshot.breakpoints[0].pending_locations[0].reason;
    assert!(
        reason.contains(&port.to_string()) && reason.contains("--inspect-port=0"),
        "unexpected pending breakpoint reason: {reason}"
    );

    scenario.shutdown().await;
    drop(occupier);
    child.release();
    assert!(
        child.wait().success(),
        "node should exit cleanly after fast-failing attach"
    );
}

#[tokio::test]
async fn attaching_to_busy_synchronous_node_waits_and_closes_inspector() {
    let entry = "26";
    let scratch = ScratchDir::new("node-attach-busy-js");
    let script = scratch.path().join("blocked.cjs");
    let ready = scratch.path().join("ready");
    std::fs::write(
        &script,
        format!(
            concat!(
                "const fs = require('fs');\n",
                "setImmediate(() => {{\n",
                "  fs.writeFileSync({:?}, 'busy');\n",
                "  const end = Date.now() + 2600;\n",
                "  while (Date.now() < end) {{}}\n",
                "  setInterval(() => tick(), 50);\n", // sleep-ok: workload
                "}});\n",
                "function tick() {{\n",
                "  return 42;\n",
                "}}\n",
                "setTimeout(() => process.exit(0), 15000);\n", // sleep-ok: deadline
            ),
            ready.display().to_string(),
        ),
    )
    .expect("write blocked.cjs");

    // Pick a free ephemeral port so the test never collides with 9229 or parallel runs.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe free port");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);

    let mut child = Command::new(node::node(entry))
        .arg(format!("--inspect-port={port}"))
        .arg(&script)
        .env_clear()
        .spawn()
        .expect("spawn busy node");
    let pid = microscope::ProcessId::new(u64::from(child.id()));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "busy node never entered synchronous loop"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await; // sleep-ok: poll
    }

    let debugger = Debugger::attach(pid).await.expect("attach busy node");
    let mut scenario = Scenario::attached(format!("node {entry} busy js port {port}"), debugger);
    scenario
        .operation(
            "add breakpoint",
            scenario.handle().add_breakpoint_with(
                BreakpointSpec::Source {
                    path: script.clone(),
                    line: LineNumber::new(9).expect("line 9"),
                },
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            ),
        )
        .await;

    let reason = scenario.resume_to_stop().await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "busy synchronous JS must wait for event loop and hit breakpoint without false port error, got {reason:?}"
    );
    scenario.shutdown().await;

    // Verify Node closes the inspector port after detach rather than leaving it open.
    let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let closed = loop {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            break true;
        }
        if std::time::Instant::now() >= close_deadline {
            break false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    };
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        closed,
        "inspector port {port} was left open after detaching from busy Node"
    );
}

async fn wait_for_tracer_state(pid: u32, attached: bool, label: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let is_attached = status
            .lines()
            .find_map(|line| line.strip_prefix("TracerPid:"))
            .is_some_and(|rest| rest.trim() != "0");
        if is_attached == attached {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{label}: TracerPid did not reach attached={attached}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    }
}

async fn check_sigkill_dns_survival(
    entry: &str,
    script: &std::path::Path,
    scratch: &std::path::Path,
) {
    let trigger = scratch.join(format!("go-{entry}"));
    let stderr_path = scratch.join(format!("stderr-{entry}"));
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut node_child = Command::new(node::node(entry))
        .arg("--inspect-port=0")
        .arg(script)
        .arg(&trigger)
        .env_clear()
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn dns node");
    let node_pid = node_child.id();

    let dbg_out_path = scratch.join(format!("dbg-out-{entry}"));
    let dbg_out_file = std::fs::File::create(&dbg_out_path).expect("create dbg out file");
    let mut dbg_child = Command::new(env!("CARGO_BIN_EXE_microscope"))
        .args(["debug", "--no-config", "--batch", "-p"])
        .arg(node_pid.to_string())
        .args(["-e", "break dns.cjs:4", "-e", "continue", "-e", "continue"])
        .stdout(Stdio::from(dbg_out_file))
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn microscope debug");

    wait_for_tracer_state(node_pid, true, &format!("node {entry} attach")).await;

    // Wait for a JS breakpoint hit (proving the inspector connected and disarmed
    // `GetTargetIds` via its internal stop before we send SIGKILL to the debugger).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let dbg_out = std::fs::read_to_string(&dbg_out_path).unwrap_or_default();
        if dbg_out.contains("stopped at breakpoint") {
            break;
        }
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        assert!(
            std::time::Instant::now() < deadline,
            "node {entry}: debugger never hit JS breakpoint after attach; dbg_out:\n{dbg_out}\nstderr:\n{stderr}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    }

    let _ = dbg_child.kill();
    let _ = dbg_child.wait();
    wait_for_tracer_state(node_pid, false, &format!("node {entry} detach")).await;

    // Trigger DNS lookup (`dlopen` + `_dl_debug_state`); Node must survive and exit 0.
    std::fs::write(&trigger, "go").expect("write trigger");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = node_child.try_wait().expect("poll node exit") {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node {entry}: timed out waiting for dns lookup exit after SIGKILL"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await; // sleep-ok: poll
    };
    assert!(
        status.success(),
        "node {entry}: died after debugger SIGKILL + DNS dlopen: {status:?}"
    );
}

#[tokio::test]
async fn attached_node_survives_debugger_sigkill_and_dns_dlopen() {
    let scratch = ScratchDir::new("node-attach-sigkill-dns");
    let script = scratch.path().join("dns.cjs");
    std::fs::write(
        &script,
        concat!(
            "const fs = require('fs');\n",
            "const go = process.argv[2];\n",
            "const timer = setInterval(() => {\n",
            "  if (!fs.existsSync(go)) return;\n",
            "  clearInterval(timer);\n",
            "  require('dns').lookup('nonexistent.invalid', () => {\n",
            "    process.exit(0);\n",
            "  });\n",
            "}, 25);\n",
        ),
    )
    .expect("write dns.cjs");

    for entry in crate::session::LINES {
        check_sigkill_dns_survival(entry, &script, scratch.path()).await;
    }
}
