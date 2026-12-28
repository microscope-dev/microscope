use std::collections::BTreeMap;

use super::*;

fn host_proc(pid: u32, exe: &str, service: &str, project: &str) -> ObservedPidContext {
    ObservedPidContext {
        host_pid: Some(pid),
        ns_pid: None,
        process: exe.into(),
        executable_name: Some(exe.into()),
        executable_path: Some(format!("/usr/bin/{exe}")),
        command_args: vec![format!("/usr/bin/{exe}")],
        service: service.into(),
        project: Some(project.into()),
        ..Default::default()
    }
}

fn container_node(
    host_pid: u32,
    ns_pid: u32,
    cid: &str,
    script: &str,
    service: &str,
    project: &str,
) -> ObservedPidContext {
    ObservedPidContext {
        host_pid: Some(host_pid),
        ns_pid: Some(ns_pid),
        process: "MainThread".into(),
        executable_name: Some("node".into()),
        executable_path: Some("/usr/local/bin/node".into()),
        command_args: vec![
            "node".into(),
            "--require".into(),
            "./otel.cjs".into(),
            script.into(),
        ],
        service: service.into(),
        project: Some(project.into()),
        container_id: Some(cid.into()),
        container: format!("ctr-{project}"),
        ..Default::default()
    }
}

#[test]
fn container_id_with_pid_1_routes_to_container_not_host_pid_1() {
    let cid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let tracked = vec![
        host_proc(1, "systemd", "systemd", "infra"),
        container_node(48_123, 1, cid, "server.cjs", "orders-api", "services"),
    ];

    let mut attrs = BTreeMap::new();
    attrs.insert("container.id".into(), format!("docker://{cid}"));
    attrs.insert("process.pid".into(), "1".into());
    attrs.insert("service.name".into(), "orders-api".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    let matched = resolve_sender_against(&sender, &tracked).expect("should resolve container");
    assert_eq!(matched.host_pid, Some(48_123));
    assert_eq!(matched.project.as_deref(), Some("services"));

    // Short 12-char Docker container ID also resolves cleanly.
    let mut short_attrs = BTreeMap::new();
    short_attrs.insert("container.id".into(), cid[..12].to_owned());
    short_attrs.insert("process.pid".into(), "1".into());
    let short_sender = RawSenderContext::from_otlp_resource(short_attrs);
    let short_matched =
        resolve_sender_against(&short_sender, &tracked).expect("should resolve short cid");
    assert_eq!(short_matched.host_pid, Some(48_123));
}

#[test]
fn untracked_container_id_with_pid_1_never_falls_back_to_host_pid_1() {
    let tracked = vec![host_proc(1, "systemd", "systemd", "infra")];
    let mut attrs = BTreeMap::new();
    attrs.insert(
        "container.id".into(),
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".into(),
    );
    attrs.insert("process.pid".into(), "1".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    assert!(resolve_sender_against(&sender, &tracked).is_none());
}

#[test]
fn container_without_container_id_routes_via_corroborated_nspid_not_host_pid_8() {
    let cid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let tracked = vec![
        host_proc(8, "kworker", "kworker", "infra"),
        // Mirrors fastify/otel.cjs when OTEL_SERVICE_NAME is unset in container env.
        container_node(48_500, 8, cid, "server.cjs", "node", "services"),
    ];

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "8".into());
    attrs.insert("service.name".into(), "orders-api".into());
    attrs.insert("process.executable.name".into(), "node".into());
    attrs.insert(
        "process.executable.path".into(),
        "/usr/local/bin/node".into(),
    );
    attrs.insert("process.command".into(), "/app/server.cjs".into());
    attrs.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    let sender = RawSenderContext::from_otlp_resource(attrs);

    let matched = resolve_sender_against(&sender, &tracked).expect("should resolve via nspid");
    assert_eq!(matched.host_pid, Some(48_500));
    assert_eq!(matched.project.as_deref(), Some("services"));
}

#[test]
fn ambiguous_nspid_collision_across_two_projects_refuses_to_guess() {
    let tracked = vec![
        container_node(
            48_100,
            1,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "server.cjs",
            "orders-api",
            "project-a",
        ),
        container_node(
            48_200,
            1,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "server.cjs",
            "orders-api",
            "project-b",
        ),
    ];

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "1".into());
    attrs.insert("service.name".into(), "orders-api".into());
    attrs.insert("process.executable.name".into(), "node".into());
    attrs.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    let sender = RawSenderContext::from_otlp_resource(attrs);

    assert!(resolve_sender_against(&sender, &tracked).is_none());
}

#[test]
fn nspid_never_matches_without_corroboration() {
    let tracked = vec![container_node(
        48_100,
        8,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "server.cjs",
        "orders-api",
        "services",
    )];

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "8".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    assert!(resolve_sender_against(&sender, &tracked).is_none());
}

#[test]
fn normal_host_namespace_process_routes_cleanly() {
    let tracked = vec![host_proc(24_680, "node", "orders-api", "services")];

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "24680".into());
    attrs.insert("service.name".into(), "orders-api".into());
    attrs.insert("process.executable.name".into(), "node".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    let matched = resolve_sender_against(&sender, &tracked).expect("should resolve host proc");
    assert_eq!(matched.host_pid, Some(24_680));
    assert_eq!(matched.project.as_deref(), Some("services"));
}

#[test]
fn k8s_pod_uid_disambiguates_multi_container_pod() {
    let pod_uid = "12345678-1234-1234-1234-123456789abc";
    let mut app = container_node(
        50_001,
        1,
        "1111111111111111111111111111111111111111111111111111111111111111",
        "server.cjs",
        "orders-api",
        "orders",
    );
    app.container = "app".into();
    app.pod_uid = Some(pod_uid.into());
    let mut sidecar = ObservedPidContext {
        host_pid: Some(50_002),
        ns_pid: Some(1),
        process: "envoy".into(),
        executable_name: Some("envoy".into()),
        service: "envoy".into(),
        project: Some("mesh".into()),
        container_id: Some(
            "2222222222222222222222222222222222222222222222222222222222222222".into(),
        ),
        container: "sidecar".into(),
        pod_uid: Some(pod_uid.into()),
        ..Default::default()
    };
    sidecar.command_args = vec!["envoy".into()];
    let tracked = vec![app, sidecar];

    let mut attrs = BTreeMap::new();
    attrs.insert("k8s.pod.uid".into(), pod_uid.into());
    attrs.insert("container.name".into(), "app".into());
    attrs.insert("process.pid".into(), "1".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    let matched = resolve_sender_against(&sender, &tracked).expect("should match pod app");
    assert_eq!(matched.host_pid, Some(50_001));
    assert_eq!(matched.project.as_deref(), Some("orders"));

    // An untracked sidecar in the same pod (different executable, no container.id)
    // must not inherit the tracked app container's project.
    let single_tracked = vec![tracked[0].clone()];
    let mut sidecar_attrs = BTreeMap::new();
    sidecar_attrs.insert("k8s.pod.uid".into(), pod_uid.into());
    sidecar_attrs.insert("process.pid".into(), "1".into());
    sidecar_attrs.insert("process.executable.name".into(), "envoy".into());
    let sidecar_sender = RawSenderContext::from_otlp_resource(sidecar_attrs);
    assert!(resolve_sender_against(&sidecar_sender, &single_tracked).is_none());
}

#[test]
fn multi_process_container_disambiguates_by_nspid() {
    let cid = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let tracked = vec![
        container_node(60_001, 15, cid, "server.cjs", "orders-api", "services"),
        container_node(60_002, 16, cid, "server.cjs", "orders-api", "services"),
    ];

    let mut attrs = BTreeMap::new();
    attrs.insert("container.id".into(), cid.into());
    attrs.insert("process.pid".into(), "16".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);

    let matched = resolve_sender_against(&sender, &tracked).expect("should match worker 2");
    assert_eq!(matched.host_pid, Some(60_002));
}

#[test]
fn host_pid_rejects_mismatched_executable_or_command() {
    let host = host_proc(1, "systemd", "systemd", "infra");

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "1".into());
    attrs.insert("process.command".into(), "node".into());
    let sender = RawSenderContext::from_otlp_resource(attrs);
    assert!(!host_pid_match_is_consistent(&sender, &host));
}

#[test]
fn explicit_microscope_service_differing_from_otel_service_name_still_routes() {
    let cid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    // Containerized process with explicit MICROSCOPE_PROJECT + MICROSCOPE_SERVICE
    // while the app's OTel SDK sends a different service.name (orders-api).
    let tracked = vec![
        host_proc(8, "kworker", "kworker", "infra"),
        container_node(48_800, 8, cid, "server.cjs", "in-docker", "services"),
        host_proc(25_000, "node", "host-microscope-svc", "host-proj"),
    ];

    let mut ctr_attrs = BTreeMap::new();
    ctr_attrs.insert("process.pid".into(), "8".into());
    ctr_attrs.insert("service.name".into(), "orders-api".into());
    ctr_attrs.insert("process.executable.name".into(), "node".into());
    ctr_attrs.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    let ctr_sender = RawSenderContext::from_otlp_resource(ctr_attrs);
    let ctr_matched = resolve_sender_against(&ctr_sender, &tracked).expect(
        "should route containerized process when MICROSCOPE_SERVICE differs from OTel service.name",
    );
    assert_eq!(ctr_matched.host_pid, Some(48_800));
    assert_eq!(ctr_matched.project.as_deref(), Some("services"));

    // Host process with MICROSCOPE_SERVICE != OTel service.name also routes cleanly in Tier 2.
    let mut host_attrs = BTreeMap::new();
    host_attrs.insert("process.pid".into(), "25000".into());
    host_attrs.insert("service.name".into(), "orders-api".into());
    host_attrs.insert("process.executable.name".into(), "node".into());
    let host_sender = RawSenderContext::from_otlp_resource(host_attrs);
    let host_matched =
        resolve_sender_against(&host_sender, &tracked).expect("should route host process");
    assert_eq!(host_matched.host_pid, Some(25_000));
    assert_eq!(host_matched.project.as_deref(), Some("host-proj"));
}

#[test]
fn multi_container_pod_rejects_untracked_sidecar_even_on_matching_nspid() {
    let pod_uid = "12345678-1234-1234-1234-123456789abc";
    let mut app_a = container_node(
        51_001,
        1,
        "1111111111111111111111111111111111111111111111111111111111111111",
        "a.cjs",
        "app-a",
        "proj-a",
    );
    app_a.container = "app-a".into();
    app_a.pod_uid = Some(pod_uid.into());

    let mut app_b = container_node(
        51_002,
        8,
        "2222222222222222222222222222222222222222222222222222222222222222",
        "b.cjs",
        "app-b",
        "proj-b",
    );
    app_b.container = "app-b".into();
    app_b.pod_uid = Some(pod_uid.into());
    let tracked = vec![app_a, app_b];

    // Untracked third container in the same pod with container.name="sidecar" and pid=1
    // must NOT fall through to app-a despite app-a having ns_pid=1.
    let mut sidecar_named = BTreeMap::new();
    sidecar_named.insert("k8s.pod.uid".into(), pod_uid.into());
    sidecar_named.insert("container.name".into(), "sidecar".into());
    sidecar_named.insert("process.pid".into(), "1".into());
    assert!(
        resolve_sender_against(
            &RawSenderContext::from_otlp_resource(sidecar_named),
            &tracked
        )
        .is_none()
    );

    // Untracked sidecar without container.name whose executable conflicts with both tracked
    // containers must also be rejected rather than narrowed by pid=1.
    let mut sidecar_exe = BTreeMap::new();
    sidecar_exe.insert("k8s.pod.uid".into(), pod_uid.into());
    sidecar_exe.insert("process.pid".into(), "1".into());
    sidecar_exe.insert("process.executable.name".into(), "envoy".into());
    assert!(
        resolve_sender_against(&RawSenderContext::from_otlp_resource(sidecar_exe), &tracked)
            .is_none()
    );
}

#[test]
fn truncated_cmdline_relative_entry_extensionless_and_long_process_title_match_cleanly() {
    // 1. Host process with >32 args truncated at 32 in /proc/<pid>/cmdline.
    let mut long_args: Vec<String> = vec!["/usr/local/bin/node".into(), "/app/server.cjs".into()];
    for i in 0..38 {
        long_args.push(format!("--flag-{i}"));
    }
    let mut host_long = host_proc(30_001, "node", "big-app", "services");
    host_long.command_args = long_args.iter().take(32).cloned().collect();

    // 2. Container launched with `node .` where OTel reports `/app`.
    let mut ctr_dot = container_node(
        49_001,
        8,
        "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        ".",
        "dot-svc",
        "proj-dot",
    );
    ctr_dot.command_args = vec!["node".into(), ".".into()];

    // 3. Container launched with extensionless `node server` where OTel reports `/app/server.js`.
    let mut ctr_extless = container_node(
        49_002,
        9,
        "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "server",
        "extless-svc",
        "proj-extless",
    );
    ctr_extless.command_args = vec!["node".into(), "server".into()];

    // 4. Process with >15-byte `process.title` (Linux truncates comm to 15 bytes).
    let mut ctr_title = container_node(
        49_003,
        10,
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "title.cjs",
        "title-svc",
        "proj-title",
    );
    ctr_title.process = "my-very-long-cu".into();
    ctr_title.command_args = vec!["my-very-long-custom-worker-title".into()];

    let tracked = vec![host_long, ctr_dot, ctr_extless, ctr_title];

    let mut attrs_long = BTreeMap::new();
    attrs_long.insert("process.pid".into(), "30001".into());
    attrs_long.insert("process.executable.name".into(), "node".into());
    attrs_long.insert(
        "process.command_args".into(),
        serde_json::to_string(&long_args).unwrap(),
    );
    let m_long =
        resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_long), &tracked)
            .expect("truncated >32-arg host cmdline should match");
    assert_eq!(m_long.host_pid, Some(30_001));

    let mut attrs_dot = BTreeMap::new();
    attrs_dot.insert("process.pid".into(), "8".into());
    attrs_dot.insert("process.executable.name".into(), "node".into());
    attrs_dot.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app"]"#.into(),
    );
    let m_dot = resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_dot), &tracked)
        .expect("`node .` container should match");
    assert_eq!(m_dot.host_pid, Some(49_001));

    let mut attrs_extless = BTreeMap::new();
    attrs_extless.insert("process.pid".into(), "9".into());
    attrs_extless.insert("process.executable.name".into(), "node".into());
    attrs_extless.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.js"]"#.into(),
    );
    let m_extless = resolve_sender_against(
        &RawSenderContext::from_otlp_resource(attrs_extless),
        &tracked,
    )
    .expect("extensionless `node server` should match `/app/server.js`");
    assert_eq!(m_extless.host_pid, Some(49_002));

    let mut attrs_title = BTreeMap::new();
    attrs_title.insert("process.pid".into(), "10".into());
    attrs_title.insert("process.executable.name".into(), "node".into());
    attrs_title.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/title.cjs"]"#.into(),
    );
    let m_title =
        resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_title), &tracked)
            .expect(">15-byte process.title should match via exe_name");
    assert_eq!(m_title.host_pid, Some(49_003));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises d-mine/d-other, replicas, d-title, and python3 /app in one matrix"
)]
fn identical_pid1_containers_replicas_renamed_title_and_python_folder_route_accurately() {
    let ip_mine: IpAddr = "172.17.0.2".parse().unwrap();
    let ip_other: IpAddr = "172.17.0.3".parse().unwrap();
    let ip_rep1: IpAddr = "172.17.0.4".parse().unwrap();
    let ip_rep2: IpAddr = "172.17.0.5".parse().unwrap();

    // 1. Two identical PID-1 containers: d-mine (services) and d-other (unassigned).
    let mut d_mine = container_node(
        51_001,
        1,
        "1111111111111111111111111111111111111111111111111111111111111111",
        "server.cjs",
        "d-mine",
        "services",
    );
    d_mine.command_args.push("zz".into());
    d_mine.container_ips = vec![ip_mine];

    let mut d_other = container_node(
        51_002,
        1,
        "2222222222222222222222222222222222222222222222222222222222222222",
        "server.cjs",
        "d-other",
        "services",
    );
    d_other.project = None;
    d_other.unassigned = true;
    d_other.command_args.push("zz".into());
    d_other.container_ips = vec![ip_other];

    // 2. Two identical replicas in services (both ns_pid=8).
    let mut c_rep1 = container_node(
        51_003,
        8,
        "3333333333333333333333333333333333333333333333333333333333333333",
        "server.cjs",
        "c-rep1",
        "services",
    );
    c_rep1.container_ips = vec![ip_rep1];
    let mut c_rep2 = container_node(
        51_004,
        8,
        "4444444444444444444444444444444444444444444444444444444444444444",
        "server.cjs",
        "c-rep2",
        "services",
    );
    c_rep2.container_ips = vec![ip_rep2];

    // 3. Renamed Next.js process.title leaving trailing NUL-separated fragments in cmdline.
    let mut d_title = container_node(
        51_005,
        11,
        "5555555555555555555555555555555555555555555555555555555555555555",
        "server.cjs",
        "d-title",
        "services",
    );
    d_title.process = "next-server (v1".into();
    d_title.command_args = vec![
        "next-server (v15.1.0) long name for the audit".into(),
        "r.cjs".into(),
    ];

    // 4. Python container launched as `python3 /app` running `/usr/local/bin/python3.12`.
    let py_app = ObservedPidContext {
        host_pid: Some(51_006),
        ns_pid: Some(12),
        process: "python3".into(),
        executable_name: Some("python3.12".into()),
        executable_path: Some("/usr/local/bin/python3.12".into()),
        command_args: vec!["python3".into(), "/app".into()],
        service: "py-api".into(),
        project: Some("services".into()),
        container_id: Some(
            "6666666666666666666666666666666666666666666666666666666666666666".into(),
        ),
        ..Default::default()
    };

    let all = vec![d_mine, d_other, c_rep1, c_rep2, d_title, py_app];

    // Bridge container IP separates d-mine (services) from d-other (unassigned).
    let mut attrs_pid1 = BTreeMap::new();
    attrs_pid1.insert("process.pid".into(), "1".into());
    attrs_pid1.insert("process.executable.name".into(), "node".into());
    attrs_pid1.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs","zz"]"#.into(),
    );
    let mut from_mine = RawSenderContext::from_otlp_resource(attrs_pid1.clone());
    from_mine.peer_addr = Some(SocketAddr::new(ip_mine, 41234));
    let m_mine = resolve_sender_against(&from_mine, &all).expect("d-mine resolves by IP");
    assert_eq!(m_mine.host_pid, Some(51_001));
    assert_eq!(m_mine.project.as_deref(), Some("services"));

    let mut from_other = RawSenderContext::from_otlp_resource(attrs_pid1.clone());
    from_other.peer_addr = Some(SocketAddr::new(ip_other, 41235));
    let m_other = resolve_sender_against(&from_other, &all).expect("d-other resolves by IP");
    assert_eq!(m_other.host_pid, Some(51_002));
    assert_eq!(m_other.project, None);

    // Fallback without peer_addr: d-other's presence in `all` prevents stealing d-mine's project.
    let no_ip = RawSenderContext::from_otlp_resource(attrs_pid1);
    assert!(resolve_sender_against(&no_ip, &all).is_none());

    // Replicas c-rep1 and c-rep2 both resolve to services by their bridge IPs.
    let mut attrs_rep = BTreeMap::new();
    attrs_rep.insert("process.pid".into(), "8".into());
    attrs_rep.insert("process.executable.name".into(), "node".into());
    attrs_rep.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    let mut s_rep1 = RawSenderContext::from_otlp_resource(attrs_rep.clone());
    s_rep1.peer_addr = Some(SocketAddr::new(ip_rep1, 50001));
    let m_rep1 = resolve_sender_against(&s_rep1, &all).expect("c-rep1 resolves by IP");
    assert_eq!(m_rep1.host_pid, Some(51_003));
    assert_eq!(m_rep1.project.as_deref(), Some("services"));

    let mut s_rep2 = RawSenderContext::from_otlp_resource(attrs_rep);
    s_rep2.peer_addr = Some(SocketAddr::new(ip_rep2, 50002));
    let m_rep2 = resolve_sender_against(&s_rep2, &all).expect("c-rep2 resolves by IP");
    assert_eq!(m_rep2.host_pid, Some(51_004));
    assert_eq!(m_rep2.project.as_deref(), Some("services"));

    // d-title with multi-arg overwritten cmdline still matches even on fallback.
    let mut attrs_title = BTreeMap::new();
    attrs_title.insert("process.pid".into(), "11".into());
    attrs_title.insert("process.executable.name".into(), "node".into());
    attrs_title.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    let m_title = resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_title), &all)
        .expect("d-title with multi-arg overwritten cmdline should match");
    assert_eq!(m_title.host_pid, Some(51_005));
    assert_eq!(m_title.project.as_deref(), Some("services"));

    // Python `python3 /app` matches both `sys.argv = ["/app"]` and `["/usr/local/bin/python3", "/app/__main__.py"]`.
    let mut py_folder = BTreeMap::new();
    py_folder.insert("process.pid".into(), "12".into());
    py_folder.insert("process.executable.name".into(), "python3".into());
    py_folder.insert("process.command".into(), "/app".into());
    py_folder.insert("process.command_args".into(), r#"["/app"]"#.into());
    let m_py1 = resolve_sender_against(&RawSenderContext::from_otlp_resource(py_folder), &all)
        .expect("python3 /app with sys.argv=[/app] should match");
    assert_eq!(m_py1.host_pid, Some(51_006));

    let mut py_main = BTreeMap::new();
    py_main.insert("process.pid".into(), "12".into());
    py_main.insert("process.executable.name".into(), "python3".into());
    py_main.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/python3","/app/__main__.py"]"#.into(),
    );
    let m_py2 = resolve_sender_against(&RawSenderContext::from_otlp_resource(py_main), &all)
        .expect("python3 /app with __main__.py should match");
    assert_eq!(m_py2.host_pid, Some(51_006));
}
