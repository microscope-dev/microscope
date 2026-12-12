//! End-to-end Phase 7 CLI tests:
//! - Runs all 5 real language fixtures (Python, Node, Go, Java, Rust) under `microscope run`
//! - Queries every run via `microscope sql`, `logs`, `traces`, `trace`, `metrics`, `events`, `schema`
//! - Validates all JSON/NDJSON outputs against checked-in JSON Schemas in `schemas/`
//! - Verifies exact exit codes (0, 3, 1, 2) and live UDS querying while `microscope run` is active.

use std::{
    io::Write as _,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;

const fn microscope_bin() -> &'static str {
    env!("CARGO_BIN_EXE_microscope")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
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
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let schema: Value = serde_json::from_str(&raw).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn validate_schema(validator: &jsonschema::Validator, value: &Value, context: &str) {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "JSON Schema validation failed for {context}:\n{}\npayload:\n{}",
        errors.join("\n"),
        serde_json::to_string_pretty(value).unwrap()
    );
}

#[test]
fn default_run_correlates_child_cpu_samples_with_otlp_spans() {
    let run = unique_temp_dir("profile");
    let out = Command::new(microscope_bin())
        .args(["run", "-o"])
        .arg(&run)
        .args(["--", "python3", "-B", "-c"])
        .arg(
            r"
import os, time
start = time.time_ns()
import app
print(os.getpid())
end = time.process_time() + 0.3
while time.process_time() < end:
    sum(range(10000))
span = dict(traceId=app.TRACE_ID, spanId=app.ROOT_SPAN, name='work',
            startTimeUnixNano=str(start), endTimeUnixNano=str(time.time_ns()))
app.post_otlp('/v1/traces', dict(resourceSpans=[dict(scopeSpans=[dict(spans=[span])])]))
",
        )
        .env(
            "PYTHONPATH",
            repo_root().join("tests/fixtures/telemetry/python"),
        )
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .output()
        .unwrap();
    assert!(
        out.status.success() && run.join("profile.usprof").is_file(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pid: u32 = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let trace = Command::new(microscope_bin())
        .args([
            "trace",
            "11111111111111111111111111111111",
            "--format",
            "json",
            "--run",
        ])
        .arg(&run)
        .output()
        .unwrap();
    assert!(
        trace.status.success(),
        "{}",
        String::from_utf8_lossy(&trace.stderr)
    );
    let view: Value = serde_json::from_slice(&trace.stdout).unwrap();
    assert!(
        view["profile_samples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| { s["tid"] == pid && s["samples"].as_u64().unwrap() > 0 }),
        "{view}"
    );
    std::fs::remove_dir_all(run).unwrap();
}

#[test]
#[allow(clippy::too_many_lines)]
fn all_five_language_fixtures_under_microscope_run_and_all_cli_commands_validate_schemas() {
    let root = repo_root().join("tests/fixtures/telemetry");
    let scratch = unique_temp_dir("five-langs");

    // Compile Go, Java, and Rust fixtures once into scratch.
    let rust_bin = scratch.join("rust-fixture");
    assert!(
        Command::new("rustc")
            .args(["-O", "-o"])
            .arg(&rust_bin)
            .arg(root.join("rust/app.rs"))
            .status()
            .unwrap()
            .success()
    );

    let java_dir = scratch.join("java-classes");
    std::fs::create_dir_all(&java_dir).unwrap();
    assert!(
        Command::new("javac")
            .arg("-d")
            .arg(&java_dir)
            .arg(root.join("java/App.java"))
            .status()
            .unwrap()
            .success()
    );

    let go_bin = scratch.join("go-fixture");
    assert!(
        Command::new("go")
            .args(["build", "-o"])
            .arg(&go_bin)
            .arg(root.join("go/main.go"))
            .status()
            .unwrap()
            .success()
    );

    let fixtures: Vec<(&str, &str, Vec<String>)> = vec![
        (
            "python",
            "11111111111111111111111111111111",
            vec![
                "python3".into(),
                root.join("python/app.py").display().to_string(),
            ],
        ),
        (
            "node",
            "22222222222222222222222222222222",
            vec![
                "node".into(),
                root.join("node/app.mjs").display().to_string(),
            ],
        ),
        (
            "go",
            "33333333333333333333333333333333",
            vec![go_bin.display().to_string()],
        ),
        (
            "java",
            "44444444444444444444444444444444",
            vec![
                "java".into(),
                "-cp".into(),
                java_dir.display().to_string(),
                "App".into(),
            ],
        ),
        (
            "rust",
            "55555555555555555555555555555555",
            vec![rust_bin.display().to_string()],
        ),
    ];

    let meta_schema = load_schema("sql-meta.schema.json");
    let row_schema = load_schema("sql-row.schema.json");
    let json_schema = load_schema("sql-json.schema.json");
    let explain_schema = load_schema("sql-explain.schema.json");
    let trace_schema = load_schema("trace-view.schema.json");
    let schema_out_validator = load_schema("schema-output.schema.json");

    for (lang, trace_id, cmd) in fixtures {
        let run_dir = scratch.join(format!("run-{lang}"));
        let svc = format!("fixture-{lang}");

        // 1. Run fixture under `microscope run` (auto-injecting OTLP/StatsD env vars & capturing stdout!).
        let out = Command::new(microscope_bin())
            .args([
                "run",
                "--collect",
                "logs,metrics,traces,output",
                "-o",
                &run_dir.display().to_string(),
                "--",
            ])
            .args(&cmd)
            .env("OTEL_SERVICE_NAME", &svc)
            .env("FIXTURE_HOLD_MS", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "microscope run failed for {lang}:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(run_dir.join("telemetry.duckdb").exists());
        assert!(run_dir.join("meta.json").exists());
        assert!(!run_dir.join("profile.usprof").exists());
        assert!(!run_dir.join("query.sock").exists());

        let run_arg = run_dir.display().to_string();

        // 2. `microscope sql --format json` -> spans error query + schema validation
        let sql_out = Command::new(microscope_bin())
            .args([
                "sql",
                "--run",
                &run_arg,
                "--format",
                "json",
                "SELECT service, name, status FROM spans WHERE status = 'error'",
            ])
            .output()
            .unwrap();
        assert_eq!(sql_out.status.code(), Some(0), "{lang} sql failed");
        let sql_val: Value = serde_json::from_slice(&sql_out.stdout).unwrap();
        validate_schema(&json_schema, &sql_val, &format!("{lang} sql json"));
        let rows = sql_val["rows"].as_array().unwrap();
        assert!(
            !rows.is_empty(),
            "{lang}: expected at least 1 error span, got {sql_val}"
        );
        assert_eq!(rows[0]["service"], Value::String(svc.clone()));

        // 3. `microscope logs --format ndjson` -> validate header & row schemas
        let logs_out = Command::new(microscope_bin())
            .args([
                "logs", "--run", &run_arg, "--level", "error", "--format", "ndjson",
            ])
            .output()
            .unwrap();
        assert_eq!(logs_out.status.code(), Some(0), "{lang} logs failed");
        let lines: Vec<&str> = std::str::from_utf8(&logs_out.stdout)
            .unwrap()
            .lines()
            .collect();
        assert!(lines.len() >= 2, "{lang}: expected header + >=1 error log");
        let hdr: Value = serde_json::from_str(lines[0]).unwrap();
        validate_schema(&meta_schema, &hdr, &format!("{lang} logs header"));
        for row_line in &lines[1..] {
            let rv: Value = serde_json::from_str(row_line).unwrap();
            validate_schema(&row_schema, &rv, &format!("{lang} logs row"));
        }

        // 4. `microscope traces --errors --format json`
        let traces_out = Command::new(microscope_bin())
            .args(["traces", "--run", &run_arg, "--errors", "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(traces_out.status.code(), Some(0), "{lang} traces failed");
        let traces_val: Value = serde_json::from_slice(&traces_out.stdout).unwrap();
        validate_schema(&json_schema, &traces_val, &format!("{lang} traces json"));
        assert!(!traces_val["rows"].as_array().unwrap().is_empty());

        // 5. `microscope trace <TRACE_ID> --format json` -> span tree + correlated logs
        let single_trace_out = Command::new(microscope_bin())
            .args(["trace", "--run", &run_arg, trace_id, "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(
            single_trace_out.status.code(),
            Some(0),
            "{lang} trace failed"
        );
        let single_trace_val: Value = serde_json::from_slice(&single_trace_out.stdout).unwrap();
        validate_schema(
            &trace_schema,
            &single_trace_val,
            &format!("{lang} trace view"),
        );
        assert!(
            single_trace_val["span_count"].as_u64().unwrap() >= 2,
            "{lang}: expected root + child span in trace {trace_id}: {single_trace_val}"
        );
        assert!(
            single_trace_val["log_count"].as_u64().unwrap() >= 1,
            "{lang}: expected correlated log in trace {trace_id}: {single_trace_val}"
        );

        // 6. `microscope metrics --format json` -> lists series from OTLP + StatsD
        let metrics_out = Command::new(microscope_bin())
            .args(["metrics", "--run", &run_arg, "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(metrics_out.status.code(), Some(0), "{lang} metrics failed");
        let metrics_val: Value = serde_json::from_slice(&metrics_out.stdout).unwrap();
        validate_schema(&json_schema, &metrics_val, &format!("{lang} metrics json"));
        assert!(
            !metrics_val["rows"].as_array().unwrap().is_empty(),
            "{lang}: expected discovered metric series"
        );

        // 7. `microscope sql --explain --format json`
        let exp_out = Command::new(microscope_bin())
            .args(["logs", "--run", &run_arg, "--explain", "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(exp_out.status.code(), Some(0));
        let exp_val: Value = serde_json::from_slice(&exp_out.stdout).unwrap();
        validate_schema(&explain_schema, &exp_val, &format!("{lang} explain json"));
    }

    // 8. `microscope schema --format json` + exit codes (0, 3, 1, 2) against python run
    let py_run = scratch.join("run-python").display().to_string();

    let schema_out = Command::new(microscope_bin())
        .args(["schema", "--run", &py_run, "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(schema_out.status.code(), Some(0));
    let schema_val: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    validate_schema(&schema_out_validator, &schema_val, "schema output");
    assert_eq!(schema_val["tables"].as_array().unwrap().len(), 6);
    assert!(
        !schema_val["live_attributes"].as_array().unwrap().is_empty(),
        "schema should populate live_attributes from telemetry.duckdb"
    );

    // Exit code 3: valid query returning 0 rows
    let empty_out = Command::new(microscope_bin())
        .args([
            "events",
            "--run",
            &py_run,
            "--kind",
            "nonexistent_event_kind",
        ])
        .output()
        .unwrap();
    assert_eq!(empty_out.status.code(), Some(3));

    // Exit code 1: invalid SQL syntax
    let bad_sql = Command::new(microscope_bin())
        .args(["sql", "--run", &py_run, "SELECT * FROM nope"])
        .output()
        .unwrap();
    assert_eq!(bad_sql.status.code(), Some(1));

    // Exit code 2: invalid CLI usage
    let bad_usage = Command::new(microscope_bin())
        .args(["logs", "--run", &py_run, "--level", "bogus"])
        .output()
        .unwrap();
    assert_eq!(bad_usage.status.code(), Some(2));

    // Stdin SQL (`microscope sql -`)
    let mut stdin_child = Command::new(microscope_bin())
        .args(["sql", "--run", &py_run, "--format", "tsv", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"SELECT count(*) AS n FROM spans")
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert_eq!(stdin_out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&stdin_out.stdout).contains("n\n"),
        "expected TSV header 'n'"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn live_query_over_query_sock_while_microscope_run_is_running() {
    let root = repo_root().join("tests/fixtures/telemetry");
    let scratch = unique_temp_dir("live-run");
    let run_dir = scratch.join("run-live");

    // Launch python fixture with FIXTURE_WAIT_STDIN=1 so it emits telemetry and waits for stdin EOF.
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
        std::thread::yield_now();
    }
    assert!(
        sock_path.exists(),
        "query.sock never appeared at {}",
        sock_path.display()
    );

    // Query live over query.sock until the fixture's spans have been flushed into DuckDB.
    let mut saw_live_span = false;
    while Instant::now() < deadline {
        let out = Command::new(microscope_bin())
            .args([
                "traces",
                "--run",
                &run_dir.display().to_string(),
                "--errors",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        if out.status.code() == Some(0) {
            let val: Value = serde_json::from_slice(&out.stdout).unwrap();
            if !val["rows"].as_array().unwrap().is_empty() {
                saw_live_span = true;
                break;
            }
        }
        std::thread::yield_now();
    }
    assert!(
        saw_live_span,
        "live query via query.sock never observed the fixture's error span"
    );

    // Close stdin to let the fixture exit cleanly, then verify post-exit read-only query works.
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
