use super::*;

#[test]
fn node_auto_env_uses_package_json_or_leaves_otel_service_name_unset() {
    fn find_env<'a>(env: &'a [(&str, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }

    let root =
        std::env::temp_dir().join(format!("microscope-node-env-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let with_pkg = root.join("with_pkg");
    let nested_src = with_pkg.join("src");
    let without_pkg = root.join("without_pkg");
    std::fs::create_dir_all(&nested_src).unwrap();
    std::fs::create_dir_all(&without_pkg).unwrap();
    std::fs::write(
        with_pkg.join("package.json"),
        r#"{"name":"orders-api","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(nested_src.join("server.cjs"), "console.log('ok')").unwrap();
    std::fs::write(without_pkg.join("app.cjs"), "console.log('ok')").unwrap();

    let bound = BoundReceivers::default();

    // 1. Node with nearest package.json -> uses package name instead of "node".
    let cmd_pkg = vec![
        OsString::from("node"),
        OsString::from("--require"),
        OsString::from("./otel.cjs"),
        OsString::from("src/server.cjs"),
    ];
    let (svc, env) = build_auto_env(&cmd_pkg, &with_pkg, &bound, None, None);
    assert_eq!(svc, "orders-api");
    assert_eq!(find_env(&env, "OTEL_SERVICE_NAME"), Some("orders-api"));
    assert_eq!(find_env(&env, "OTEL_BSP_MAX_QUEUE_SIZE"), Some("32768"));

    // 2. Node without package.json -> leaves OTEL_SERVICE_NAME unset so app's own name wins.
    let cmd_no_pkg = vec![OsString::from("node"), OsString::from("app.cjs")];
    let (svc2, env2) = build_auto_env(&cmd_no_pkg, &without_pkg, &bound, None, None);
    assert_eq!(svc2, "node");
    assert_eq!(find_env(&env2, "OTEL_SERVICE_NAME"), None);
    assert_eq!(find_env(&env2, "OTEL_BSP_MAX_QUEUE_SIZE"), Some("32768"));

    // 3. Explicit user OTEL_SERVICE_NAME is preserved and not overridden.
    let (svc3, env3) = build_auto_env(&cmd_pkg, &with_pkg, &bound, Some("custom-svc"), None);
    assert_eq!(svc3, "custom-svc");
    assert_eq!(find_env(&env3, "OTEL_SERVICE_NAME"), None);

    // 4. Explicit user service.name in OTEL_RESOURCE_ATTRIBUTES is preserved and not overridden.
    let (svc_ra, env_ra) = build_auto_env(
        &cmd_pkg,
        &with_pkg,
        &bound,
        None,
        Some("deployment.environment=prod,service.name=mine"),
    );
    assert_eq!(svc_ra, "mine");
    assert_eq!(find_env(&env_ra, "OTEL_SERVICE_NAME"), None);

    // 5. npm/pnpm/yarn/npx use nearest package.json name (from cwd or --prefix).
    for runner in ["npm", "pnpm", "yarn", "npx"] {
        let cmd_runner = vec![OsString::from(runner), OsString::from("start")];
        let (r_svc, r_env) = build_auto_env(&cmd_runner, &with_pkg, &bound, None, None);
        assert_eq!(r_svc, "orders-api", "runner={runner}");
        assert_eq!(
            find_env(&r_env, "OTEL_SERVICE_NAME"),
            Some("orders-api"),
            "runner={runner}"
        );

        // Without package.json, do not force OTEL_SERVICE_NAME=npm/npx.
        let (r_svc2, r_env2) = build_auto_env(&cmd_runner, &without_pkg, &bound, None, None);
        assert_eq!(r_svc2, runner, "runner={runner}");
        assert_eq!(
            find_env(&r_env2, "OTEL_SERVICE_NAME"),
            None,
            "runner={runner}"
        );
    }

    // 6. Non-Node binary still gets its executable basename as default OTEL_SERVICE_NAME
    //    unless OTEL_RESOURCE_ATTRIBUTES sets service.name.
    let cmd_bin = vec![OsString::from("./checkout-worker")];
    let (svc4, env4) = build_auto_env(&cmd_bin, &without_pkg, &bound, None, None);
    assert_eq!(svc4, "checkout-worker");
    assert_eq!(
        find_env(&env4, "OTEL_SERVICE_NAME"),
        Some("checkout-worker")
    );
    let (svc5, env5) = build_auto_env(
        &cmd_bin,
        &without_pkg,
        &bound,
        None,
        Some("service.name=custom-bin"),
    );
    assert_eq!(svc5, "custom-bin");
    assert_eq!(find_env(&env5, "OTEL_SERVICE_NAME"), None);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn run_summary_reports_counts_refused_lost_and_next_command() {
    let counts = IngestCounts {
        logs: 12,
        spans: 45,
        metric_points: 6,
        histograms: 2,
        series: 3,
    };
    assert_eq!(
        format_run_summary(counts, 0, 0, None),
        "microscope run summary: 12 logs, 45 spans, 8 metrics (try: `microscope traces`)"
    );
    assert_eq!(
        format_run_summary(counts, 500, 10, Some(Path::new("/tmp/out"))),
        "microscope run summary: 12 logs, 45 spans, 8 metrics, 500 refused (503/retryable), 10 lost (try: `microscope traces --run /tmp/out`)"
    );
    let logs_only = IngestCounts {
        logs: 3,
        ..IngestCounts::default()
    };
    assert_eq!(
        format_run_summary(logs_only, 0, 2, None),
        "microscope run summary: 3 logs, 0 spans, 0 metrics, 2 lost (try: `microscope logs`)"
    );
    let metrics_only = IngestCounts {
        histograms: 4,
        ..IngestCounts::default()
    };
    assert_eq!(
        format_run_summary(metrics_only, 7, 0, None),
        "microscope run summary: 0 logs, 0 spans, 4 metrics, 7 refused (503/retryable) (try: `microscope metrics`)"
    );
}

#[test]
fn machine_wide_config_only_enables_linux_kernel_log_sources_on_linux() {
    let args = RunArgs {
        retain: "128MB".to_owned(),
        ..RunArgs::default()
    };
    let collect = CollectSet {
        logs: true,
        metrics: true,
        traces: true,
        profile: false,
        output: false,
    };
    let cfg = build_telemetry_config(&args, collect, Path::new("/tmp/uscope-test"), true);
    let expected = microscope_telemetry::sys::SUPPORTS_LINUX_KERNEL_TELEMETRY;
    assert_eq!(cfg.journald.enabled, expected);
    assert_eq!(cfg.kmsg.enabled, expected);
    assert_eq!(cfg.host_metrics.enabled, expected);
}

#[test]
fn profiled_child_launch_records_usprof_without_pid_attach_entitlement() {
    use std::io::Read as _;

    let dir = std::env::temp_dir().join(format!(
        "microscope-run-profile-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let profile_path = dir.join("profile.usprof");

    let (mut out_rx, out_tx) = std::io::pipe().expect("stdout pipe");
    let mut cmd = Command::new("python3");
    cmd.args(["-c", "print('hello-run-local')"])
        .stdout(Stdio::from(out_tx))
        .stderr(Stdio::null());

    let mut launched_pid = 0_u32;
    let status = run_and_record_child(cmd, &profile_path, |pid| {
        launched_pid = pid;
    })
    .expect("record launched python3 child");
    assert!(status.success());
    assert!(launched_pid > 0);
    assert!(profile_path.is_file(), "expected profile.usprof");

    let mut stdout_text = String::new();
    out_rx
        .read_to_string(&mut stdout_text)
        .expect("read stdout");
    assert_eq!(stdout_text.trim(), "hello-run-local");

    let raw = std::fs::read(&profile_path).expect("read profile.usprof");
    let decoded = microscope_data::capture::file::read(&raw).expect("decode USCOPEOB");
    assert!(!decoded.truncated);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_launch_removes_empty_run_dir_and_preserves_previous_latest_run() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let runs_root = std::env::temp_dir().join(format!(
        "microscope-run-failed-launch-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&runs_root);
    std::fs::create_dir_all(&runs_root).unwrap();

    let collect = CollectSet {
        logs: false,
        metrics: false,
        traces: false,
        profile: false,
        output: true,
    };
    let good_args = RunArgs {
        collect: vec!["output".to_owned()],
        retain: "128MB".to_owned(),
        command: vec![
            OsString::from("python3"),
            OsString::from("-c"),
            OsString::from("print('good run')"),
        ],
        ..RunArgs::default()
    };
    let good_exit = rt
        .block_on(run_local_inner(
            &good_args,
            collect,
            128 * 1024 * 1024,
            Some(runs_root.clone()),
        ))
        .expect("good run succeeds");
    assert_eq!(good_exit, ExitCode::SUCCESS);
    let first_latest = super::super::find_latest_run(&runs_root).expect("first run exists");

    let bad_args = RunArgs {
        collect: vec!["output".to_owned()],
        retain: "128MB".to_owned(),
        command: vec![OsString::from(
            "microscope-definitely-nonexistent-program-xyz",
        )],
        ..RunArgs::default()
    };
    let bad_res = rt.block_on(run_local_inner(
        &bad_args,
        collect,
        128 * 1024 * 1024,
        Some(runs_root.clone()),
    ));
    assert!(matches!(bad_res, Err(RunLocalError::Launch { .. })));

    let entries: Vec<_> = std::fs::read_dir(&runs_root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(entries, vec![first_latest.clone()]);
    assert_eq!(
        super::super::find_latest_run(&runs_root),
        Some(first_latest)
    );
    let _ = std::fs::remove_dir_all(&runs_root);
}

#[test]
fn prom_retry_backoff_doubles_and_caps_at_30_seconds() {
    let mut delay = None;
    let mut seen = Vec::new();
    for _ in 0..8 {
        let next = next_prom_retry_delay(delay);
        seen.push(next);
        delay = Some(next);
    }
    assert_eq!(
        seen,
        vec![
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(16),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ]
    );
}
