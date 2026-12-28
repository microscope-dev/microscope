//! End-to-end telemetry CLI integration tests (`microscope run`, `sql`, `traces`, `schema`,
//! and live UDS querying over `query.sock`).

use std::{
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;

fn microscope_bin() -> PathBuf {
    crate::support::microscope_bin()
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::fill(&mut rand_bytes);
    let dir = std::env::temp_dir().join(format!(
        "microscope-e2e-{prefix}-{}-{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        rand_bytes[0],
        rand_bytes[1],
        rand_bytes[2],
        rand_bytes[3]
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn load_schema(filename: &str) -> jsonschema::Validator {
    let path = repo_root().join("schemas").join(filename);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read schema {}: {e}", path.display()));
    let schema: Value = serde_json::from_str(&raw).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn validate_schema(validator: &jsonschema::Validator, value: &Value, context: &str) {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "schema validation failed for {context}:\n{}\nvalue: {}",
        errors.join("\n"),
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}

#[test]
fn shared_sql_catalog_matches_cli_schema() {
    use microscope_sql::{TableName, catalog::schema_output};

    let validator = load_schema("schema-output.schema.json");
    let full = serde_json::to_value(schema_output::<Value>(None, Vec::new())).unwrap();
    validate_schema(&validator, &full, "static catalog");
    assert_eq!(full["live_attributes"], serde_json::json!([]));
    let attributes = vec![serde_json::json!({"key":"region"})];
    let logs =
        serde_json::to_value(schema_output(Some(TableName::Logs), attributes.clone())).unwrap();
    validate_schema(&validator, &logs, "filtered catalog");
    assert_eq!(logs["live_attributes"], Value::Array(attributes));
    assert_eq!(logs["tables"].as_array().unwrap().len(), 1);
    assert_eq!(logs["tables"][0]["name"], "logs");
    let columns = logs["tables"][0]["columns"].as_array().unwrap();
    assert!(
        columns
            .iter()
            .any(|c| c["name"] == "attrs" && c["type"] == "map<string,string>")
    );
    let examples = logs["examples"].as_array().unwrap();
    assert!(!examples.is_empty());
    assert!(
        examples
            .iter()
            .all(|ex| ex["sql"].as_str().unwrap().contains("logs"))
    );
}

#[test]
fn checkout_dashboard_recording() {
    const TRACE: &str = "0123456789abcdef0123456789abcdef";
    let scratch = unique_temp_dir("checkout");
    let run = scratch.join("request");
    let other = scratch.join("unrelated");
    for dir in [&run, &other] {
        let out = Command::new(microscope_bin())
            .args(["run", "-o"])
            .arg(dir)
            .args([
                "--",
                "python3",
                "-B",
                "tests/fixtures/telemetry/python/checkout.py",
            ])
            .args((dir == &other).then_some("--unrelated"))
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .output()
            .unwrap();
        assert!(
            out.status.success() && dir.join("profile.usprof").is_file(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let query = |dir: &Path, command: &str, arg: &str, code| {
        let out = Command::new(microscope_bin())
            .args([command, arg, "--format", "json", "--run"])
            .arg(dir)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        if command == "sql" {
            assert_eq!(result["truncated"], false);
        }
        result
    };
    let metrics = "SELECT unit, value FROM metrics WHERE name = 'checkout.latency_ms' AND service = 'checkout' AND env = 'staging' ORDER BY ts";
    assert_eq!(
        query(&run, "sql", metrics, 0)["rows"],
        serde_json::json!([
            {"unit":"ms", "value":0.0}, {"unit":"ms", "value":25.0}, {"unit":"ms", "value":400.0}
        ])
    );
    assert_eq!(
        query(&other, "sql", metrics, 3)["rows"],
        serde_json::json!([])
    );

    check_checkout_filters(&run);

    let trace = query(&run, "traces", TRACE, 0);
    let start = trace["spans"][0]["ts_ns"].as_i64().unwrap();
    assert_eq!(trace["span_count"], 4);
    for (i, (service, name, offset, duration, status)) in [
        ("checkout", "POST /checkout", 0, 400, "ok"),
        ("checkout", "charge", 20, 200, "error"),
        ("inventory", "reserve", 40, 280, "ok"),
        ("checkout", "charge retry", 240, 100, "ok"),
    ]
    .into_iter()
    .enumerate()
    {
        let span = &trace["spans"][i];
        assert_eq!(span["service"], service);
        assert_eq!(span["name"], name);
        assert_eq!(span["span_id"], format!("{:016x}", i + 1));
        assert_eq!(span["parent_id"], format!("{:016x}", usize::from(i != 0)));
        assert_eq!(span["ts_ns"], start + offset * 1_000_000);
        assert_eq!(span["duration_ns"], duration * 1_000_000);
        assert_eq!(span["status"], status);
    }
    let logs = query(
        &run,
        "sql",
        "SELECT ts, body, trace_id, span_id FROM logs WHERE service = 'checkout' AND env = 'staging' ORDER BY ts, trace_id",
        0,
    );
    let rows = logs["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for (pair, offset) in rows.as_chunks::<2>().0.iter().zip([218, 219]) {
        for row in pair {
            assert_eq!(row["body"], "charge timed out; retrying");
            assert_eq!(row["ts"], start + offset * 1_000_000);
        }
        assert_eq!(pair[0]["trace_id"], "00000000000000000000000000000000");
        assert_eq!(pair[0]["span_id"], "0000000000000000");
        assert_eq!(pair[1]["trace_id"], TRACE);
        assert_eq!(pair[1]["span_id"], "0000000000000002");
    }
    assert_eq!(trace["log_count"], 2);
    check_checkout_samples(&run, &trace, start);
    std::fs::remove_dir_all(scratch).unwrap();
}

fn check_checkout_filters(run: &Path) {
    for (environment, expected) in [("staging", 1), ("production", 0)] {
        let out = Command::new(microscope_bin())
            .args(["sql", "--run"])
            .arg(run)
            .args([
                "--format",
                "json",
                "--service=inventory",
                "--environment",
                environment,
                "--",
                "SELECT count(*) AS n FROM spans",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["rows"][0]["n"], expected);
    }
}

fn check_checkout_samples(run: &Path, trace: &Value, start: i64) {
    use microscope_data::capture::file;
    let bytes = std::fs::read(run.join("profile.usprof")).unwrap();
    let read = file::read(&bytes).unwrap();
    assert!(!read.truncated);
    assert!(file::read(&bytes[..bytes.len() - 1]).unwrap().truncated);
    let cap = read.capture;
    let mut leaves = std::collections::BTreeMap::new();
    for sample in &cap.samples {
        if !(start..start + 400_000_000).contains(&sample.time) {
            continue;
        }
        let frame = cap.stacks.frame[sample.stack as usize];
        let leaf = cap
            .frame_lines(frame)
            .first()
            .map(|line| cap.string(cap.functions.name[line.function as usize]))
            .filter(|s| !s.is_empty())
            .unwrap_or("<unknown>");
        let entry = leaves.entry(leaf).or_insert((0_u64, 0_u64));
        entry.0 += 1;
        entry.1 += sample.weight;
    }
    assert!(!leaves.is_empty());
    let hotspots = trace["profile_samples"].as_array().unwrap();
    assert_eq!(hotspots.len(), leaves.len().min(20));
    for hotspot in hotspots {
        let (count, weight) = leaves
            .remove(hotspot["function"].as_str().unwrap())
            .unwrap();
        assert_eq!(hotspot["samples"], count);
        assert_eq!(hotspot["weight"], weight);
    }
}

#[test]
fn live_query_over_query_sock_while_microscope_run_is_running() {
    let root = repo_root().join("tests/fixtures/telemetry");
    let scratch = unique_temp_dir("live-run");
    let run_dir = scratch.join("run-live");

    let mut child = Command::new(microscope_bin())
        .args([
            "run",
            "--collect",
            "logs,metrics,traces,output",
            "-o",
            &run_dir.display().to_string(),
            "--",
            "python3",
            &root.join("python/app.py").display().to_string(),
        ])
        .env("OTEL_SERVICE_NAME", "live-python")
        .env("FIXTURE_WAIT_STDIN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let sock_path = run_dir.join("query.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock_path.exists() && UnixStream::connect(&sock_path).is_ok() {
            break;
        }
        // sleep-ok: poll
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        sock_path.exists(),
        "query.sock never appeared at {}",
        sock_path.display()
    );

    let run_arg = run_dir.display().to_string();
    let mut saw_live_span = false;
    while Instant::now() < deadline {
        let out = Command::new(microscope_bin())
            .args(["traces", "--run", &run_arg, "--errors", "--format", "json"])
            .output()
            .unwrap();
        if out.status.code() == Some(0)
            && !serde_json::from_slice::<Value>(&out.stdout).unwrap()["rows"]
                .as_array()
                .unwrap()
                .is_empty()
        {
            saw_live_span = true;
            break;
        }
        // sleep-ok: poll
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_live_span,
        "live query via query.sock never observed the fixture's error span"
    );

    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(!sock_path.exists());

    let post_out = Command::new(microscope_bin())
        .args([
            "sql",
            "--run",
            &run_dir.display().to_string(),
            "--format",
            "json",
            "SELECT count(*) AS n FROM logs",
        ])
        .output()
        .unwrap();
    assert_eq!(post_out.status.code(), Some(0));

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn run_passes_output_through_unchanged_and_at_once() {
    use std::io::Read as _;

    let scratch = unique_temp_dir("run-bytes");
    let run_dir = scratch.join("run").display().to_string();
    let input = scratch.join("input");
    let bytes = b"before\ncaf\xe9\nafter\r\nno newline \xff";
    std::fs::write(&input, bytes).unwrap();

    let mut run = Command::new(microscope_bin())
        .args(["run", "--collect", "output", "-o", &run_dir, "--"])
        .args(["sh", "-c", r#"cat "$0" && cat "$0" >&2 && timeout 5 cat"#])
        .arg(&input)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The program still waits on stdin, so its last line has no end yet.
    let mut stdout = vec![0; bytes.len()];
    run.stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut stdout)
        .unwrap();
    assert_eq!(stdout, bytes);

    let run = run.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        run.stderr.windows(bytes.len()).any(|part| part == bytes),
        "stderr: {stderr}"
    );

    let logs = Command::new(microscope_bin())
        .args(["sql", "--run", &run_dir, "--format", "json"])
        .arg("SELECT body, count(*) AS n FROM logs GROUP BY body ORDER BY body")
        .output()
        .unwrap();
    let logs: Value = serde_json::from_slice(&logs.stdout).unwrap();
    assert_eq!(
        logs["rows"],
        serde_json::json!([
            {"body": "after", "n": 2},
            {"body": "before", "n": 2},
            {"body": "caf\u{fffd}", "n": 2},
            {"body": "no newline \u{fffd}", "n": 2},
        ])
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn schema_exits_cleanly_on_broken_pipe() {
    use std::io::Read as _;

    for format in ["json", "table"] {
        let mut child = Command::new(microscope_bin())
            .args(["sql", "schema", "--format", format])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stdout = child.stdout.take().unwrap();
        let mut buf = [0u8; 16];
        let _ = stdout.read(&mut buf);
        // Close the read end immediately so subsequent writes hit EPIPE.
        drop(stdout);

        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        let status = child.wait().unwrap();
        assert_eq!(
            status.code(),
            Some(0),
            "format={format} failed with status={status}, stderr={stderr:?}"
        );
        assert!(
            stderr.is_empty(),
            "format={format} wrote unexpected stderr: {stderr:?}"
        );
    }
}

#[test]
fn run_missing_or_non_executable_program_exits_127_without_panicking() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = unique_temp_dir("run-missing");
    let non_exec = scratch.join("not-executable.sh");
    std::fs::write(&non_exec, "#!/bin/sh\necho should-not-run\n").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

    let missing_prog = "nosuchprog_microscope_bug30_missing";
    let non_exec_str = non_exec.display().to_string();

    let cases: &[(&str, &[&str], &str)] = &[
        ("missing-default", &[], missing_prog),
        ("missing-logs", &["--collect", "logs"], missing_prog),
        ("nonexec-default", &[], &non_exec_str),
        ("nonexec-logs", &["--collect", "logs"], &non_exec_str),
    ];

    for (name, extra_args, program) in cases {
        let run_dir = scratch.join(name);
        let output = Command::new(microscope_bin())
            .arg("run")
            .args(*extra_args)
            .args(["-o", &run_dir.display().to_string(), "--", program])
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("failed to invoke microscope run for {name}: {e}"));

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(127),
            "case={name}: expected exit 127, got {:?}, stderr:\n{stderr}",
            output.status.code()
        );
        assert!(
            stderr.contains(program),
            "case={name}: expected stderr to name '{program}', got:\n{stderr}"
        );
        assert!(
            !stderr.contains("panicked")
                && !stderr.contains("Cannot start a runtime from within a runtime")
                && !stderr.contains("Cannot drop a runtime"),
            "case={name}: unexpected panic in stderr:\n{stderr}"
        );
        assert!(
            !run_dir.join("query.sock").exists(),
            "case={name}: query.sock leaked after launch error"
        );
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn metrics_cli_displays_histogram_count_sum_quantiles_and_explain() {
    let scratch = unique_temp_dir("metrics-hist-cli");
    let run_dir = scratch.join("run");

    // Emit an explicit-bucket OTLP JSON histogram via `microscope run` and query it back.
    let py_script = r#"
import json, os, time, urllib.request
now_ns = str(time.time_ns())
payload = {
  "resourceMetrics": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "web"}}]},
    "scopeMetrics": [{
      "metrics": [{
        "name": "http.server.request.duration",
        "unit": "ms",
        "histogram": {
          "aggregationTemporality": 1,
          "dataPoints": [{
            "timeUnixNano": now_ns,
            "count": "50",
            "sum": 1250.0,
            "explicitBounds": [5.0, 25.0, 100.0],
            "bucketCounts": ["10", "25", "10", "5"]
          }]
        }
      }]
    }]
  }]
}
ep = os.environ["OTEL_EXPORTER_OTLP_ENDPOINT"].rstrip("/") + "/v1/metrics"
req = urllib.request.Request(ep, data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=5) as resp:
    assert resp.status == 200, resp.status
"#;

    let run_out = Command::new(microscope_bin())
        .args(["run", "--collect", "metrics", "-o"])
        .arg(&run_dir)
        .args(["--", "python3", "-c", py_script])
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "microscope run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_stderr.contains("microscope run summary:"),
        "expected end-of-run summary in stderr:\n{run_stderr}"
    );

    let out = Command::new(microscope_bin())
        .args([
            "metrics",
            "http.server.request.duration",
            "--format",
            "json",
            "--run",
        ])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["table"], "histograms");
    let rows = payload["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["count"], 50);
    assert_eq!(rows[0]["sum"], 1250.0);
    assert!(rows[0]["p50"].as_f64().unwrap() > 0.0);
    assert!(rows[0]["p95"].as_f64().unwrap() >= rows[0]["p50"].as_f64().unwrap());
    assert!(rows[0]["p99"].as_f64().unwrap() >= rows[0]["p95"].as_f64().unwrap());

    let explain = Command::new(microscope_bin())
        .args([
            "metrics",
            "http.server.request.duration",
            "--explain",
            "--format",
            "json",
            "--run",
        ])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert_eq!(explain.status.code(), Some(0));
    let exp_json: Value = serde_json::from_slice(&explain.stdout).unwrap();
    assert_eq!(exp_json["table"], "histograms");
    assert!(
        exp_json["sql"]
            .as_str()
            .unwrap()
            .contains("FROM histograms"),
        "{exp_json}"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn run_unbuffers_python_stdout_by_default_and_respects_user_override() {
    use std::io::{BufRead as _, BufReader};

    let scratch = unique_temp_dir("python-unbuffered");
    let run_dir = scratch.join("unbuffered");

    // Child prints without flush and then blocks on stdin; without PYTHONUNBUFFERED=1,
    // Python block-buffers stdout on a pipe so the line never arrives while running.
    let mut child = Command::new(microscope_bin())
        .args(["run", "--collect", "output", "-o"])
        .arg(&run_dir)
        .args([
            "--",
            "python3",
            "-c",
            "import sys; print('tick 0'); sys.stdin.read(1)",
        ])
        .env_remove("PYTHONUNBUFFERED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let mut buf = BufReader::new(stdout);
        let _ = buf.read_line(&mut line);
        let _ = tx.send(line);
    });

    let got = rx.recv_timeout(Duration::from_secs(3));
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    let _ = reader.join();

    let line = got.expect("python print() should stream immediately under `microscope run`");
    assert_eq!(line.trim(), "tick 0");
    assert!(status.success());

    // Respect explicit PYTHONUNBUFFERED in the caller's environment and via --env.
    for (name, extra_args, env_val) in [
        ("caller-env", &[][..], Some("0")),
        ("cli-env", &["--env", "PYTHONUNBUFFERED=0"][..], None),
    ] {
        let dir = scratch.join(name);
        let mut cmd = Command::new(microscope_bin());
        cmd.args(["run", "--collect", "output", "-o"])
            .arg(&dir)
            .args(extra_args)
            .args([
                "--",
                "python3",
                "-c",
                "import os; print(os.environ.get('PYTHONUNBUFFERED', ''), flush=True)",
            ]);
        if let Some(val) = env_val {
            cmd.env("PYTHONUNBUFFERED", val);
        } else {
            cmd.env_remove("PYTHONUNBUFFERED");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0");
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
#[expect(clippy::too_many_lines)]
fn run_record_and_debug_batch_preserve_exit_codes_and_signal_status() {
    let scratch = unique_temp_dir("exit-status");

    // 1. `microscope run`: normal non-zero exit + signals (SIGTERM, SIGKILL, SIGSEGV) + meta.json.
    let exit3_dir = scratch.join("run-exit3");
    let out = Command::new(microscope_bin())
        .args(["run", "--collect", "output", "-o"])
        .arg(&exit3_dir)
        .args(["--", "sh", "-c", "exit 3"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let meta: Value =
        serde_json::from_slice(&std::fs::read(exit3_dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["exit_code"], 3);
    assert_eq!(meta["signal"], Value::Null);

    for (name, sig_num, py_sig) in [
        ("sigterm", 15, "SIGTERM"),
        ("sigkill", 9, "SIGKILL"),
        ("sigsegv", 11, "SIGSEGV"),
    ] {
        let dir = scratch.join(format!("run-{name}"));
        let out = Command::new(microscope_bin())
            .args(["run", "--collect", "output", "-o"])
            .arg(&dir)
            .args([
                "--",
                "python3",
                "-c",
                &format!("import os, signal; os.kill(os.getpid(), signal.{py_sig})"),
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(128 + sig_num),
            "microscope run on {py_sig} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let meta: Value =
            serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["exit_code"], Value::Null, "{name} meta: {meta}");
        assert_eq!(meta["signal"], sig_num, "{name} meta: {meta}");
    }

    // 2. `microscope record`: normal exit 3 and signals return 128 + signal.
    for (name, expected, script) in [
        ("exit3", 3, "import sys; sys.exit(3)"),
        (
            "sigterm",
            128 + 15,
            "import os, signal; os.kill(os.getpid(), signal.SIGTERM)",
        ),
        (
            "sigkill",
            128 + 9,
            "import os, signal; os.kill(os.getpid(), signal.SIGKILL)",
        ),
    ] {
        let prof = scratch.join(format!("rec-{name}.usprof"));
        let out = Command::new(microscope_bin())
            .args(["record", "--syscalls", "off", "-o"])
            .arg(&prof)
            .args(["--", "python3", "-c", script])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(expected),
            "microscope record ({name}) stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 3. `microscope debug --batch`: normal exit 3 and signals return exit code / 128 + signal.
    for (name, expected, handle_arg, script) in [
        ("exit3", 3, None, "import sys; sys.exit(3)"),
        (
            "sigterm",
            128 + 15,
            Some("handle SIGTERM nostop"),
            "import os, signal; os.kill(os.getpid(), signal.SIGTERM)",
        ),
        (
            "sigkill",
            128 + 9,
            Some("handle SIGKILL nostop"),
            "import os, signal; os.kill(os.getpid(), signal.SIGKILL)",
        ),
    ] {
        let mut cmd = Command::new(microscope_bin());
        cmd.args(["debug", "--batch", "--no-config"]);
        if let Some(h) = handle_arg {
            cmd.args(["-e", h]);
        }
        let out = cmd
            .args(["-e", "run", "python3", "--", "-c", script])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(expected),
            "microscope debug --batch ({name}) stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
#[expect(clippy::too_many_lines)]
fn run_ctrlc_lets_child_clean_up_and_second_ctrlc_sends_sigterm() {
    let scratch = unique_temp_dir("ctrlc");
    let signals_script = scratch.join("signals_seen.py");
    std::fs::write(
        &signals_script,
        r#"import signal, time
seen = []
for s in (signal.SIGINT, signal.SIGTERM):
    signal.signal(s, lambda n, f: seen.append(signal.Signals(n).name))
print("ready", flush=True)
end = time.time() + 1.0
while time.time() < end:
    time.sleep(0.05)  # sleep-ok: workload
print("SEEN=" + ",".join(seen), flush=True)
"#,
    )
    .unwrap();

    let cleanup_script = scratch.join("ctrlc_cleanup.py");
    std::fs::write(
        &cleanup_script,
        r#"import asyncio, sys
async def main():
    print("ready", flush=True)
    try:
        await asyncio.sleep(60)  # sleep-ok: parked
    finally:
        print("cleanup started", flush=True)
        await asyncio.sleep(0.3)  # sleep-ok: workload
        print("cleanup finished", flush=True)
try:
    asyncio.run(main())
except KeyboardInterrupt:
    print("bye", flush=True)
    sys.exit(3)
"#,
    )
    .unwrap();

    let ignore_int_script = scratch.join("ignore_int.py");
    std::fs::write(
        &ignore_int_script,
        r#"import signal, time
signal.signal(signal.SIGINT, signal.SIG_IGN)
print("ready", flush=True)
time.sleep(60)  # sleep-ok: parked
"#,
    )
    .unwrap();

    let pty_driver = r#"import os, pty, select, signal, sys, time
presses = int(sys.argv[1])
argv = sys.argv[2:]
pid, fd = pty.fork()
if pid == 0:
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    os.execvp(argv[0], argv)
buf = b""
sent = 0
deadline = time.time() + 15
t0 = None
while time.time() < deadline:
    r, _, _ = select.select([fd], [], [], 0.05)
    if r:
        try:
            d = os.read(fd, 65536)
        except OSError:
            break
        if not d:
            break
        buf += d
    if sent < presses and b"ready" in buf and (t0 is None or time.time() - t0 > 0.25):
        if t0 is None:
            time.sleep(0.15)  # sleep-ok: race
        os.write(fd, b"\x03")
        sent += 1
        t0 = time.time()
_, st = os.waitpid(pid, 0)
sys.stdout.write(buf.decode(errors="replace").replace("\r\n", "\n"))
code = 128 + os.WTERMSIG(st) if os.WIFSIGNALED(st) else os.WEXITSTATUS(st)
sys.exit(code)
"#;

    let run_pty = |name: &str, presses: &str, script: &Path| {
        let dir = scratch.join(name);
        Command::new("python3")
            .args(["-c", pty_driver, presses])
            .arg(microscope_bin())
            .args(["run", "--collect", "output", "-o"])
            .arg(&dir)
            .args(["--", "python3"])
            .arg(script)
            .output()
            .unwrap()
    };

    // 1. One Ctrl-C delivers only SIGINT (no extra SIGTERM).
    let out1 = run_pty("signals", "1", &signals_script);
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert_eq!(out1.status.code(), Some(0), "stdout:\n{stdout1}");
    assert!(
        stdout1.contains("SEEN=SIGINT\n"),
        "expected only SIGINT on first Ctrl-C, got:\n{stdout1}"
    );

    // 2. One Ctrl-C lets async finally cleanup complete and propagates exit 3.
    let out2 = run_pty("cleanup", "1", &cleanup_script);
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert_eq!(
        out2.status.code(),
        Some(3),
        "expected exit 3 after cleanup, got {:?}\nstdout:\n{stdout2}",
        out2.status.code()
    );
    assert!(stdout2.contains("cleanup started"), "{stdout2}");
    assert!(stdout2.contains("cleanup finished"), "{stdout2}");
    assert!(stdout2.contains("bye"), "{stdout2}");

    // 3. Two Ctrl-Cs escalate to SIGTERM (exit 143) even when child ignores SIGINT.
    let out3 = run_pty("double-ctrlc", "2", &ignore_int_script);
    let stdout3 = String::from_utf8_lossy(&out3.stdout);
    assert_eq!(
        out3.status.code(),
        Some(128 + 15),
        "expected SIGTERM (143) on second Ctrl-C, got {:?}\nstdout:\n{stdout3}",
        out3.status.code()
    );

    // 4. Non-TTY SIGINT sent to `microscope run` forwards SIGINT (not SIGTERM) to child.
    let nontty_dir = scratch.join("nontty");
    let mut child = Command::new(microscope_bin())
        .args(["run", "--collect", "output", "-o"])
        .arg(&nontty_dir)
        .args(["--", "python3"])
        .arg(&cleanup_script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        use std::io::{BufRead as _, BufReader};
        let mut all = String::new();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.trim() == "ready" {
                let _ = tx.send(());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("child prints ready");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap()),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    let status = child.wait().unwrap();
    let out4 = reader.join().unwrap();
    assert_eq!(status.code(), Some(3), "non-TTY SIGINT stdout:\n{out4}");
    assert!(out4.contains("cleanup finished"), "{out4}");

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
#[expect(clippy::too_many_lines)]
fn run_parses_python_log_levels_joins_tracebacks_and_leaves_unleveled_stderr_unspecified() {
    let scratch = unique_temp_dir("log-levels");
    let run_dir = scratch.join("run");
    let script = r#"import json, logging, sys
logging.basicConfig(level=logging.DEBUG)
log = logging.getLogger("shop")
for level in ("debug", "info", "warning", "error", "critical"):
    getattr(log, level)(f"a {level} message")
print("plain stderr note", file=sys.stderr, flush=True)
print("plain stdout note", flush=True)
print("[2026-12-27 10:00:00 +0000] [1234] [INFO] Starting gunicorn", file=sys.stderr, flush=True)
print("2026-12-27 10:00:00,123 - shop - WARNING - slow query", file=sys.stderr, flush=True)
print(json.dumps({"event": "order placed", "level": "warning", "order_id": 7}), flush=True)
print(json.dumps({"message": "json logger warn", "levelname": "WARNING", "name": "shop"}), flush=True)
print(json.dumps({"text": "x", "record": {"level": {"name": "ERROR", "no": 40}, "message": "from loguru"}}), flush=True)
try:
    {}["missing"]
except KeyError:
    log.exception("lookup failed")
"#;

    let run_out = Command::new(microscope_bin())
        .args(["run", "--collect", "logs,output", "-o"])
        .arg(&run_dir)
        .args(["--", "python3", "-c", script])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let all_out = Command::new(microscope_bin())
        .args([
            "sql",
            "--run",
            &run_dir.display().to_string(),
            "--format",
            "json",
            "SELECT severity, attrs['log.iostream'] AS stream, body FROM logs ORDER BY ts",
        ])
        .output()
        .unwrap();
    assert_eq!(all_out.status.code(), Some(0));
    let all_rows = serde_json::from_slice::<Value>(&all_out.stdout).unwrap()["rows"]
        .as_array()
        .unwrap()
        .clone();

    let find_sev = |needle: &str| {
        all_rows
            .iter()
            .find(|r| r["body"].as_str().unwrap_or("").contains(needle))
            .unwrap_or_else(|| panic!("missing row containing {needle:?} in {all_rows:?}"))
            ["severity"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    assert_eq!(find_sev("DEBUG:shop:a debug message"), "debug");
    assert_eq!(find_sev("INFO:shop:a info message"), "info");
    assert_eq!(find_sev("WARNING:shop:a warning message"), "warn");
    assert_eq!(find_sev("ERROR:shop:a error message"), "error");
    assert_eq!(find_sev("CRITICAL:shop:a critical message"), "fatal");
    assert_eq!(find_sev("plain stderr note"), "unspecified");
    assert_eq!(find_sev("plain stdout note"), "unspecified");
    assert_eq!(find_sev("Starting gunicorn"), "info");
    assert_eq!(find_sev("slow query"), "warn");
    assert_eq!(find_sev("order placed"), "warn");
    assert_eq!(find_sev("json logger warn"), "warn");
    assert_eq!(find_sev("from loguru"), "error");

    // Traceback must be joined into one single record with severity=error.
    let tb_rows: Vec<&Value> = all_rows
        .iter()
        .filter(|r| {
            let body = r["body"].as_str().unwrap_or("");
            body.contains("lookup failed")
                || body.contains("Traceback (most recent call last):")
                || body.contains("KeyError: 'missing'")
        })
        .collect();
    assert_eq!(
        tb_rows.len(),
        1,
        "expected traceback to be joined into 1 log record, got: {tb_rows:#?}"
    );
    let tb_body = tb_rows[0]["body"].as_str().unwrap();
    assert_eq!(tb_rows[0]["severity"], "error");
    assert!(tb_body.contains("ERROR:shop:lookup failed"), "{tb_body}");
    assert!(
        tb_body.contains("Traceback (most recent call last):"),
        "{tb_body}"
    );
    assert!(tb_body.contains("KeyError: 'missing'"), "{tb_body}");

    // `microscope logs --level error` must exclude debug/info/warn/unspecified lines.
    let err_out = Command::new(microscope_bin())
        .args([
            "logs",
            "--run",
            &run_dir.display().to_string(),
            "--level",
            "error",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(err_out.status.code(), Some(0));
    let err_rows = serde_json::from_slice::<Value>(&err_out.stdout).unwrap()["rows"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        err_rows.len(),
        4,
        "expected only ERROR, CRITICAL, loguru ERROR, and joined traceback, got: {err_rows:#?}"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn a_run_that_panics_in_rust_records_one_error_with_its_message() {
    let scratch = unique_temp_dir("rust-panic");
    let run_dir = scratch.join("run");
    let run_out = Command::new(microscope_bin())
        .args(["run", "--collect", "logs,output", "-o"])
        .arg(&run_dir)
        .args(["--", "sh", "-c", "printf x | \"$0\""])
        .arg(crate::support::Scenario::fixture("caught-rust"))
        .output()
        .unwrap();
    assert!(run_out.status.success(), "{run_out:?}");

    let errors = Command::new(microscope_bin())
        .args(["logs", "--level", "error", "--format", "json", "--run"])
        .arg(&run_dir)
        .output()
        .unwrap();
    let errors = serde_json::from_slice::<Value>(&errors.stdout).unwrap();
    let rows = errors["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{errors:#}");
    let body = rows[0]["body"].as_str().unwrap();
    assert!(
        body.starts_with("thread 'main'") && body.lines().count() == 3,
        "{body}"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn run_retries_prometheus_metrics_probe_with_backoff_until_server_answers() {
    let scratch = unique_temp_dir("prom-retry");
    let run_dir = scratch.join("run");
    // Binds and listens immediately (like gunicorn master) but delays accepting
    // HTTP requests for 1.2s so the first /metrics probe times out; retries must
    // discover and scrape the endpoint once the app finishes starting.
    let script = r##"import socket, sys, threading, time
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(8)
print("listening", flush=True)
time.sleep(1.2)  # sleep-ok: workload
stop = threading.Event()
def serve():
    srv.settimeout(0.2)
    body = b"# TYPE shop_requests_total counter\nshop_requests_total 42\n"
    resp = (
        b"HTTP/1.1 200 OK\r\n"
        b"Content-Type: text/plain; version=0.0.4\r\n"
        + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
        + body
    )
    while not stop.is_set():
        try:
            conn, _ = srv.accept()
        except TimeoutError:
            continue
        except OSError:
            break
        try:
            conn.recv(4096)
            conn.sendall(resp)
        finally:
            conn.close()
t = threading.Thread(target=serve, daemon=True)
t.start()
sys.stdin.read(1)
stop.set()
srv.close()
"##;

    let mut child = Command::new(microscope_bin())
        .args(["run", "--collect", "metrics,output", "-o"])
        .arg(&run_dir)
        .args(["--", "python3", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let sock_path = run_dir.join("query.sock");
    let run_arg = run_dir.display().to_string();
    let has_metric = || {
        sock_path.exists() && {
            let out = Command::new(microscope_bin())
                .args(["metrics", "--run", &run_arg, "--format", "json"])
                .output()
                .unwrap();
            out.status.code() == Some(0)
                && String::from_utf8_lossy(&out.stdout).contains("shop_requests_total")
        }
    };
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut scraped = false;
    while Instant::now() < deadline {
        if has_metric() {
            scraped = true;
            break;
        }
        // sleep-ok: poll
        std::thread::sleep(Duration::from_millis(200));
    }

    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success(), "child status: {status:?}");
    assert!(
        scraped,
        "expected `microscope run` to keep retrying /metrics until the server answered"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn traces_command_prints_exception_type_and_message_under_error_span() {
    const TRACE_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let scratch = unique_temp_dir("trace-exception");
    let run_dir = scratch.join("run");

    let py_script = r#"import json, os, time, urllib.request
now_ns = time.time_ns()
payload = {
  "resourceSpans": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "uvicorn"}}]},
    "scopeSpans": [{
      "spans": [
        {
          "traceId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          "spanId": "1111111111111111",
          "name": "GET /raise",
          "kind": 2,
          "startTimeUnixNano": str(now_ns - 5_000_000),
          "endTimeUnixNano": str(now_ns),
          "status": {"code": 2, "message": "PaymentDeclined: payment of 4200 cents declined for moa"},
          "events": [{
            "timeUnixNano": str(now_ns - 1_000_000),
            "name": "exception",
            "attributes": [
              {"key": "exception.type", "value": {"stringValue": "PaymentDeclined"}},
              {"key": "exception.message", "value": {"stringValue": "payment of 4200 cents declined for moa"}}
            ]
          }]
        },
        {
          "traceId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          "spanId": "2222222222222222",
          "parentSpanId": "1111111111111111",
          "name": "charge_card",
          "kind": 3,
          "startTimeUnixNano": str(now_ns - 4_000_000),
          "endTimeUnixNano": str(now_ns - 2_000_000),
          "status": {"code": 2, "message": "gateway timeout"}
        }
      ]
    }]
  }]
}
ep = os.environ["OTEL_EXPORTER_OTLP_ENDPOINT"].rstrip("/") + "/v1/traces"
req = urllib.request.Request(ep, data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=5) as resp:
    assert resp.status == 200, resp.status
"#;

    let run_out = Command::new(microscope_bin())
        .args(["run", "--collect", "traces", "-o"])
        .arg(&run_dir)
        .args(["--", "python3", "-c", py_script])
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "microscope run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let text_out = Command::new(microscope_bin())
        .args(["traces", "--run"])
        .arg(&run_dir)
        .args(["--format", "table", TRACE_ID])
        .output()
        .unwrap();
    assert_eq!(text_out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text.contains("PaymentDeclined: payment of 4200 cents declined for moa"),
        "expected exception type and message under failed span, got:\n{text}"
    );
    assert!(
        text.contains("gateway timeout"),
        "expected status_message under error span without exception event, got:\n{text}"
    );

    let json_out = Command::new(microscope_bin())
        .args(["traces", "--run"])
        .arg(&run_dir)
        .args(["--format", "json", TRACE_ID])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let payload: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(
        payload["spans"][0]["exceptions"][0]["exception_type"],
        "PaymentDeclined"
    );
    assert_eq!(
        payload["spans"][0]["exceptions"][0]["message"],
        "payment of 4200 cents declined for moa"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}
