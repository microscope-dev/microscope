//! Scans `/proc` and container/systemd metadata to classify running processes
//! against local and remote selection rules (with pod and environment opt-out
//! taking precedence).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read as _,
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
    for mut meta in unmatched {
        let Some(exe_path) = meta.exe_path.as_deref() else {
            continue;
        };
        let mut cursor = meta.ppid;
        let mut ancestor: Option<usize> = None;
        for _ in 0..8 {
            let Some(parent) = cursor else {
                break;
            };
            if parent == 0 || parent == meta.pid {
                break;
            }
            if result.excluded_pids.contains(&parent) {
                break;
            }
            if let Some(&idx) = selected_by_pid.get(&parent) {
                if result
                    .selected
                    .get(idx)
                    .is_some_and(|sel| sel.meta.exe_path.as_deref() == Some(exe_path))
                {
                    ancestor = Some(idx);
                }
                break;
            }
            cursor = parents.get(&parent).copied();
        }
        let Some(parent_sel) = ancestor.and_then(|idx| result.selected.get(idx)) else {
            continue;
        };
        let pid = meta.pid;
        let program = meta.program_name().to_owned();
        if program.is_empty() {
            continue;
        }
        let exe_link = root.path(&format!("/proc/{pid}/exe"));
        meta.build_id = build_ids.get_or_read(&exe_link);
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
    result
}

#[derive(Clone, Default)]
struct ContainerMeta {
    container_name: Option<String>,
    container_image: Option<String>,
    k8s_pod_name: Option<String>,
    k8s_namespace: Option<String>,
    pod_record: Option<bool>,
    pod_project: Option<String>,
    pod_service: Option<String>,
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

    let (env_record, env_project, env_service) = read_allowed_env(&pdir.join("environ"));

    let cgroup_text = fs::read_to_string(pdir.join("cgroup")).unwrap_or_default();
    let (systemd_unit, container_id) = parse_cgroup(&cgroup_text);

    let mut cmeta = container_id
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
        ppid: parent_pid,
        comm: comm.clone(),
        exe_path,
        exe_name,
        build_id,
        systemd_unit,
        container_id,
        container_name: cmeta.container_name,
        container_image: cmeta.container_image,
        k8s_pod_name: cmeta.k8s_pod_name,
        k8s_namespace: cmeta.k8s_namespace,
        pod_record: cmeta.pod_record,
        pod_project: cmeta.pod_project,
        pod_service: cmeta.pod_service,
        env_record,
        env_project,
        env_service,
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

fn read_allowed_env(path: &Path) -> (Option<bool>, Option<String>, Option<String>) {
    let Ok(bytes) = fs::read(path) else {
        return (None, None, None);
    };
    let mut record = None;
    let mut project = None;
    let mut service = None;
    for entry in bytes.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(val) = text.strip_prefix("MICROSCOPE_RECORD=") {
            record = parse_bool_flag(val);
        } else if let Some(val) = text.strip_prefix("MICROSCOPE_PROJECT=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control)
            {
                project = Some(trimmed.to_owned());
            }
        } else if let Some(val) = text.strip_prefix("MICROSCOPE_SERVICE=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control)
            {
                service = Some(trimmed.to_owned());
            }
        }
    }
    (record, project, service)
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

#[must_use]
pub fn parse_cgroup(cgroup: &str) -> (Option<String>, Option<String>) {
    let mut unit: Option<String> = None;
    let mut fallback_unit: Option<String> = None;
    let mut container_id = None;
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
    (unit.or(fallback_unit), container_id)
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
mod tests {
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
        let (unit, _) =
            parse_cgroup("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n");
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
}
