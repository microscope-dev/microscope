//! Safe correlation of incoming telemetry senders against host-observed
//! tracked processes (supporting containers, Kubernetes pods, and PID
//! namespaces without cross-project or host-PID misattribution).

use std::net::{IpAddr, SocketAddr};

use crate::{
    normalizer::RawSenderContext,
    peer_identity::{LoopbackPeer, normalize_ip},
};

/// Optional resolver enriching incoming telemetry senders with observed
/// process, container, and Kubernetes context.
pub trait PidIdentityResolver: Send + Sync {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext>;

    /// Resolves a sender against tracked processes using container/pod identity,
    /// verified host PID, peer IP, or corroborated namespace PID.
    fn resolve_sender(&self, sender: &RawSenderContext) -> Option<ObservedPidContext> {
        let pid = sender.pid?;
        let obs = self.resolve_pid(pid)?;
        if sender.kernel_verified_pid || host_pid_match_is_consistent(sender, &obs) {
            Some(obs)
        } else {
            None
        }
    }

    /// Resolves a live loopback TCP peer connection to its owning host PID
    /// while the HTTP/gRPC request socket is still open. `conn_id` is a
    /// per-accepted-connection identifier (non-zero for HTTP keep-alive sockets,
    /// `0` when unavailable) so repeated requests on the same connection hit
    /// the in-memory cache without re-reading `/proc`.
    fn resolve_loopback_peer(
        &self,
        _conn_id: u64,
        _peer: SocketAddr,
        _local_port: u16,
    ) -> LoopbackPeer {
        LoopbackPeer::Unknown
    }

    fn tracked_pids(&self) -> Vec<u32> {
        Vec::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObservedPidContext {
    pub host_pid: Option<u32>,
    pub ns_pid: Option<u32>,
    pub process: String,
    pub executable_name: Option<String>,
    pub executable_path: Option<String>,
    pub command_args: Vec<String>,
    pub service: String,
    pub project: Option<String>,
    pub container_id: Option<String>,
    pub container: String,
    pub namespace: String,
    pub pod: Option<String>,
    pub pod_uid: Option<String>,
    /// Non-loopback IP addresses owned by this container's network namespace.
    pub container_ips: Vec<IpAddr>,
    /// True when this process was observed on the host/container runtime but is
    /// NOT selected for any project (kept so unassigned containers never collide
    /// with or steal a tracked container's project).
    pub unassigned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchStatus {
    Matched,
    Neutral,
    Conflict,
}

struct SenderClaims<'a> {
    container_id: Option<String>,
    pod_uid: Option<String>,
    container_name: Option<&'a str>,
    pod_name: Option<&'a str>,
    namespace: Option<&'a str>,
    service: Option<&'a str>,
    exe_name: Option<&'a str>,
    exe_path: Option<&'a str>,
    command: Option<&'a str>,
    command_args: Vec<String>,
}

impl<'a> SenderClaims<'a> {
    fn from_sender(sender: &'a RawSenderContext) -> Self {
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

/// Resolves `sender` against `tracked` (including observed unassigned) processes
/// in strict priority order:
///
/// 0a. Kernel-verified host PID (`SCM_CREDENTIALS`, live loopback TCP socket-inode
///     lookup, `/proc/<pid>/fd`, host metrics). Never falls through on miss.
/// 0b. Non-loopback peer IP matching a container's dedicated network-namespace IP
///     (Docker bridge, Pod IP). Never falls through across containers on ambiguity.
/// 1. Explicit `container.id` / `k8s.pod.uid` (narrowed by `ns_pid` / metadata if
///    multiple processes share the container/pod, never falling back to host PIDs).
/// 2. Verified host PID (`obs.host_pid == sender.pid` with `obs.ns_pid.is_none()`
///    and consistent identity metadata).
/// 3. Corroborated namespace PID (`obs.ns_pid == sender.pid`, requiring at least
///    one matching identity attribute and a single unambiguous candidate across
///    ALL observed tracked and unassigned containers).
#[must_use]
pub fn resolve_sender_against(
    sender: &RawSenderContext,
    tracked: &[ObservedPidContext],
) -> Option<ObservedPidContext> {
    if sender.kernel_verified_pid {
        let pid = sender.pid?;
        return tracked
            .iter()
            .find(|obs| obs.host_pid == Some(pid))
            .cloned();
    }

    let claims = SenderClaims::from_sender(sender);

    // Tier 0b: non-loopback peer IP matching a container's dedicated IP.
    if let Some(peer) = sender.peer_addr {
        let peer_ip = normalize_ip(peer.ip());
        if !peer_ip.is_loopback() && !peer_ip.is_unspecified() {
            let ip_matches: Vec<&ObservedPidContext> = tracked
                .iter()
                .filter(|obs| {
                    obs.container_ips
                        .iter()
                        .any(|&ip| normalize_ip(ip) == peer_ip)
                })
                .collect();
            if !ip_matches.is_empty() {
                return resolve_within_peer_ip(sender.pid, &claims, &ip_matches);
            }
        }
    }

    // Tier 1: explicit container.id and/or k8s.pod.uid.
    if claims.container_id.is_some() || claims.pod_uid.is_some() {
        return resolve_by_container_or_pod(sender.pid, &claims, tracked);
    }

    let pid = sender.pid?;

    // Tier 2: verified host-namespace PID.
    let host_match = tracked.iter().find(|obs| {
        obs.host_pid == Some(pid) && obs.ns_pid.is_none() && !has_identity_conflict(&claims, obs)
    });

    // Tier 3: corroborated namespace PID (for containerized senders without container.id).
    let ns_matches: Vec<&ObservedPidContext> = tracked
        .iter()
        .filter(|obs| {
            obs.ns_pid == Some(pid)
                && !has_identity_conflict(&claims, obs)
                && has_positive_corroboration(&claims, obs)
        })
        .collect();

    match (host_match, ns_matches.as_slice()) {
        (Some(host), []) => Some(host.clone()),
        (None, [unique]) => Some((*unique).clone()),
        // Either zero matches, multiple ambiguous containers, or a host-vs-container
        // collision where both are consistent with the sender's metadata: refuse to guess.
        _ => None,
    }
}

fn resolve_within_peer_ip(
    sender_pid: Option<u32>,
    claims: &SenderClaims<'_>,
    ip_matches: &[&ObservedPidContext],
) -> Option<ObservedPidContext> {
    if ip_matches.len() == 1 {
        return Some(ip_matches[0].clone());
    }
    let owned: Vec<ObservedPidContext> = ip_matches.iter().map(|obs| (*obs).clone()).collect();
    if claims.container_id.is_some() || claims.pod_uid.is_some() {
        return resolve_by_container_or_pod(sender_pid, claims, &owned);
    }
    let mut candidates: Vec<&ObservedPidContext> = ip_matches
        .iter()
        .copied()
        .filter(|obs| !has_identity_conflict(claims, obs))
        .collect();
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }
    if candidates.is_empty() {
        candidates = ip_matches.to_vec();
    }
    if let Some(pid) = sender_pid {
        let by_pid: Vec<&ObservedPidContext> = candidates
            .iter()
            .copied()
            .filter(|obs| obs.ns_pid.or(obs.host_pid) == Some(pid))
            .collect();
        if by_pid.len() == 1 {
            return Some(by_pid[0].clone());
        }
        if !by_pid.is_empty() {
            candidates = by_pid;
        }
    }
    // If all remaining processes sharing this IP belong to the exact same container
    // (same container_id and same project), pick the first rather than dropping to Unassigned.
    let first = candidates.first()?;
    if first.container_id.is_some()
        && candidates
            .iter()
            .all(|obs| obs.container_id == first.container_id && obs.project == first.project)
    {
        return Some((*first).clone());
    }
    None
}

/// Checks whether a host-PID match from a simple `PidIdentityResolver` is
/// consistent with the sender's reported container, executable, command, and
/// explicit service metadata.
#[must_use]
pub fn host_pid_match_is_consistent(sender: &RawSenderContext, obs: &ObservedPidContext) -> bool {
    if obs.ns_pid.is_some() {
        return false;
    }
    let claims = SenderClaims::from_sender(sender);
    !has_identity_conflict(&claims, obs)
}

fn resolve_by_container_or_pod(
    sender_pid: Option<u32>,
    claims: &SenderClaims<'_>,
    tracked: &[ObservedPidContext],
) -> Option<ObservedPidContext> {
    let mut candidates: Vec<&ObservedPidContext> = tracked
        .iter()
        .filter(|obs| {
            let cid_ok = claims.container_id.as_deref().is_none_or(|scid| {
                obs.container_id
                    .as_deref()
                    .is_some_and(|ocid| container_id_matches(scid, ocid))
            });
            let pod_ok = claims.pod_uid.as_deref().is_none_or(|spid| {
                // When container.id matched, tolerate missing pod_uid on obs;
                // when matching solely by pod_uid, require it to be present.
                obs.pod_uid.as_deref().map_or_else(
                    || claims.container_id.is_some(),
                    |opid| pod_uid_matches(spid, opid),
                )
            });
            let cname_ok = claims
                .container_name
                .is_none_or(|cname| obs.container.is_empty() || obs.container == cname);
            cid_ok && pod_ok && cname_ok
        })
        .collect();

    // When matching by pod UID alone (no container.id), drop candidates whose
    // identity conflicts with the sender so an untracked sibling container in
    // the same pod (e.g. a sidecar) cannot inherit a tracked container's project.
    if claims.container_id.is_none() {
        candidates.retain(|obs| !has_identity_conflict(claims, obs));
    }

    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }

    // Multiple tracked processes share this container or pod: prefer exact container name.
    if let Some(cname) = claims.container_name {
        let by_container: Vec<&ObservedPidContext> = candidates
            .iter()
            .copied()
            .filter(|obs| obs.container == cname)
            .collect();
        if by_container.len() == 1 {
            return Some(by_container[0].clone());
        }
        if !by_container.is_empty() {
            candidates = by_container;
        }
    }

    // Narrow by namespace PID (or host PID for --pid host containers).
    if let Some(pid) = sender_pid {
        let by_pid: Vec<&ObservedPidContext> = candidates
            .iter()
            .copied()
            .filter(|obs| obs.ns_pid.or(obs.host_pid) == Some(pid))
            .collect();
        if by_pid.len() == 1 {
            return Some(by_pid[0].clone());
        }
        if !by_pid.is_empty() {
            candidates = by_pid;
        }
    }

    // Narrow by non-conflicting executable/command metadata.
    let compatible: Vec<&ObservedPidContext> = candidates
        .into_iter()
        .filter(|obs| !has_identity_conflict(claims, obs))
        .collect();
    if compatible.len() == 1 {
        return Some(compatible[0].clone());
    }

    None
}

fn has_identity_conflict(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> bool {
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

fn has_positive_corroboration(claims: &SenderClaims<'_>, obs: &ObservedPidContext) -> bool {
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

fn container_id_matches(sender_cid: &str, obs_cid_raw: &str) -> bool {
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

fn pod_uid_matches(sender_uid: &str, obs_uid_raw: &str) -> bool {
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

#[cfg(test)]
mod tests {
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
        let ctr_matched = resolve_sender_against(&ctr_sender, &tracked)
            .expect("should route containerized process when MICROSCOPE_SERVICE differs from OTel service.name");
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
        let mut long_args: Vec<String> =
            vec!["/usr/local/bin/node".into(), "/app/server.cjs".into()];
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
        let m_dot =
            resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_dot), &tracked)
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
        let m_title =
            resolve_sender_against(&RawSenderContext::from_otlp_resource(attrs_title), &all)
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
}
