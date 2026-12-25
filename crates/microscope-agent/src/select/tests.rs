use super::*;
use crate::scratch::Scratch;

fn write_proc(root: &Path, pid: u32, comm: &str, cgroup: &str, environ: &[(&str, &str)]) {
    let dir = root.join(format!("proc/{pid}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
    fs::write(dir.join("cgroup"), cgroup).unwrap();
    let mut env_bytes = Vec::new();
    for (k, v) in environ {
        env_bytes.extend_from_slice(k.as_bytes());
        env_bytes.push(b'=');
        env_bytes.extend_from_slice(v.as_bytes());
        env_bytes.push(0);
    }
    fs::write(dir.join("environ"), env_bytes).unwrap();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "sets up full fake /proc, container config.json, and rule selection test matrix"
)]
fn scans_pod_annotations_env_and_rules_without_touching_unselected() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    let cid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let oci_dir = root_path.join(format!(
        "run/containerd/io.containerd.runtime.v2.task/k8s.io/{cid}"
    ));
    fs::create_dir_all(&oci_dir).unwrap();
    fs::write(
        oci_dir.join("config.json"),
        serde_json::json!({
            "annotations": {
                "io.kubernetes.pod.name": "checkout-abc",
                "io.kubernetes.pod.namespace": "prod",
                "io.kubernetes.container.name": "checkout-api",
                "io.kubernetes.cri.image-name": "ghcr.io/acme/checkout:v2",
                "microscope.dev/record": "true",
                "microscope.dev/project": "checkout"
            }
        })
        .to_string(),
    )
    .unwrap();

    write_proc(
        root_path,
        101,
        "checkout-bin",
        &format!("0::/kubepods.slice/kubepods-burstable.slice/cri-containerd-{cid}.scope\n"),
        &[("DB_PASSWORD", "supersecret")],
    );
    write_proc(
        root_path,
        102,
        "billing-worker",
        "0::/system.slice/billing.service\n",
        &[
            ("MICROSCOPE_PROJECT", "billing"),
            ("AWS_SECRET_ACCESS_KEY", "never-read"),
        ],
    );
    write_proc(
        root_path,
        103,
        "third-program",
        "0::/system.slice/third.service\n",
        &[],
    );
    write_proc(
        root_path,
        104,
        "remote-app",
        "0::/system.slice/remote.service\n",
        &[],
    );

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: default_runtime_dirs(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let remote_rules = vec![SelectionRule {
        kind: RuleKind::Unit,
        pattern: "remote.service".into(),
        action: RuleAction::Record,
        project: Some("ops".into()),
        service: Some("remote-svc".into()),
        signals: SignalSet::ALL,
    }];

    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &remote_rules, true, &mut cache);
    let selected = scan.selected;
    let pids: Vec<u32> = selected.iter().map(|s| s.pid).collect();
    assert_eq!(pids, vec![101, 102, 104]);
    assert_eq!(selected[0].project.as_deref(), Some("checkout"));
    assert_eq!(selected[0].matched_by, "pod annotation");
    assert!(selected[0].service_explicit);
    assert_eq!(
        selected[0].meta.k8s_pod_name.as_deref(),
        Some("checkout-abc")
    );
    assert_eq!(selected[1].project.as_deref(), Some("billing"));
    assert_eq!(selected[1].matched_by, "env: MICROSCOPE_PROJECT");
    assert!(!selected[1].service_explicit);
    assert_eq!(selected[2].project.as_deref(), Some("ops"));
    assert_eq!(selected[2].service, "remote-svc");
    assert!(selected[2].service_explicit);

    let refused = scan_selected_processes(&root, &opts, &[], &remote_rules, false, &mut cache);
    let refused_pids: Vec<u32> = refused.selected.iter().map(|s| s.pid).collect();
    assert_eq!(refused_pids, vec![101, 102]);

    let exclude_local = vec![SelectionRule {
        kind: RuleKind::Process,
        pattern: "checkout-*".into(),
        action: RuleAction::Exclude,
        project: None,
        service: None,
        signals: SignalSet::ALL,
    }];
    let after_exclude = scan_selected_processes(
        &root,
        &opts,
        &exclude_local,
        &remote_rules,
        false,
        &mut cache,
    );
    assert_eq!(
        after_exclude
            .selected
            .iter()
            .map(|s| s.pid)
            .collect::<Vec<_>>(),
        vec![102]
    );
    assert!(after_exclude.excluded_pids.contains(&101));
}

#[test]
fn downward_api_annotations_file_selects_and_excludes() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    write_proc(root_path, 201, "api-srv", "0::/\n", &[]);
    let podinfo = root_path.join("proc/201/root/etc/podinfo");
    fs::create_dir_all(&podinfo).unwrap();
    fs::write(
        podinfo.join("annotations"),
        "microscope.dev/record=\"true\"\nmicroscope.dev/project=\"payments\"\nmicroscope.dev/service=\"pay-api\"\n",
    )
    .unwrap();

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &[], true, &mut cache);
    assert_eq!(scan.selected.len(), 1);
    assert_eq!(scan.selected[0].project.as_deref(), Some("payments"));
    assert_eq!(scan.selected[0].service, "pay-api");
    assert!(scan.selected[0].service_explicit);
}

#[test]
fn downward_api_annotations_fifo_does_not_block_scanner() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    write_proc(root_path, 301, "tricky-srv", "0::/\n", &[]);
    let podinfo = root_path.join("proc/301/root/etc/podinfo");
    fs::create_dir_all(&podinfo).unwrap();
    let fifo = podinfo.join("annotations");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &[], true, &mut cache);
    assert!(scan.selected.is_empty());
}

#[test]
fn downward_api_k8s_projected_symlinks_work_while_escaping_symlinks_are_rejected() {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new();
    let root_path = scratch.path();
    write_proc(root_path, 401, "k8s-app", "0::/\n", &[]);
    let podinfo = root_path.join("proc/401/root/etc/podinfo");
    let data_ts = podinfo.join("..2026_11_22_00_00_00.123456");
    fs::create_dir_all(&data_ts).unwrap();
    fs::write(
        data_ts.join("annotations"),
        "microscope.dev/record=\"true\"\nmicroscope.dev/project=\"checkout\"\n",
    )
    .unwrap();
    symlink("..2026_11_22_00_00_00.123456", podinfo.join("..data")).unwrap();
    symlink("..data/annotations", podinfo.join("annotations")).unwrap();

    write_proc(root_path, 402, "escape-app", "0::/\n", &[]);
    let outside = root_path.join("outside-annotations");
    fs::write(&outside, "microscope.dev/record=\"true\"\n").unwrap();
    let esc_podinfo = root_path.join("proc/402/root/etc/podinfo");
    fs::create_dir_all(&esc_podinfo).unwrap();
    symlink(&outside, esc_podinfo.join("annotations")).unwrap();

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &[], true, &mut cache);
    assert_eq!(
        scan.selected.iter().map(|s| s.pid).collect::<Vec<_>>(),
        vec![401],
        "K8s projected symlink must work while escaping symlink must be rejected"
    );
    assert_eq!(scan.selected[0].project.as_deref(), Some("checkout"));
}

#[test]
fn parse_cgroup_prefers_last_non_user_manager_service_unit() {
    let parse_cgroup = |cgroup: &str| {
        let details = parse_cgroup_details(cgroup);
        (details.systemd_unit, details.container_id)
    };

    // cgroup v2 user service nested under user@1000.service
    let (unit, cid) = parse_cgroup(
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/orders-unit.service\n",
    );
    assert_eq!(unit.as_deref(), Some("orders-unit.service"));
    assert_eq!(cid, None);

    // cgroup v2 user service directly under user@1000.service
    let (unit, _) =
        parse_cgroup("0::/user.slice/user-1000.slice/user@1000.service/orders-unit.service\n");
    assert_eq!(unit.as_deref(), Some("orders-unit.service"));

    // cgroup v2 user manager itself falls back to user@1000.service
    let (unit, _) = parse_cgroup("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n");
    assert_eq!(unit.as_deref(), Some("user@1000.service"));

    // cgroup v2 system service
    let (unit, _) =
        parse_cgroup("0::/system.slice/system-postgresql.slice/postgresql@16.service\n");
    assert_eq!(unit.as_deref(), Some("postgresql@16.service"));

    // cgroup v1: earlier controller stops at user@1000.service, later name=systemd has real unit
    let v1_late = "\
11:cpu,cpuacct:/user.slice/user-1000.slice/user@1000.service
10:memory:/user.slice/user-1000.slice/user@1000.service
1:name=systemd:/user.slice/user-1000.slice/user@1000.service/app.slice/orders-unit.service
";
    let (unit, _) = parse_cgroup(v1_late);
    assert_eq!(unit.as_deref(), Some("orders-unit.service"));

    // cgroup v1: earlier controller has real unit, later controller stops at user@1000.service
    let v1_early = "\
12:memory:/user.slice/user-1000.slice/user@1000.service/orders-unit.service
2:cpu:/user.slice/user-1000.slice/user@1000.service
";
    let (unit, _) = parse_cgroup(v1_early);
    assert_eq!(unit.as_deref(), Some("orders-unit.service"));
}

#[test]
fn unit_rule_matches_systemd_user_service() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    write_proc(
        root_path,
        501,
        "node",
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/orders-unit.service\n",
        &[],
    );

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let rules = vec![SelectionRule {
        kind: RuleKind::Unit,
        pattern: "orders-unit*".into(),
        action: RuleAction::Record,
        project: Some("orders".into()),
        service: None,
        signals: SignalSet::ALL,
    }];
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &rules, &[], false, &mut cache);
    assert_eq!(scan.selected.len(), 1);
    assert_eq!(scan.selected[0].pid, 501);
    assert_eq!(
        scan.selected[0].meta.systemd_unit.as_deref(),
        Some("orders-unit.service")
    );
    assert_eq!(scan.selected[0].project.as_deref(), Some("orders"));
}

#[test]
fn docker_config_v2_json_matches_container_name_and_image_rules() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    let cid_api = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    let api_dir = root_path.join(format!("var/lib/docker/containers/{cid_api}"));
    fs::create_dir_all(&api_dir).unwrap();
    fs::write(
        api_dir.join("config.v2.json"),
        serde_json::json!({
            "ID": cid_api,
            "Name": "/orders-api",
            "Image": "sha256:0123456789abcdef",
            "Config": {
                "Hostname": "aaaaaaaaaaaa",
                "Image": "ghcr.io/acme/orders:v2",
                "Labels": { "com.docker.compose.service": "orders" }
            }
        })
        .to_string(),
    )
    .unwrap();

    write_proc(
        root_path,
        601,
        "node",
        &format!("0::/system.slice/docker-{cid_api}.scope\n"),
        &[],
    );

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: default_runtime_dirs(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let rules = vec![SelectionRule {
        kind: RuleKind::Container,
        pattern: "orders-*".into(),
        action: RuleAction::Record,
        project: Some("commerce".into()),
        service: None,
        signals: SignalSet::ALL,
    }];
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &rules, &[], false, &mut cache);
    assert_eq!(scan.selected.len(), 1);
    let sel = &scan.selected[0];
    assert_eq!(sel.pid, 601);
    assert_eq!(sel.meta.container_name.as_deref(), Some("orders-api"));
    assert_eq!(
        sel.meta.container_image.as_deref(),
        Some("ghcr.io/acme/orders:v2")
    );
    assert_eq!(sel.service, "orders-api");
    assert!(sel.service_explicit);
    assert_eq!(sel.project.as_deref(), Some("commerce"));
}

#[test]
fn docker_config_v2_json_reads_labels_and_falls_back_to_config_json() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    let cid_worker = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let cid_fallback = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    let worker_dir = root_path.join(format!("var/lib/docker/containers/{cid_worker}"));
    fs::create_dir_all(&worker_dir).unwrap();
    fs::write(
        worker_dir.join("config.v2.json"),
        serde_json::json!({
            "ID": cid_worker,
            "Name": "/orders-worker-1",
            "Config": {
                "Image": "node:24-alpine",
                "Labels": {
                    "microscope.dev/record": "true",
                    "microscope.dev/project": "fulfillment",
                    "microscope.dev/service": "orders-worker"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let fb_dir = root_path.join(format!("var/lib/docker/containers/{cid_fallback}"));
    fs::create_dir_all(&fb_dir).unwrap();
    fs::write(fb_dir.join("config.v2.json"), "{not-json").unwrap();
    fs::write(
        fb_dir.join("config.json"),
        serde_json::json!({
            "annotations": {
                "io.kubernetes.container.name": "fallback-ctr",
                "org.opencontainers.image.ref.name": "ghcr.io/acme/fallback:v1"
            }
        })
        .to_string(),
    )
    .unwrap();

    write_proc(
        root_path,
        602,
        "node",
        &format!("0::/system.slice/docker-{cid_worker}.scope\n"),
        &[],
    );
    write_proc(
        root_path,
        603,
        "node",
        &format!("0::/system.slice/docker-{cid_fallback}.scope\n"),
        &[],
    );

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: default_runtime_dirs(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let rules = vec![SelectionRule {
        kind: RuleKind::Image,
        pattern: "ghcr.io/acme/fallback:*".into(),
        action: RuleAction::Record,
        project: Some("legacy".into()),
        service: None,
        signals: SignalSet::ALL,
    }];
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &rules, &[], false, &mut cache);
    assert_eq!(scan.selected.len(), 2);

    assert_eq!(scan.selected[0].pid, 602);
    assert_eq!(
        scan.selected[0].meta.container_name.as_deref(),
        Some("orders-worker-1")
    );
    assert_eq!(
        scan.selected[0].meta.container_image.as_deref(),
        Some("node:24-alpine")
    );
    assert_eq!(scan.selected[0].project.as_deref(), Some("fulfillment"));
    assert_eq!(scan.selected[0].service, "orders-worker");

    assert_eq!(scan.selected[1].pid, 603);
    assert_eq!(
        scan.selected[1].meta.container_name.as_deref(),
        Some("fallback-ctr")
    );
    assert_eq!(
        scan.selected[1].meta.container_image.as_deref(),
        Some("ghcr.io/acme/fallback:v1")
    );
    assert_eq!(scan.selected[1].project.as_deref(), Some("legacy"));
}

#[test]
fn otel_resource_attributes_parsing_edge_cases() {
    let cases = [
        (
            " , deployment.environment=prod , service.version = 1.2.3%2Bbuild.4 , bogus , service.name = orders%20api ",
            (Some("orders api".into()), Some("1.2.3+build.4".into())),
        ),
        (
            "service.version=v1%ZZ,service.name=a%",
            (Some("a%".into()), Some("v1%ZZ".into())),
        ),
        ("service.version=bad%0Aline,service.name=   ", (None, None)),
        (
            "service.version=1.0,service.version=2.0,service.version=",
            (None, Some("2.0".into())),
        ),
        (
            "service.version=sha=abc123",
            (None, Some("sha=abc123".into())),
        ),
        ("", (None, None)),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_otel_resource_attributes(input), expected, "{input}");
    }
}

#[test]
fn otel_service_name_and_version_precedence() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    // MICROSCOPE_SERVICE beats OTEL_SERVICE_NAME even when listed earlier;
    // MICROSCOPE_VERSION beats OTEL_RESOURCE_ATTRIBUTES service.version.
    write_proc(
        root_path,
        701,
        "node",
        "0::/\n",
        &[
            ("MICROSCOPE_PROJECT", "shop"),
            ("MICROSCOPE_SERVICE", "explicit-svc"),
            ("MICROSCOPE_VERSION", "9.9.9"),
            ("OTEL_SERVICE_NAME", "otel-svc"),
            ("OTEL_RESOURCE_ATTRIBUTES", "service.version=1.0.0"),
        ],
    );
    // Blank MICROSCOPE_SERVICE falls back to OTEL_SERVICE_NAME (which beats OTEL_RESOURCE_ATTRIBUTES service.name);
    // service.version is decoded from OTEL_RESOURCE_ATTRIBUTES.
    write_proc(
        root_path,
        702,
        "node",
        "0::/\n",
        &[
            ("MICROSCOPE_PROJECT", "shop"),
            ("MICROSCOPE_SERVICE", "   "),
            ("OTEL_SERVICE_NAME", "orders-api"),
            (
                "OTEL_RESOURCE_ATTRIBUTES",
                "service.name=attr-svc,service.version=2.4.0%2Brc1",
            ),
        ],
    );
    // Falls back to OTEL_RESOURCE_ATTRIBUTES service.name when both MICROSCOPE_SERVICE and OTEL_SERVICE_NAME are unset.
    write_proc(
        root_path,
        703,
        "node",
        "0::/\n",
        &[
            ("MICROSCOPE_PROJECT", "shop"),
            ("OTEL_RESOURCE_ATTRIBUTES", "service.name=attr-only-svc"),
        ],
    );
    // OTEL_* alone must not opt in an unselected process.
    write_proc(
        root_path,
        704,
        "node",
        "0::/\n",
        &[
            ("OTEL_SERVICE_NAME", "unselected"),
            ("OTEL_RESOURCE_ATTRIBUTES", "service.version=0.1"),
        ],
    );

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99999,
    };
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &[], false, &mut cache);
    let summary: Vec<_> = scan
        .selected
        .iter()
        .map(|s| {
            (
                s.pid,
                s.service.as_str(),
                s.service_explicit,
                s.meta.env_service_version.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (701, "explicit-svc", true, Some("9.9.9")),
            (702, "orders-api", true, Some("2.4.0+rc1")),
            (703, "attr-only-svc", true, None),
        ]
    );
}

#[test]
fn parse_nspid_distinguishes_host_and_container_namespaces() {
    let host_status = "Name:\tnode\nPid:\t12345\nNStgid:\t12345\nNSpid:\t12345\nNSpgid:\t12345\n";
    assert_eq!(parse_nspid(host_status), None);

    let ctr_status =
        "Name:\tnode\nPid:\t48123\nNStgid:\t48123\t8\nNSpid:\t48123\t8\nNSpgid:\t48123\t1\n";
    assert_eq!(parse_nspid(ctr_status), Some(8));

    let pid1_status = "Name:\tnode\nNSpid:\t48123\t1\n";
    assert_eq!(parse_nspid(pid1_status), Some(1));

    let nested_status = "Name:\tnode\nNSpid:\t48123\t200\t1\n";
    assert_eq!(parse_nspid(nested_status), Some(1));

    assert_eq!(parse_nspid("Name:\tnode\nPid:\t42\n"), None);
    assert_eq!(parse_nspid("NSpid:\t48123\t0\n"), None);
    assert_eq!(parse_nspid("NSpid:\t48123\tbad\n"), None);
}

#[test]
fn scan_populates_nspid_cmdline_and_k8s_pod_uid() {
    let scratch = Scratch::new();
    let root_path = scratch.path();
    let cid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let pod_uid = "12345678-1234-1234-1234-123456789abc";

    write_proc(
        root_path,
        801,
        "node",
        &format!(
            "0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod12345678_1234_1234_1234_123456789abc.slice/cri-containerd-{cid}.scope\n"
        ),
        &[("MICROSCOPE_PROJECT", "services")],
    );
    fs::write(
        root_path.join("proc/801/status"),
        "Name:\tnode\nNSpid:\t801\t8\n",
    )
    .unwrap();
    fs::write(
        root_path.join("proc/801/cmdline"),
        b"node\0--require\0./otel.cjs\0server.cjs\0",
    )
    .unwrap();

    write_proc(
        root_path,
        802,
        "node",
        "0::/system.slice/orders.service\n",
        &[("MICROSCOPE_PROJECT", "services")],
    );
    fs::write(
        root_path.join("proc/802/status"),
        "Name:\tnode\nNSpid:\t802\n",
    )
    .unwrap();
    fs::write(root_path.join("proc/802/cmdline"), b"node\0host.cjs\0").unwrap();

    let root = Root::at(root_path);
    let opts = ScanOptions {
        runtime_dirs: Vec::new(),
        pod_annotations_dir: None,
        self_pid: 99_999,
    };
    let mut cache = BuildIdCache::default();
    let scan = scan_selected_processes(&root, &opts, &[], &[], false, &mut cache);
    assert_eq!(scan.selected.len(), 2);

    assert_eq!(scan.selected[0].pid, 801);
    assert_eq!(scan.selected[0].meta.ns_pid, Some(8));
    assert_eq!(scan.selected[0].meta.container_id.as_deref(), Some(cid));
    assert_eq!(scan.selected[0].meta.k8s_pod_uid.as_deref(), Some(pod_uid));
    assert_eq!(
        scan.selected[0].meta.command_args,
        vec!["node", "--require", "./otel.cjs", "server.cjs"]
    );

    assert_eq!(scan.selected[1].pid, 802);
    assert_eq!(scan.selected[1].meta.ns_pid, None);
    assert_eq!(scan.selected[1].meta.k8s_pod_uid, None);
    assert_eq!(scan.selected[1].meta.command_args, vec!["node", "host.cjs"]);
}
