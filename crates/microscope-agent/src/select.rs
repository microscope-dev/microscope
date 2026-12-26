//! Scans `/proc` and container/systemd metadata to classify running processes
//! against local and remote selection rules (with pod and environment opt-out
//! taking precedence).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read as _,
    net::IpAddr,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

use nix::{
    fcntl::{OFlag, openat, readlinkat},
    sys::stat::Mode,
};

use super::host::Root;

const MAX_ANNOTATION_BYTES: u64 = 256 * 1024;
const MAX_OCI_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STATUS_BYTES: u64 = 32 * 1024;
const MAX_CMDLINE_BYTES: u64 = 4096;
const MAX_CMDLINE_ARGS: usize = 32;

pub use microscope_cloud_wire::select::{
    ProcessMetadata, RuleAction, RuleKind, SelectionRule, SignalSet, rule_matches,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedProcess {
    pub pid: u32,
    pub program: String,
    pub project: Option<String>,
    pub service: String,
    pub service_explicit: bool,
    pub matched_by: String,
    pub meta: ProcessMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectionDecision {
    Selected(Box<SelectedProcess>),
    Excluded,
    Unmatched,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub selected: Vec<SelectedProcess>,
    pub excluded_pids: BTreeSet<u32>,
    /// Observed processes that did not match any recording rule (kept so
    /// telemetry identity never confuses an unassigned container with a tracked one).
    pub unmatched: Vec<ProcessMetadata>,
    /// Dedicated non-loopback container IP addresses observed per host PID.
    pub container_ips: BTreeMap<u32, Vec<IpAddr>>,
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub runtime_dirs: Vec<PathBuf>,
    pub pod_annotations_dir: Option<PathBuf>,
    pub self_pid: u32,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            runtime_dirs: default_runtime_dirs(),
            pod_annotations_dir: None,
            self_pid: std::process::id(),
        }
    }
}

#[must_use]
pub fn default_runtime_dirs() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/run/containerd/io.containerd.runtime.v2.task/k8s.io"),
        PathBuf::from("/run/containerd/io.containerd.runtime.v2.task/default"),
        PathBuf::from("/run/containers/storage/overlay-containers"),
        PathBuf::from("/var/lib/docker/containers"),
    ]
}

const PROC_CACHE_TTL_SCANS: u64 = 30;

struct CachedProcess {
    starttime: u64,
    comm: String,
    scanned_at: u64,
    meta: ProcessMetadata,
}

#[derive(Default)]
pub struct BuildIdCache {
    entries: BTreeMap<(u64, u64), Option<String>>,
    procs: BTreeMap<u32, CachedProcess>,
    scan_gen: u64,
}

impl BuildIdCache {
    pub fn get_or_read(&mut self, exe_path: &Path) -> Option<String> {
        let meta = fs::metadata(exe_path).ok()?;
        let key = (meta.dev(), meta.ino());
        if let Some(cached) = self.entries.get(&key) {
            return cached.clone();
        }
        let parsed = read_elf_build_id(exe_path);
        if self.entries.len() > 2048 {
            self.entries.clear();
        }
        self.entries.insert(key, parsed.clone());
        parsed
    }
}

fn read_elf_build_id(path: &Path) -> Option<String> {
    microscope_data::symbols::read_elf_build_id_from_file(path)
        .ok()
        .flatten()
        .map(|bid| bid.as_str().to_owned())
}

#[must_use]
pub fn classify_selection(
    meta: ProcessMetadata,
    local_rules: &[SelectionRule],
    remote_rules: &[SelectionRule],
    allow_remote_rules: bool,
) -> SelectionDecision {
    if meta.pod_record == Some(false) || meta.env_record == Some(false) {
        return SelectionDecision::Excluded;
    }

    let active_remote: &[SelectionRule] = if allow_remote_rules {
        remote_rules
    } else {
        &[]
    };
    for rule in local_rules.iter().chain(active_remote.iter()) {
        if rule.action == RuleAction::Exclude && rule_matches(rule, &meta, SignalSet::PROFILES) {
            return SelectionDecision::Excluded;
        }
    }

    let program = meta.program_name().to_owned();
    if program.is_empty() {
        return SelectionDecision::Unmatched;
    }

    if meta.pod_record == Some(true) || meta.pod_project.is_some() {
        let project = meta.pod_project.clone().or_else(|| {
            local_rules
                .iter()
                .chain(active_remote.iter())
                .find(|r| {
                    r.action == RuleAction::Record && rule_matches(r, &meta, SignalSet::PROFILES)
                })
                .and_then(|r| r.project.clone())
        });
        let explicit_service = meta
            .pod_service
            .clone()
            .or_else(|| meta.env_service.clone())
            .or_else(|| meta.container_name.clone());
        let service_explicit = explicit_service.is_some();
        let service = explicit_service.unwrap_or_else(|| program.clone());
        return SelectionDecision::Selected(Box::new(SelectedProcess {
            pid: meta.pid,
            program,
            project,
            service,
            service_explicit,
            matched_by: "pod annotation".to_owned(),
            meta,
        }));
    }

    if meta.env_record == Some(true) || meta.env_project.is_some() {
        let project = meta.env_project.clone().or_else(|| {
            local_rules
                .iter()
                .chain(active_remote.iter())
                .find(|r| {
                    r.action == RuleAction::Record && rule_matches(r, &meta, SignalSet::PROFILES)
                })
                .and_then(|r| r.project.clone())
        });
        let service_explicit = meta.env_service.is_some();
        let service = meta.env_service.clone().unwrap_or_else(|| program.clone());
        let matched_by = if meta.env_project.is_some() {
            "env: MICROSCOPE_PROJECT"
        } else {
            "env: MICROSCOPE_RECORD"
        }
        .to_owned();
        return SelectionDecision::Selected(Box::new(SelectedProcess {
            pid: meta.pid,
            program,
            project,
            service,
            service_explicit,
            matched_by,
            meta,
        }));
    }

    for rule in local_rules.iter().chain(active_remote.iter()) {
        if rule.action == RuleAction::Record && rule_matches(rule, &meta, SignalSet::PROFILES) {
            let explicit_service = rule
                .service
                .clone()
                .or_else(|| meta.pod_service.clone())
                .or_else(|| meta.env_service.clone())
                .or_else(|| meta.container_name.clone());
            let service_explicit = explicit_service.is_some();
            let service = explicit_service.unwrap_or_else(|| program.clone());
            let matched_by = format!("rule: {} {}", rule.kind.name(), rule.pattern);
            return SelectionDecision::Selected(Box::new(SelectedProcess {
                pid: meta.pid,
                program,
                project: rule.project.clone(),
                service,
                service_explicit,
                matched_by,
                meta,
            }));
        }
    }

    SelectionDecision::Unmatched
}

pub fn scan_selected_processes(
    root: &Root,
    options: &ScanOptions,
    local_rules: &[SelectionRule],
    remote_rules: &[SelectionRule],
    allow_remote_rules: bool,
    build_ids: &mut BuildIdCache,
) -> ScanResult {
    let proc_dir = root.path("/proc");
    let Ok(entries) = fs::read_dir(&proc_dir) else {
        return ScanResult::default();
    };
    let mut pids: Vec<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != options.self_pid)
        .collect();
    pids.sort_unstable();

    build_ids.scan_gen = build_ids.scan_gen.wrapping_add(1);
    let scan_gen = build_ids.scan_gen;
    let live_pids: BTreeSet<u32> = pids.iter().copied().collect();
    build_ids.procs.retain(|pid, _| live_pids.contains(pid));

    let mut container_cache: BTreeMap<String, ContainerMeta> = BTreeMap::new();
    let mut container_ip_cache: BTreeMap<String, Vec<IpAddr>> = BTreeMap::new();
    let self_net_ns = fs::read_link(root.path("/proc/self/ns/net")).ok();
    let self_host_ips = read_proc_net_ips(root, "self");
    let mut result = ScanResult::default();
    let mut selected_by_pid: BTreeMap<u32, usize> = BTreeMap::new();
    let mut unmatched: Vec<ProcessMetadata> = Vec::new();
    let mut parents: BTreeMap<u32, u32> = BTreeMap::new();
    for pid in pids {
        let Some(meta) = read_process_metadata(
            root,
            pid,
            options,
            &mut container_cache,
            build_ids,
            scan_gen,
        ) else {
            continue;
        };
        if meta.container_id.is_some() || meta.ns_pid.is_some() {
            let ips = resolve_container_ips(
                root,
                pid,
                meta.container_id.as_deref(),
                &options.runtime_dirs,
                &mut container_cache,
                &mut container_ip_cache,
                self_net_ns.as_deref(),
                &self_host_ips,
            );
            if !ips.is_empty() {
                result.container_ips.insert(pid, ips);
            }
        }
        if let Some(parent_pid) = meta.ppid {
            parents.insert(pid, parent_pid);
        }
        match classify_selection(meta.clone(), local_rules, remote_rules, allow_remote_rules) {
            SelectionDecision::Selected(mut chosen) => {
                let exe_link = root.path(&format!("/proc/{pid}/exe"));
                chosen.meta.build_id = build_ids.get_or_read(&exe_link);
                selected_by_pid.insert(pid, result.selected.len());
                result.selected.push(*chosen);
            }
            SelectionDecision::Excluded => {
                result.excluded_pids.insert(pid);
            }
            SelectionDecision::Unmatched => {
                unmatched.push(meta);
            }
        }
    }

    // Multi-process daemons (e.g. Postgres workers) often overwrite argv/environ via
    // setproctitle after fork, hiding MICROSCOPE_* env vars on children. Inherit selection
    // from a selected ancestor that runs the same executable.
    let mut remaining_unmatched = Vec::new();
    for mut meta in unmatched {
        let Some(parent_sel) = find_selected_ancestor(&meta, &parents, &selected_by_pid, &result)
        else {
            remaining_unmatched.push(meta);
            continue;
        };
        let pid = meta.pid;
        let program = meta.program_name().to_owned();
        if program.is_empty() {
            remaining_unmatched.push(meta);
            continue;
        }
        let exe_link = root.path(&format!("/proc/{pid}/exe"));
        meta.build_id = build_ids.get_or_read(&exe_link);
        if meta.env_service_version.is_none() {
            meta.env_service_version
                .clone_from(&parent_sel.meta.env_service_version);
        }
        let inherited = SelectedProcess {
            pid,
            program,
            project: parent_sel.project.clone(),
            service: parent_sel.service.clone(),
            service_explicit: parent_sel.service_explicit,
            matched_by: parent_sel.matched_by.clone(),
            meta,
        };
        selected_by_pid.insert(pid, result.selected.len());
        result.selected.push(inherited);
    }
    result.unmatched = remaining_unmatched;
    result
}

fn find_selected_ancestor<'a>(
    meta: &ProcessMetadata,
    parents: &BTreeMap<u32, u32>,
    selected_by_pid: &BTreeMap<u32, usize>,
    result: &'a ScanResult,
) -> Option<&'a SelectedProcess> {
    let exe_path = meta.exe_path.as_deref()?;
    let mut cursor = meta.ppid;
    for _ in 0..8 {
        let parent = cursor?;
        if parent == 0 || parent == meta.pid || result.excluded_pids.contains(&parent) {
            return None;
        }
        if let Some(&idx) = selected_by_pid.get(&parent) {
            return result
                .selected
                .get(idx)
                .filter(|sel| sel.meta.exe_path.as_deref() == Some(exe_path));
        }
        cursor = parents.get(&parent).copied();
    }
    None
}

#[derive(Clone, Default)]
struct ContainerMeta {
    container_name: Option<String>,
    container_image: Option<String>,
    container_ips: Vec<IpAddr>,
    k8s_pod_name: Option<String>,
    k8s_pod_uid: Option<String>,
    k8s_namespace: Option<String>,
    pod_record: Option<bool>,
    pod_project: Option<String>,
    pod_service: Option<String>,
}

fn read_proc_net_ips(root: &Root, proc_entry: &str) -> BTreeSet<IpAddr> {
    let mut ips = BTreeSet::new();
    if let Ok(fib) = fs::read_to_string(root.path(&format!("/proc/{proc_entry}/net/fib_trie"))) {
        for v4 in crate::telemetry::peer_identity::parse_proc_net_fib_trie_local_ips(&fib) {
            ips.insert(IpAddr::V4(v4));
        }
    }
    if let Ok(inet6) = fs::read_to_string(root.path(&format!("/proc/{proc_entry}/net/if_inet6"))) {
        for v6 in crate::telemetry::peer_identity::parse_proc_net_if_inet6(&inet6) {
            ips.insert(IpAddr::V6(v6));
        }
    }
    ips
}

#[expect(
    clippy::too_many_arguments,
    reason = "shares per-scan caches and host netns baseline across processes"
)]
fn resolve_container_ips(
    root: &Root,
    pid: u32,
    container_id: Option<&str>,
    runtime_dirs: &[PathBuf],
    container_cache: &mut BTreeMap<String, ContainerMeta>,
    ip_cache: &mut BTreeMap<String, Vec<IpAddr>>,
    self_net_ns: Option<&Path>,
    self_host_ips: &BTreeSet<IpAddr>,
) -> Vec<IpAddr> {
    if let Some(cid) = container_id
        && let Some(cached) = ip_cache.get(cid)
    {
        return cached.clone();
    }

    let mut ips = BTreeSet::new();
    if let Some(cid) = container_id {
        let cmeta = container_cache
            .entry(cid.to_owned())
            .or_insert_with(|| load_container_meta(root, cid, runtime_dirs));
        for &ip in &cmeta.container_ips {
            if !self_host_ips.contains(&ip) {
                ips.insert(ip);
            }
        }
    }

    let proc_net_ns = fs::read_link(root.path(&format!("/proc/{pid}/ns/net"))).ok();
    let shares_host_net = self_net_ns.is_some() && proc_net_ns.as_deref() == self_net_ns;
    if !shares_host_net {
        for ip in read_proc_net_ips(root, &pid.to_string()) {
            if !self_host_ips.contains(&ip) {
                ips.insert(ip);
            }
        }
    }

    let out: Vec<IpAddr> = ips.into_iter().collect();
    if let Some(cid) = container_id {
        ip_cache.insert(cid.to_owned(), out.clone());
    }
    out
}

fn read_process_metadata(
    root: &Root,
    pid: u32,
    options: &ScanOptions,
    container_cache: &mut BTreeMap<String, ContainerMeta>,
    cache: &mut BuildIdCache,
    scan_gen: u64,
) -> Option<ProcessMetadata> {
    let pdir = root.path(&format!("/proc/{pid}"));
    let stat_info = read_stat_file(&pdir.join("stat"));

    let (comm, parent_pid, starttime) = if let Some((comm, parent_pid, starttime)) = stat_info {
        if let Some(st) = starttime
            && let Some(entry) = cache.procs.get(&pid)
            && entry.starttime == st
            && entry.comm == comm
            && scan_gen.wrapping_sub(entry.scanned_at) < PROC_CACHE_TTL_SCANS
        {
            return Some(entry.meta.clone());
        }
        (comm, parent_pid, starttime)
    } else {
        let comm = fs::read_to_string(pdir.join("comm"))
            .ok()?
            .trim()
            .to_owned();
        if comm.is_empty() {
            return None;
        }
        (comm, None, None)
    };

    let exe_link = pdir.join("exe");
    let (exe_path, exe_name) = fs::read_link(&exe_link).map_or((None, None), |target| {
        let raw = target.to_string_lossy().into_owned();
        let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(&raw).to_owned();
        let base = Path::new(&cleaned)
            .file_name()
            .and_then(|f| f.to_str())
            .map(str::to_owned);
        (Some(cleaned), base)
    });

    let build_id = None;
    let ns_pid = read_status_nspid(&pdir.join("status"));
    let command_args = read_cmdline(&pdir.join("cmdline"));

    let env = read_allowed_env(&pdir.join("environ"));

    let cgroup_text = fs::read_to_string(pdir.join("cgroup")).unwrap_or_default();
    let cgroup = parse_cgroup_details(&cgroup_text);

    let mut cmeta = cgroup
        .container_id
        .as_ref()
        .map_or_else(ContainerMeta::default, |cid| {
            container_cache.get(cid).cloned().unwrap_or_else(|| {
                let loaded = load_container_meta(root, cid, &options.runtime_dirs);
                container_cache.insert(cid.clone(), loaded.clone());
                loaded
            })
        });

    let downward_paths =
        downward_annotation_paths(root, pid, options.pod_annotations_dir.as_deref());
    for path in downward_paths {
        if let Some(text) = read_bounded_regular_file(&path, MAX_ANNOTATION_BYTES) {
            apply_downward_annotations(&text, &mut cmeta);
        }
    }

    let meta = ProcessMetadata {
        pid,
        ns_pid,
        ppid: parent_pid,
        comm: comm.clone(),
        exe_path,
        exe_name,
        command_args,
        build_id,
        systemd_unit: cgroup.systemd_unit,
        container_id: cgroup.container_id,
        container_name: cmeta.container_name,
        container_image: cmeta.container_image,
        k8s_pod_name: cmeta.k8s_pod_name,
        k8s_pod_uid: cmeta.k8s_pod_uid.or(cgroup.k8s_pod_uid),
        k8s_namespace: cmeta.k8s_namespace,
        pod_record: cmeta.pod_record,
        pod_project: cmeta.pod_project,
        pod_service: cmeta.pod_service,
        env_record: env.record,
        env_project: env.project,
        env_service: env.service,
        env_service_version: env.service_version,
    };
    if let Some(st) = starttime {
        cache.procs.insert(
            pid,
            CachedProcess {
                starttime: st,
                comm,
                scanned_at: scan_gen,
                meta: meta.clone(),
            },
        );
    }
    Some(meta)
}

fn downward_annotation_paths(root: &Root, pid: u32, extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = extra_dir {
        paths.push(dir.join(pid.to_string()));
        paths.push(dir.join("annotations"));
    }
    paths.push(root.path(&format!("/proc/{pid}/root/etc/podinfo/annotations")));
    paths
}

fn read_status_nspid(path: &Path) -> Option<u32> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_STATUS_BYTES).read_to_end(&mut bytes).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    parse_nspid(text)
}

/// Parses the innermost namespace PID from `/proc/<pid>/status`'s `NSpid:` line.
///
/// Returns `Some(inner_pid)` only when the process runs in a nested PID
/// namespace (two or more PIDs listed on `NSpid:`). Host-namespace processes
/// list a single PID and return `None`.
#[must_use]
pub fn parse_nspid(status: &str) -> Option<u32> {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("NSpid:") else {
            continue;
        };
        let mut iter = rest.split_whitespace();
        let outer = iter.next()?.parse::<u32>().ok()?;
        if outer == 0 {
            return None;
        }
        let mut inner = None;
        for token in iter {
            let pid = token.parse::<u32>().ok()?;
            if pid == 0 {
                return None;
            }
            inner = Some(pid);
        }
        return inner;
    }
    None
}

fn read_cmdline(path: &Path) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_CMDLINE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    parse_cmdline(&bytes)
}

#[must_use]
pub fn parse_cmdline(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .take(MAX_CMDLINE_ARGS)
        .filter_map(|s| std::str::from_utf8(s).ok().map(str::to_owned))
        .collect()
}

fn read_stat_file(path: &Path) -> Option<(String, Option<u32>, Option<u64>)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0_u8; 1024];
    let n = file.read(&mut buf).ok()?;
    let slice = buf.get(..n)?;
    if slice.is_empty() {
        return None;
    }
    if n < buf.len() {
        return std::str::from_utf8(slice).ok().and_then(parse_stat);
    }
    let mut rest = Vec::from(slice);
    file.read_to_end(&mut rest).ok()?;
    std::str::from_utf8(&rest).ok().and_then(parse_stat)
}

fn parse_stat(stat: &str) -> Option<(String, Option<u32>, Option<u64>)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.trim().to_owned();
    if comm.is_empty() {
        return None;
    }
    let after_comm = stat.get(close + 1..)?;
    let mut fields = after_comm.split_whitespace();
    // fields[0] = state (field 3), fields[1] = ppid (field 4), ..., fields[19] = starttime (field 22)
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok().filter(|&p| p > 0);
    let starttime = fields.nth(17).and_then(|s| s.parse::<u64>().ok());
    Some((comm, ppid, starttime))
}

#[derive(Default)]
struct AllowedEnv {
    record: Option<bool>,
    project: Option<String>,
    service: Option<String>,
    service_version: Option<String>,
}

fn sanitize_env_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

fn parse_otel_resource_attributes(raw: &str) -> (Option<String>, Option<String>) {
    let mut service = None;
    let mut version = None;
    for pair in raw.split(',') {
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key != "service.name" && key != "service.version" {
            continue;
        }
        let decoded = percent_decode(val.trim());
        let Some(clean) = sanitize_env_value(&decoded) else {
            continue;
        };
        if key == "service.name" {
            service = Some(clean);
        } else {
            version = Some(clean);
        }
    }
    (service, version)
}

fn read_allowed_env(path: &Path) -> AllowedEnv {
    let Ok(bytes) = fs::read(path) else {
        return AllowedEnv::default();
    };
    let mut record = None;
    let mut project = None;
    let mut microscope_service = None;
    let mut otel_service = None;
    let mut otel_attr_service = None;
    let mut microscope_version = None;
    let mut otel_attr_version = None;
    for entry in bytes.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(val) = text.strip_prefix("MICROSCOPE_RECORD=") {
            record = parse_bool_flag(val);
        } else if let Some(val) = text.strip_prefix("MICROSCOPE_PROJECT=") {
            project = sanitize_env_value(val);
        } else if let Some(val) = text.strip_prefix("MICROSCOPE_SERVICE=") {
            microscope_service = sanitize_env_value(val);
        } else if let Some(val) = text.strip_prefix("MICROSCOPE_VERSION=") {
            microscope_version = sanitize_env_value(val);
        } else if let Some(val) = text.strip_prefix("OTEL_SERVICE_NAME=") {
            otel_service = sanitize_env_value(val);
        } else if let Some(val) = text.strip_prefix("OTEL_RESOURCE_ATTRIBUTES=") {
            let (attr_svc, attr_ver) = parse_otel_resource_attributes(val);
            if attr_svc.is_some() {
                otel_attr_service = attr_svc;
            }
            if attr_ver.is_some() {
                otel_attr_version = attr_ver;
            }
        }
    }
    AllowedEnv {
        record,
        project,
        service: microscope_service.or(otel_service).or(otel_attr_service),
        service_version: microscope_version.or(otel_attr_version),
    }
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn is_user_manager_unit(unit: &str) -> bool {
    unit.strip_prefix("user@")
        .is_some_and(|rest| rest.ends_with(".service"))
}

#[derive(Default)]
struct CgroupDetails {
    systemd_unit: Option<String>,
    container_id: Option<String>,
    k8s_pod_uid: Option<String>,
}

fn parse_cgroup_details(cgroup: &str) -> CgroupDetails {
    let mut unit: Option<String> = None;
    let mut fallback_unit: Option<String> = None;
    let mut container_id = None;
    let mut k8s_pod_uid = None;
    for line in cgroup.lines() {
        let path = line.rsplit(':').next().unwrap_or("");
        let mut line_unit: Option<&str> = None;
        let mut line_fallback: Option<&str> = None;
        for segment in path.split('/').filter(|s| !s.is_empty()) {
            if segment.ends_with(".service") {
                if is_user_manager_unit(segment) {
                    line_fallback = Some(segment);
                } else {
                    line_unit = Some(segment);
                }
            }
            if container_id.is_none() {
                container_id = extract_container_id(segment);
            }
            if k8s_pod_uid.is_none() {
                k8s_pod_uid = extract_k8s_pod_uid(segment);
            }
        }
        if unit.is_none()
            && let Some(found) = line_unit
        {
            unit = Some(found.to_owned());
        }
        if fallback_unit.is_none()
            && let Some(found) = line_fallback
        {
            fallback_unit = Some(found.to_owned());
        }
    }
    CgroupDetails {
        systemd_unit: unit.or(fallback_unit),
        container_id,
        k8s_pod_uid,
    }
}

fn extract_k8s_pod_uid(segment: &str) -> Option<String> {
    let stripped = segment.strip_suffix(".slice").unwrap_or(segment);
    let raw = stripped
        .strip_prefix("pod")
        .or_else(|| stripped.rsplit_once("-pod").map(|(_, rest)| rest))?;
    normalize_pod_uid(raw)
}

fn normalize_pod_uid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized: String = trimmed
        .chars()
        .map(|c| {
            if c == '_' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    let is_uuid = normalized.len() == 36
        && normalized.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    let is_hex32 = normalized.len() == 32 && normalized.bytes().all(|b| b.is_ascii_hexdigit());
    (is_uuid || is_hex32).then_some(normalized)
}

fn extract_container_id(segment: &str) -> Option<String> {
    let stripped = segment.strip_suffix(".scope").unwrap_or(segment);
    for prefix in [
        "cri-containerd-",
        "crio-",
        "docker-",
        "libpod-",
        "containerd-",
    ] {
        if let Some(rest) = stripped.strip_prefix(prefix)
            && is_hex_container_id(rest)
        {
            return Some(rest.to_owned());
        }
    }
    if is_hex_container_id(stripped) {
        return Some(stripped.to_owned());
    }
    None
}

fn is_hex_container_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn open_confined_regular_file(path: &Path) -> Option<File> {
    let parent = path.parent()?;
    let leaf = path.file_name()?;
    let root_fd = openat(
        nix::fcntl::AT_FDCWD,
        parent,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let mut dir_fd = root_fd.try_clone().ok()?;
    let mut pending: std::collections::VecDeque<PathBuf> =
        std::collections::VecDeque::from([PathBuf::from(leaf)]);
    let mut symlinks_followed = 0_u8;

    while let Some(next_path) = pending.pop_front() {
        let mut components: Vec<std::ffi::OsString> = Vec::new();
        for comp in next_path.components() {
            match comp {
                Component::Normal(seg) => components.push(seg.to_os_string()),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) | Component::ParentDir => return None,
            }
        }
        if components.is_empty() {
            return None;
        }
        let last_idx = components.len() - 1;
        for (idx, seg) in components.iter().enumerate() {
            let has_more_here = idx < last_idx;
            let is_last = !has_more_here && pending.is_empty();
            let flags = if is_last {
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC
            } else {
                OFlag::O_RDONLY
                    | OFlag::O_DIRECTORY
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_NONBLOCK
                    | OFlag::O_CLOEXEC
            };
            match openat(&dir_fd, seg.as_os_str(), flags, Mode::empty()) {
                Ok(fd) => {
                    if is_last {
                        let file = File::from(fd);
                        return file.metadata().ok()?.file_type().is_file().then_some(file);
                    }
                    dir_fd = fd;
                }
                Err(nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) => {
                    symlinks_followed = symlinks_followed.saturating_add(1);
                    if symlinks_followed > 8 {
                        return None;
                    }
                    let link_target = readlinkat(&dir_fd, seg.as_os_str()).ok()?;
                    let target_path = PathBuf::from(link_target);
                    if target_path.is_absolute() {
                        return None;
                    }
                    if let Some(tail) = components.get(idx + 1..)
                        && !tail.is_empty()
                    {
                        let mut rest = PathBuf::new();
                        for rem in tail {
                            rest.push(rem);
                        }
                        pending.push_front(rest);
                    }
                    pending.push_front(target_path);
                    break;
                }
                Err(_) => return None,
            }
        }
    }
    None
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    let file = open_confined_regular_file(path)?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn load_container_meta(root: &Root, container_id: &str, runtime_dirs: &[PathBuf]) -> ContainerMeta {
    let mut meta = ContainerMeta::default();
    for dir in runtime_dirs {
        let base = if dir.is_absolute() {
            root.path(&dir.to_string_lossy())
        } else {
            dir.clone()
        };
        for rel in ["config.v2.json", "config.json", "userdata/config.json"] {
            let candidate = base.join(container_id).join(rel);
            let Some(text) = read_bounded_regular_file(&candidate, MAX_OCI_CONFIG_BYTES) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if apply_container_config(&val, &mut meta) {
                return meta;
            }
        }
    }
    meta
}

fn apply_container_config(val: &serde_json::Value, meta: &mut ContainerMeta) -> bool {
    let mut found = if let Some(anns) = val
        .get("annotations")
        .and_then(serde_json::Value::as_object)
        && !anns.is_empty()
    {
        apply_oci_annotations(anns, meta);
        true
    } else {
        false
    };
    if let Some(config) = val.get("Config").and_then(serde_json::Value::as_object) {
        if let Some(labels) = config.get("Labels").and_then(serde_json::Value::as_object)
            && !labels.is_empty()
        {
            apply_oci_annotations(labels, meta);
            found = true;
        }
        if meta.container_image.is_none()
            && let Some(image) = config
                .get("Image")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            meta.container_image = Some(image.to_owned());
            found = true;
        }
    }
    if meta.container_name.is_none()
        && let Some(name) = val
            .get("Name")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().trim_start_matches('/').trim())
            .filter(|s| !s.is_empty())
    {
        meta.container_name = Some(name.to_owned());
        found = true;
    }
    if let Some(net) = val
        .get("NetworkSettings")
        .and_then(serde_json::Value::as_object)
    {
        let mut push_ip = |raw: Option<&str>| {
            if let Some(ip) = raw
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<IpAddr>().ok())
                .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
                && !meta.container_ips.contains(&ip)
            {
                meta.container_ips.push(ip);
                found = true;
            }
        };
        push_ip(net.get("IPAddress").and_then(serde_json::Value::as_str));
        push_ip(
            net.get("GlobalIPv6Address")
                .and_then(serde_json::Value::as_str),
        );
        if let Some(networks) = net.get("Networks").and_then(serde_json::Value::as_object) {
            for entry in networks.values() {
                push_ip(entry.get("IPAddress").and_then(serde_json::Value::as_str));
                push_ip(
                    entry
                        .get("GlobalIPv6Address")
                        .and_then(serde_json::Value::as_str),
                );
            }
        }
    }
    found
}

fn apply_oci_annotations(
    anns: &serde_json::Map<String, serde_json::Value>,
    meta: &mut ContainerMeta,
) {
    let get_str = |key: &str| {
        anns.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if meta.k8s_pod_name.is_none() {
        meta.k8s_pod_name =
            get_str("io.kubernetes.pod.name").or_else(|| get_str("io.kubernetes.cri.sandbox-name"));
    }
    if meta.k8s_pod_uid.is_none() {
        meta.k8s_pod_uid = get_str("io.kubernetes.pod.uid")
            .or_else(|| get_str("io.kubernetes.cri.sandbox-uid"))
            .and_then(|s| normalize_pod_uid(&s));
    }
    if meta.k8s_namespace.is_none() {
        meta.k8s_namespace = get_str("io.kubernetes.pod.namespace")
            .or_else(|| get_str("io.kubernetes.cri.sandbox-namespace"));
    }
    if meta.container_name.is_none() {
        meta.container_name = get_str("io.kubernetes.container.name")
            .or_else(|| get_str("io.kubernetes.cri.container-name"));
    }
    if meta.container_image.is_none() {
        meta.container_image = get_str("io.kubernetes.cri.image-name")
            .or_else(|| get_str("io.kubernetes.cri-o.ImageName"))
            .or_else(|| get_str("org.opencontainers.image.ref.name"));
    }
    if let Some(v) = get_str("microscope.dev/record") {
        meta.pod_record = parse_bool_flag(&v);
    }
    if let Some(v) = get_str("microscope.dev/project") {
        meta.pod_project = Some(v);
    }
    if let Some(v) = get_str("microscope.dev/service") {
        meta.pod_service = Some(v);
    }
    if let Some(nested_raw) = get_str("io.kubernetes.cri-o.Annotations")
        && let Ok(serde_json::Value::Object(nested)) =
            serde_json::from_str::<serde_json::Value>(&nested_raw)
    {
        if let Some(v) = nested
            .get("microscope.dev/record")
            .and_then(serde_json::Value::as_str)
        {
            meta.pod_record = parse_bool_flag(v);
        }
        if let Some(v) = nested
            .get("microscope.dev/project")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            meta.pod_project = Some(v.to_owned());
        }
        if let Some(v) = nested
            .get("microscope.dev/service")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            meta.pod_service = Some(v.to_owned());
        }
    }
}

fn apply_downward_annotations(text: &str, meta: &mut ContainerMeta) {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let val = unquote_annotation(raw_val.trim());
        match key.trim() {
            "microscope.dev/record" => meta.pod_record = parse_bool_flag(&val),
            "microscope.dev/project" if !val.is_empty() => meta.pod_project = Some(val),
            "microscope.dev/service" if !val.is_empty() => meta.pod_service = Some(val),
            _ => {}
        }
    }
}

fn unquote_annotation(raw: &str) -> String {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    inner.replace("\\\"", "\"").replace("\\\\", "\\")
}

#[cfg(test)]
mod tests;
