//! Identity claim extraction, conflict detection, and executable/command matching.

use crate::normalizer::RawSenderContext;

use super::ObservedPidContext;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchStatus {
    Matched,
    Neutral,
    Conflict,
}

pub(super) struct SenderClaims<'a> {
    pub(super) container_id: Option<String>,
    pub(super) pod_uid: Option<String>,
    pub(super) container_name: Option<&'a str>,
    pub(super) pod_name: Option<&'a str>,
    pub(super) namespace: Option<&'a str>,
    pub(super) service: Option<&'a str>,
    pub(super) exe_name: Option<&'a str>,
    pub(super) exe_path: Option<&'a str>,
    pub(super) command: Option<&'a str>,
    pub(super) command_args: Vec<String>,
}

impl<'a> SenderClaims<'a> {
    pub(super) fn from_sender(sender: &'a RawSenderContext) -> Self {
        let container_id = sender
            .resource
            .get("container.id")
            .and_then(|raw| normalize_container_id(raw));
        let pod_uid = sender
            .resource
            .get("k8s.pod.uid")
            .and_then(|raw| normalize_pod_uid(raw));
        let container_name = non_empty(&sender.container);
        let pod_name = sender
            .resource
            .get("k8s.pod.name")
            .and_then(|s| non_empty(s));
        let namespace = non_empty(&sender.namespace);
        let service = non_empty(&sender.service).filter(|s| !is_unknown_otel_service(s));
        let exe_name = non_empty(&sender.process);
        let exe_path = sender
            .resource
            .get("process.executable.path")
            .and_then(|s| non_empty(s));
        let command = sender
            .resource
            .get("process.command")
            .and_then(|s| non_empty(s));
        let command_args = sender
            .resource
            .get("process.command_args")
            .map(|raw| parse_sender_command_args(raw))
            .unwrap_or_default();
        Self {
            container_id,
            pod_uid,
            container_name,
            pod_name,
            namespace,
            service,
            exe_name,
            exe_path,
            command,
            command_args,
        }
    }
}

pub(super) fn has_identity_conflict(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> bool {
    if let Some(scid) = &claims.container_id
        && !obs
            .container_id
            .as_deref()
            .is_some_and(|ocid| container_id_matches(scid, ocid))
    {
        return true;
    }
    if let Some(spid) = &claims.pod_uid
        && !obs
            .pod_uid
            .as_deref()
            .is_some_and(|opid| pod_uid_matches(spid, opid))
    {
        return true;
    }

    let obs_is_containerized =
        obs.container_id.is_some() || obs.pod_uid.is_some() || obs.ns_pid.is_some();

    if let Some(cname) = claims.container_name {
        if !obs.container.is_empty() {
            if obs.container != cname {
                return true;
            }
        } else if !obs_is_containerized {
            return true;
        }
    }
    if let Some(pname) = claims.pod_name {
        if let Some(opname) = obs.pod.as_deref().filter(|s| !s.is_empty()) {
            if opname != pname {
                return true;
            }
        } else if !obs_is_containerized {
            return true;
        }
    }
    if let Some(ns) = claims.namespace {
        if !obs.namespace.is_empty() {
            if obs.namespace != ns {
                return true;
            }
        } else if !obs_is_containerized {
            return true;
        }
    }

    if exe_status(claims, obs) == MatchStatus::Conflict {
        return true;
    }
    if command_status(claims, obs) == MatchStatus::Conflict {
        return true;
    }
    false
}

pub(super) fn has_positive_corroboration(
    claims: &SenderClaims<'_>,
    obs: &ObservedPidContext,
) -> bool {
    if let Some(cname) = claims.container_name
        && obs.container == cname
    {
        return true;
    }
    if let Some(pname) = claims.pod_name
        && obs.pod.as_deref() == Some(pname)
    {
        return true;
    }
    if service_status(claims, obs) == MatchStatus::Matched {
        return true;
    }
    if command_status(claims, obs) == MatchStatus::Matched {
        return true;
    }
    exe_status(claims, obs) == MatchStatus::Matched
}

fn obs_has_exe(obs: &ObservedPidContext) -> bool {
    obs.executable_name
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || !obs.process.is_empty()
        || obs
            .executable_path
            .as_deref()
            .is_some_and(|s| !s.is_empty())
}

fn exe_token_matches(a: &str, b: &str) -> bool {
    let ba = path_basename(a);
    let bb = path_basename(b);
    if ba.is_empty() || bb.is_empty() {
        return false;
    }
    if ba == bb {
        return true;
    }
    // Handle symlinked/versioned interpreter names: python / python3 / python3.12, node / nodejs.
    let is_python = |s: &str| {
        s == "python"
            || s.strip_prefix("python").is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit() || c == b'.')
            })
    };
    let is_node = |s: &str| matches!(s, "node" | "nodejs");
    (is_python(ba) && is_python(bb)) || (is_node(ba) && is_node(bb))
}

fn obs_matches_exe_name(sender_exe: &str, obs: &ObservedPidContext) -> bool {
    if path_basename(sender_exe).is_empty() {
        return false;
    }
    obs.executable_name
        .as_deref()
        .is_some_and(|e| exe_token_matches(sender_exe, e))
        || (!obs.process.is_empty() && exe_token_matches(sender_exe, &obs.process))
        || obs
            .executable_path
            .as_deref()
            .is_some_and(|p| exe_token_matches(sender_exe, p))
}

fn exe_status(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> MatchStatus {
    if !obs_has_exe(obs) {
        return MatchStatus::Neutral;
    }
    let mut saw_any = false;
    for claim in [claims.exe_name, claims.exe_path].into_iter().flatten() {
        if !obs_matches_exe_name(claim, obs) {
            return MatchStatus::Conflict;
        }
        saw_any = true;
    }
    if saw_any {
        MatchStatus::Matched
    } else {
        MatchStatus::Neutral
    }
}

const CMDLINE_TRUNC_ARGS: usize = 32;
const CMDLINE_TRUNC_BYTES: usize = 4000;

fn command_status(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> MatchStatus {
    // A cmdline whose argv[0] disagrees with /proc/<pid>/exe indicates
    // setproctitle/process.title (even when >15 bytes or shorter than original argv,
    // leaving trailing NUL-separated fragments) or an exe symlink like /sbin/init -> systemd.
    let obs_cmdline_overwritten = !obs.command_args.is_empty()
        && obs
            .executable_name
            .as_deref()
            .is_some_and(|exe| !exe.is_empty() && !exe_token_matches(&obs.command_args[0], exe));
    let obs_cmdline_truncated = obs.command_args.len() >= CMDLINE_TRUNC_ARGS
        || obs
            .command_args
            .iter()
            .map(|a| a.len().saturating_add(1))
            .sum::<usize>()
            >= CMDLINE_TRUNC_BYTES;

    if !claims.command_args.is_empty() {
        if !obs.command_args.is_empty() && !obs_cmdline_overwritten {
            return compare_command_args(
                &claims.command_args,
                &obs.command_args,
                obs_cmdline_truncated,
                claims,
                obs,
            );
        }
        if obs_has_exe(obs) {
            if obs_matches_exe_name(&claims.command_args[0], obs) {
                return MatchStatus::Matched;
            }
            if claims.exe_name.is_some() || claims.exe_path.is_some() {
                return exe_status(claims, obs);
            }
            return MatchStatus::Conflict;
        }
        return MatchStatus::Neutral;
    }

    if let Some(cmd) = claims.command {
        if !obs.command_args.is_empty() && !obs_cmdline_overwritten {
            if obs.command_args.iter().any(|oa| arg_matches_token(cmd, oa)) {
                return MatchStatus::Matched;
            }
            if obs_cmdline_truncated || obs_has_dynamic_entry_arg(&obs.command_args) {
                return MatchStatus::Neutral;
            }
            return MatchStatus::Conflict;
        }
        if obs_has_exe(obs) {
            if obs_matches_exe_name(cmd, obs) {
                return MatchStatus::Matched;
            }
            // In Node's OTel SDK, `process.command` is `argv[1]` (the script path)
            // alongside `process.executable.name = "node"`. Only reject against
            // executable name when no separate executable claim was provided.
            if claims.exe_name.is_none() && claims.exe_path.is_none() {
                return MatchStatus::Conflict;
            }
        }
    }

    MatchStatus::Neutral
}

fn service_status(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> MatchStatus {
    // Do not return Conflict here: `obs.service` may come from MICROSCOPE_SERVICE,
    // container_name, or a recording rule while the app's OTel SDK reports its own
    // `service.name` (e.g. `MICROSCOPE_SERVICE=in-docker` with `service.name=orders-api`).
    let Some(svc) = claims.service else {
        return MatchStatus::Neutral;
    };
    if !obs.service.is_empty() && obs.service == svc {
        MatchStatus::Matched
    } else {
        MatchStatus::Neutral
    }
}

fn compare_command_args(
    sender_args: &[String],
    obs_args: &[String],
    obs_truncated: bool,
    claims: &SenderClaims<'_>,
    obs: &ObservedPidContext,
) -> MatchStatus {
    let (Some(s0), Some(o0)) = (sender_args.first(), obs_args.first()) else {
        return MatchStatus::Neutral;
    };
    let obs_tail = obs_args.get(1..).unwrap_or(&[]);
    if !exe_token_matches(s0, o0) && !arg_matches_token(s0, o0) {
        // Python's OTel SDK can report `process.command_args` as `sys.argv` (starting
        // with the script or folder `/app`, omitting the `python3` interpreter).
        if !obs_tail.is_empty()
            && exe_status(claims, obs) == MatchStatus::Matched
            && sender_args
                .iter()
                .filter(|a| !a.is_empty())
                .all(|sa| obs_tail.iter().any(|oa| arg_matches_token(sa, oa)))
        {
            return MatchStatus::Matched;
        }
        return MatchStatus::Conflict;
    }
    let all_tail_match = sender_args
        .get(1..)
        .unwrap_or(&[])
        .iter()
        .filter(|a| !a.is_empty())
        .all(|sa| obs_tail.iter().any(|oa| arg_matches_token(sa, oa)));
    if all_tail_match || obs_truncated {
        return MatchStatus::Matched;
    }
    if obs_has_dynamic_entry_arg(obs_args) {
        return MatchStatus::Neutral;
    }
    MatchStatus::Conflict
}

fn obs_has_dynamic_entry_arg(obs_args: &[String]) -> bool {
    obs_args.get(1..).unwrap_or(&[]).iter().any(|arg| {
        matches!(
            arg.as_str(),
            "." | "./" | ".." | "../" | "-e" | "--eval" | "-p" | "--print" | "-m"
        )
    })
}

fn strip_script_extension(base: &str) -> Option<&str> {
    for ext in [".js", ".cjs", ".mjs", ".ts", ".mts", ".cts", ".py"] {
        if let Some(stem) = base.strip_suffix(ext)
            && !stem.is_empty()
        {
            return Some(stem);
        }
    }
    None
}

fn strip_folder_entrypoint(path: &str) -> Option<&str> {
    for suffix in ["/__main__.py", "/index.js", "/index.cjs", "/index.mjs"] {
        if let Some(dir) = path.strip_suffix(suffix)
            && !dir.is_empty()
        {
            return Some(dir);
        }
    }
    None
}

fn arg_matches_token(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('/');
    let b = b.trim_end_matches('/');
    if a == b {
        return true;
    }
    if strip_folder_entrypoint(a)
        .is_some_and(|dir| dir == b || path_basename(dir) == path_basename(b))
        || strip_folder_entrypoint(b)
            .is_some_and(|dir| dir == a || path_basename(dir) == path_basename(a))
    {
        return true;
    }
    let base_a = path_basename(a);
    let base_b = path_basename(b);
    if (a.contains('/') || b.contains('/')) && base_a == base_b {
        return true;
    }
    // Match extensionless script invocation (e.g. `node server`) against
    // resolved runtime path (e.g. `/app/server.js` or `/app/server.cjs`).
    (!base_b.contains('.') && strip_script_extension(base_a) == Some(base_b))
        || (!base_a.contains('.') && strip_script_extension(base_b) == Some(base_a))
}

fn path_basename(raw: &str) -> &str {
    raw.rsplit('/').next().unwrap_or(raw)
}

fn non_empty(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn is_unknown_otel_service(service: &str) -> bool {
    service == "unknown_service" || service.starts_with("unknown_service:")
}

fn normalize_container_id(raw: &str) -> Option<String> {
    let mut trimmed = raw.trim();
    for prefix in [
        "containerd://",
        "docker://",
        "cri-o://",
        "crio://",
        "podman://",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            trimmed = rest.trim();
            break;
        }
    }
    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
}

pub(super) fn container_id_matches(sender_cid: &str, obs_cid_raw: &str) -> bool {
    let Some(obs_cid) = normalize_container_id(obs_cid_raw) else {
        return false;
    };
    if sender_cid == obs_cid {
        return true;
    }
    let is_short_hex = |s: &str| s.len() >= 12 && s.bytes().all(|b| b.is_ascii_hexdigit());
    (is_short_hex(sender_cid) && obs_cid.starts_with(sender_cid))
        || (is_short_hex(&obs_cid) && sender_cid.starts_with(&obs_cid))
}

fn normalize_pod_uid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        trimmed
            .chars()
            .map(|c| {
                if c == '_' {
                    '-'
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect(),
    )
}

pub(super) fn pod_uid_matches(sender_uid: &str, obs_uid_raw: &str) -> bool {
    normalize_pod_uid(obs_uid_raw).is_some_and(|obs_uid| obs_uid == sender_uid)
}

fn parse_sender_command_args(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(args) = serde_json::from_str::<Vec<String>>(trimmed) {
        return args
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
    }
    trimmed.split_whitespace().map(str::to_owned).collect()
}
