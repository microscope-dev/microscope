//! Safe correlation of incoming telemetry senders against host-observed
//! tracked processes (supporting containers, Kubernetes pods, and PID
//! namespaces without cross-project or host-PID misattribution).

mod matching;
#[cfg(test)]
mod tests;

use std::net::{IpAddr, SocketAddr};

use crate::{
    normalizer::RawSenderContext,
    peer_identity::{LoopbackPeer, normalize_ip},
};

use self::matching::{
    SenderClaims, container_id_matches, has_identity_conflict, has_positive_corroboration,
    pod_uid_matches,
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
