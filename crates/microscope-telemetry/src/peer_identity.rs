//! Linux peer-socket and container-IP identity helpers for OTLP senders.
//!
//! Pure parsers (`/proc/net/tcp`, `/proc/net/tcp6`, `/proc/<pid>/net/fib_trie`,
//! `/proc/<pid>/net/if_inet6`) compile and are unit-tested on all platforms; live
//! `/proc` lookups are gated on `target_os = "linux"`. Zero `unsafe`.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// Result of resolving a live loopback TCP peer connection to its owning host PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopbackPeer {
    /// Socket inode belongs to this exact host PID.
    HostPid(u32),
    /// Socket inode was found and every tracked PID's `/proc/<pid>/fd` was readable,
    /// and none owned the socket — so the sender is definitely an untracked process.
    NotAnyTracked,
    /// Lookup could not determine ownership (non-Linux, closed socket, or unreadable
    /// `/proc/<pid>/fd` on a tracked process). Caller may fall back to metadata matching.
    Unknown,
}

/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:127.0.0.1`) to plain IPv4.
#[must_use]
pub const fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

fn parse_proc_ipv4_hex(hex: &str) -> Option<Ipv4Addr> {
    if hex.len() != 8 {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(val.to_ne_bytes()))
}

fn parse_proc_ipv6_hex(hex: &str) -> Option<Ipv6Addr> {
    if hex.len() != 32 {
        return None;
    }
    let mut bytes = [0_u8; 16];
    for (idx, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let start = idx * 4 * 2;
        let word = u32::from_str_radix(hex.get(start..start + 8)?, 16).ok()?;
        *chunk = word.to_ne_bytes();
    }
    Some(Ipv6Addr::from(bytes))
}

fn parse_proc_addr_port(token: &str, ipv6: bool) -> Option<(IpAddr, u16)> {
    let (ip_hex, port_hex) = token.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    let ip = if ipv6 {
        normalize_ip(IpAddr::V6(parse_proc_ipv6_hex(ip_hex)?))
    } else {
        IpAddr::V4(parse_proc_ipv4_hex(ip_hex)?)
    };
    Some((ip, port))
}

/// Finds the client-side TCP socket inode in `/proc/net/tcp` (or `/proc/net/tcp6`)
/// matching a live loopback connection from `(peer_ip, peer_port)` to `local_port`.
///
/// Matches the client's socket row (`local_address == peer`, `rem_address == loopback:local_port`)
/// in an active connected state (`ESTABLISHED`, `FIN_WAIT1`, `FIN_WAIT2`, `CLOSE_WAIT`).
#[must_use]
pub fn parse_proc_net_tcp_inode(
    content: &str,
    peer_ip: IpAddr,
    peer_port: u16,
    local_port: u16,
    ipv6: bool,
) -> Option<u64> {
    let want_peer = normalize_ip(peer_ip);
    for line in content.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _sl = cols.next()?;
        let local_tok = cols.next()?;
        let rem_tok = cols.next()?;
        let state_hex = cols.next()?;
        let Ok(state) = u8::from_str_radix(state_hex, 16) else {
            continue;
        };
        // 0x01 ESTABLISHED, 0x04 FIN_WAIT1, 0x05 FIN_WAIT2, 0x08 CLOSE_WAIT
        if !matches!(state, 0x01 | 0x04 | 0x05 | 0x08) {
            continue;
        }
        let Some((src_ip, src_port)) = parse_proc_addr_port(local_tok, ipv6) else {
            continue;
        };
        if src_port != peer_port || src_ip != want_peer {
            continue;
        }
        let Some((dst_ip, dst_port)) = parse_proc_addr_port(rem_tok, ipv6) else {
            continue;
        };
        if dst_port != local_port || !dst_ip.is_loopback() {
            continue;
        }
        // Columns after st(3): tx_queue:rx_queue(4), tr:tm->when(5), retrnsmt(6), uid(7), timeout(8), inode(9)
        let inode_str = cols.nth(5)?;
        let inode = inode_str.parse::<u64>().ok()?;
        if inode > 0 {
            return Some(inode);
        }
    }
    None
}

/// Finds which PID under `<root>/proc/<pid>/fd` owns `socket:[<inode>]`.
///
/// Checks `tracked_pids` first, then `extra_pids` (observed unassigned processes).
/// If every tracked PID's `fd` directory was readable and none owned the socket,
/// returns `LoopbackPeer::NotAnyTracked` so an untracked loopback container can
/// never fall through to a tracked container.
#[must_use]
pub fn find_socket_owner_in_root(
    root: &Path,
    inode: u64,
    tracked_pids: &[u32],
    extra_pids: &[u32],
    self_pid: u32,
) -> LoopbackPeer {
    let target = format!("socket:[{inode}]");
    let mut any_tracked_unreadable = false;

    for &pid in tracked_pids {
        if pid == self_pid {
            continue;
        }
        match pid_owns_socket_fd(root, pid, &target) {
            FdScan::Matched => return LoopbackPeer::HostPid(pid),
            FdScan::NotMatched => {}
            FdScan::PermissionDenied => any_tracked_unreadable = true,
        }
    }

    for &pid in extra_pids {
        if pid == self_pid {
            continue;
        }
        if matches!(pid_owns_socket_fd(root, pid, &target), FdScan::Matched) {
            return LoopbackPeer::HostPid(pid);
        }
    }

    if any_tracked_unreadable {
        LoopbackPeer::Unknown
    } else {
        LoopbackPeer::NotAnyTracked
    }
}

enum FdScan {
    Matched,
    NotMatched,
    PermissionDenied,
}

fn pid_owns_socket_fd(root: &Path, pid: u32, target: &str) -> FdScan {
    let fd_dir = root.join(format!("proc/{pid}/fd"));
    let entries = match std::fs::read_dir(&fd_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return FdScan::PermissionDenied;
        }
        Err(_) => return FdScan::NotMatched,
    };
    for entry in entries.flatten() {
        if let Ok(link) = std::fs::read_link(entry.path())
            && link.to_str() == Some(target)
        {
            return FdScan::Matched;
        }
    }
    FdScan::NotMatched
}

#[derive(Clone, Copy, Debug)]
struct CachedConnEntry {
    outcome: LoopbackPeer,
    tracked_gen: u64,
}

#[derive(Clone, Copy, Debug)]
struct CachedAddrEntry {
    outcome: LoopbackPeer,
    tracked_gen: u64,
    cached_at: Instant,
}

const MAX_LOOPBACK_CACHE_ENTRIES: usize = 512;
const ADDR_CACHE_TTL: Duration = Duration::from_secs(5);

/// Bounded per-connection / per-peer cache so keep-alive HTTP/1.1 and gRPC
/// connections avoid re-reading `/proc/net/tcp{,6}` and `/proc/<pid>/fd` on
/// every request.
#[derive(Default)]
pub struct LoopbackPeerCache {
    by_conn: Mutex<BTreeMap<u64, CachedConnEntry>>,
    by_addr: Mutex<BTreeMap<(SocketAddr, u16), CachedAddrEntry>>,
}

impl LoopbackPeerCache {
    /// Drops cached entries for exited PIDs and stale non-matches while
    /// preserving already-resolved live keep-alive `HostPid` connections.
    pub fn retain_live(&self, live_pids: &BTreeSet<u32>) {
        self.by_conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, entry| match entry.outcome {
                LoopbackPeer::HostPid(pid) => live_pids.contains(&pid),
                LoopbackPeer::NotAnyTracked | LoopbackPeer::Unknown => false,
            });
        self.by_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, entry| {
                entry.cached_at.elapsed() < ADDR_CACHE_TTL
                    && matches!(entry.outcome, LoopbackPeer::HostPid(pid) if live_pids.contains(&pid))
            });
    }

    /// Fast-path in-memory lookup performing zero `/proc` I/O.
    ///
    /// When `conn_id != 0` (accepted HTTP TCP connection), a resolved `HostPid`
    /// stays valid for the lifetime of the TCP connection (evicted only if the
    /// PID exits in `retain_live`); `NotAnyTracked`/`Unknown` stay cached until
    /// `tracked_gen` advances. When `conn_id == 0` (gRPC), caches by
    /// `(peer, local_port)` for `ADDR_CACHE_TTL` (well under Linux's 60 s `TIME_WAIT`).
    #[must_use]
    pub fn get_cached(
        &self,
        conn_id: u64,
        peer: SocketAddr,
        local_port: u16,
        tracked_gen: u64,
    ) -> Option<LoopbackPeer> {
        if conn_id != 0 {
            let entry = self
                .by_conn
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&conn_id)
                .copied()?;
            return match entry.outcome {
                LoopbackPeer::HostPid(_) => Some(entry.outcome),
                LoopbackPeer::NotAnyTracked | LoopbackPeer::Unknown
                    if entry.tracked_gen == tracked_gen =>
                {
                    Some(entry.outcome)
                }
                LoopbackPeer::NotAnyTracked | LoopbackPeer::Unknown => None,
            };
        }
        let entry = self
            .by_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(peer, local_port))
            .copied()?;
        if entry.cached_at.elapsed() >= ADDR_CACHE_TTL {
            return None;
        }
        match entry.outcome {
            LoopbackPeer::HostPid(_) => Some(entry.outcome),
            LoopbackPeer::NotAnyTracked | LoopbackPeer::Unknown
                if entry.tracked_gen == tracked_gen =>
            {
                Some(entry.outcome)
            }
            LoopbackPeer::NotAnyTracked | LoopbackPeer::Unknown => None,
        }
    }

    /// Resolves a live loopback TCP peer connection to its owning host PID on
    /// Linux, caching the result for subsequent keep-alive requests.
    #[must_use]
    pub fn resolve_and_cache(
        &self,
        conn_id: u64,
        peer: SocketAddr,
        local_port: u16,
        tracked_gen: u64,
        tracked_pids: &[u32],
        extra_pids: &[u32],
    ) -> LoopbackPeer {
        if !crate::sys::SUPPORTS_LINUX_KERNEL_TELEMETRY {
            return LoopbackPeer::Unknown;
        }
        self.resolve_in_root(
            Path::new("/"),
            conn_id,
            peer,
            local_port,
            tracked_gen,
            tracked_pids,
            extra_pids,
            std::process::id(),
        )
    }

    /// Same as [`Self::resolve_and_cache`], parameterized by `root` and `self_pid`
    /// for deterministic tests.
    #[expect(
        clippy::too_many_arguments,
        reason = "testable entry point separating proc root, connection identity, generation, and PID lists"
    )]
    #[must_use]
    pub fn resolve_in_root(
        &self,
        root: &Path,
        conn_id: u64,
        peer: SocketAddr,
        local_port: u16,
        tracked_gen: u64,
        tracked_pids: &[u32],
        extra_pids: &[u32],
        self_pid: u32,
    ) -> LoopbackPeer {
        if let Some(hit) = self.get_cached(conn_id, peer, local_port, tracked_gen) {
            return hit;
        }
        let peer_ip = normalize_ip(peer.ip());
        if !peer_ip.is_loopback() {
            return LoopbackPeer::Unknown;
        }
        let outcome = lookup_tcp_inode_in_root(root, peer_ip, peer.port(), local_port)
            .map_or(LoopbackPeer::Unknown, |inode| {
                find_socket_owner_in_root(root, inode, tracked_pids, extra_pids, self_pid)
            });
        self.store(conn_id, peer, local_port, tracked_gen, outcome);
        outcome
    }

    fn store(
        &self,
        conn_id: u64,
        peer: SocketAddr,
        local_port: u16,
        tracked_gen: u64,
        outcome: LoopbackPeer,
    ) {
        if conn_id != 0 {
            let mut map = self.by_conn.lock().unwrap_or_else(PoisonError::into_inner);
            if map.len() >= MAX_LOOPBACK_CACHE_ENTRIES && !map.contains_key(&conn_id) {
                map.retain(|_, v| matches!(v.outcome, LoopbackPeer::HostPid(_)));
                if map.len() >= MAX_LOOPBACK_CACHE_ENTRIES {
                    map.pop_first();
                }
            }
            map.insert(
                conn_id,
                CachedConnEntry {
                    outcome,
                    tracked_gen,
                },
            );
        } else {
            let mut map = self.by_addr.lock().unwrap_or_else(PoisonError::into_inner);
            if map.len() >= MAX_LOOPBACK_CACHE_ENTRIES && !map.contains_key(&(peer, local_port)) {
                map.retain(|_, v| v.cached_at.elapsed() < ADDR_CACHE_TTL);
                if map.len() >= MAX_LOOPBACK_CACHE_ENTRIES {
                    map.pop_first();
                }
            }
            map.insert(
                (peer, local_port),
                CachedAddrEntry {
                    outcome,
                    tracked_gen,
                    cached_at: Instant::now(),
                },
            );
        }
    }
}

fn lookup_tcp_inode_in_root(
    root: &Path,
    peer_ip: IpAddr,
    peer_port: u16,
    local_port: u16,
) -> Option<u64> {
    if peer_ip.is_ipv4()
        && let Ok(text) = std::fs::read_to_string(root.join("proc/net/tcp"))
        && let Some(inode) = parse_proc_net_tcp_inode(&text, peer_ip, peer_port, local_port, false)
    {
        return Some(inode);
    }
    if let Ok(text) = std::fs::read_to_string(root.join("proc/net/tcp6"))
        && let Some(inode) = parse_proc_net_tcp_inode(&text, peer_ip, peer_port, local_port, true)
    {
        return Some(inode);
    }
    None
}

/// Parses non-loopback, non-unspecified `/32 host LOCAL` IPv4 addresses from
/// `/proc/<pid>/net/fib_trie`.
#[must_use]
pub fn parse_proc_net_fib_trie_local_ips(content: &str) -> Vec<Ipv4Addr> {
    let mut in_local = false;
    let mut last_ip: Option<Ipv4Addr> = None;
    let mut ips = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if !line.starts_with([' ', '\t']) {
            in_local = trimmed == "Local:";
            last_ip = None;
            continue;
        }
        if !in_local {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("|-- ") {
            last_ip = rest.trim().parse::<Ipv4Addr>().ok();
        } else if trimmed == "/32 host LOCAL"
            && let Some(ip) = last_ip
            && !ip.is_loopback()
            && !ip.is_unspecified()
            && !ips.contains(&ip)
        {
            ips.push(ip);
        }
    }
    ips
}

/// Parses non-loopback, non-unspecified, non-link-local IPv6 addresses from
/// `/proc/<pid>/net/if_inet6`.
#[must_use]
pub fn parse_proc_net_if_inet6(content: &str) -> Vec<Ipv6Addr> {
    let mut ips = Vec::new();
    for line in content.lines() {
        let Some(hex) = line.split_whitespace().next() else {
            continue;
        };
        if hex.len() != 32 {
            continue;
        }
        let Ok(raw) = u128::from_str_radix(hex, 16) else {
            continue;
        };
        let ip = Ipv6Addr::from(raw);
        let is_link_local = (ip.segments()[0] & 0xffc0) == 0xfe80;
        if !ip.is_loopback() && !ip.is_unspecified() && !is_link_local && !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    ips
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_v4_hex(ip: Ipv4Addr) -> String {
        let val = u32::from_ne_bytes(ip.octets());
        format!("{val:08X}")
    }

    fn proc_v6_hex(ip: Ipv6Addr) -> String {
        use std::fmt::Write as _;

        let oct = ip.octets();
        let mut out = String::with_capacity(32);
        for chunk in oct.as_chunks::<4>().0 {
            let val = u32::from_ne_bytes(*chunk);
            let _ = write!(out, "{val:08X}");
        }
        out
    }

    #[test]
    fn parses_proc_net_tcp_and_tcp6_client_socket_inodes() {
        let lo = proc_v4_hex(Ipv4Addr::LOCALHOST);
        // Includes both server row (4318 -> 51234, inode 1111) and client row (51234 -> 4318, inode 2222).
        let tcp = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {lo}:10DE {lo}:C822 01 00000000:00000000 00:00000000 00000000  1000        0 1111 1 000 0 0\n\
               1: {lo}:C822 {lo}:10DE 01 00000000:00000000 00:00000000 00000000  1000        0 2222 1 000 0 0\n"
        );
        assert_eq!(
            parse_proc_net_tcp_inode(&tcp, IpAddr::V4(Ipv4Addr::LOCALHOST), 51234, 4318, false),
            Some(2222),
            "must select client-side socket inode, never server-side"
        );

        let v6_lo = proc_v6_hex(Ipv6Addr::LOCALHOST);
        let tcp6 = format!(
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {v6_lo}:D001 {v6_lo}:10DF 01 00000000:00000000 00:00000000 00000000  1000        0 3333 1 000 0 0\n"
        );
        assert_eq!(
            parse_proc_net_tcp_inode(&tcp6, IpAddr::V6(Ipv6Addr::LOCALHOST), 0xD001, 0x10DF, true),
            Some(3333)
        );
    }

    #[test]
    fn loopback_cache_resolves_tracked_and_untracked_pids_from_fake_proc() {
        let dir = std::env::temp_dir().join(format!("microscope-peer-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proc/net")).unwrap();
        std::fs::create_dir_all(dir.join("proc/41001/fd")).unwrap();
        std::fs::create_dir_all(dir.join("proc/41002/fd")).unwrap();

        let lo = proc_v4_hex(Ipv4Addr::LOCALHOST);
        let tcp = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {lo}:C350 {lo}:10DE 01 00000000:00000000 00:00000000 00000000  1000        0 77001 1 0 0 0\n\
               1: {lo}:C351 {lo}:10DE 01 00000000:00000000 00:00000000 00000000  1000        0 77002 1 0 0 0\n\
               2: {lo}:C352 {lo}:10DE 01 00000000:00000000 00:00000000 00000000  1000        0 77003 1 0 0 0\n"
        );
        std::fs::write(dir.join("proc/net/tcp"), tcp).unwrap();
        std::os::unix::fs::symlink("socket:[77001]", dir.join("proc/41001/fd/7")).unwrap();
        std::os::unix::fs::symlink("socket:[77002]", dir.join("proc/41002/fd/9")).unwrap();

        let cache = LoopbackPeerCache::default();
        assert_eq!(
            cache.resolve_in_root(
                &dir,
                1,
                SocketAddr::from(([127, 0, 0, 1], 50000)),
                4318,
                1,
                &[41001],
                &[41002],
                99999
            ),
            LoopbackPeer::HostPid(41001)
        );
        assert_eq!(
            cache.resolve_in_root(
                &dir,
                2,
                SocketAddr::from(([127, 0, 0, 1], 50001)),
                4318,
                1,
                &[41001],
                &[41002],
                99999
            ),
            LoopbackPeer::HostPid(41002)
        );
        // Unknown third process (socket 77003) when all tracked PIDs were readable -> NotAnyTracked.
        assert_eq!(
            cache.resolve_in_root(
                &dir,
                3,
                SocketAddr::from(([127, 0, 0, 1], 50002)),
                4318,
                1,
                &[41001],
                &[41002],
                99999
            ),
            LoopbackPeer::NotAnyTracked
        );

        // Remove /proc/net/tcp completely: subsequent keep-alive requests on conn 1 & 2
        // must hit the in-memory connection cache with zero /proc reads!
        std::fs::remove_file(dir.join("proc/net/tcp")).unwrap();
        assert_eq!(
            cache.resolve_in_root(
                &dir,
                1,
                SocketAddr::from(([127, 0, 0, 1], 50000)),
                4318,
                1,
                &[41001],
                &[41002],
                99999
            ),
            LoopbackPeer::HostPid(41001)
        );
        // A new accepted connection (conn_id=4) reusing port 50000 must NOT get conn 1's cached PID.
        assert_eq!(
            cache.resolve_in_root(
                &dir,
                4,
                SocketAddr::from(([127, 0, 0, 1], 50000)),
                4318,
                1,
                &[41001],
                &[41002],
                99999
            ),
            LoopbackPeer::Unknown
        );
        // retain_live keeps live PID 41001 cached across PID-set churn, evicts exited PID 41002
        // and stale NotAnyTracked (conn 3) so newly discovered containers re-resolve.
        let live = BTreeSet::from([41001]);
        cache.retain_live(&live);
        assert_eq!(
            cache.get_cached(1, SocketAddr::from(([127, 0, 0, 1], 50000)), 4318, 2),
            Some(LoopbackPeer::HostPid(41001))
        );
        assert_eq!(
            cache.get_cached(2, SocketAddr::from(([127, 0, 0, 1], 50001)), 4318, 2),
            None
        );
        assert_eq!(
            cache.get_cached(3, SocketAddr::from(([127, 0, 0, 1], 50002)), 4318, 2),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_fib_trie_local_ipv4_and_if_inet6() {
        let fib = "\
Main:
  +-- 172.17.0.0/16 2 0 2
     |-- 172.17.0.0
        /16 link UNICAST
Local:
  +-- 0.0.0.0/0 2 1 2
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
     +-- 172.17.0.0/16 2 0 2
        |-- 172.17.0.4
           /32 host LOCAL
        |-- 172.17.255.255
           /32 link BROADCAST
";
        assert_eq!(
            parse_proc_net_fib_trie_local_ips(fib),
            vec![Ipv4Addr::new(172, 17, 0, 4)]
        );

        let inet6 = "\
00000000000000000000000000000001 01 80 10 80       lo
fe800000000000000242ac11fffe0004 02 40 20 80     eth0
fd000000000000000000000000000042 02 40 00 80     eth0
";
        assert_eq!(
            parse_proc_net_if_inet6(inet6),
            vec!["fd00::42".parse::<Ipv6Addr>().unwrap()]
        );
    }

    #[test]
    fn otlp_http_keep_alive_reuses_conn_id_and_new_connection_gets_fresh_conn_id() {
        use std::sync::Arc;
        use tokio::sync::{mpsc, watch};

        use crate::{
            identity::{ObservedPidContext, PidIdentityResolver},
            normalizer::{TelemetryEvent, TelemetryStats},
            otlp::spawn_otlp_http,
        };

        struct RecordingResolver(Mutex<Vec<u64>>);
        impl PidIdentityResolver for RecordingResolver {
            fn resolve_pid(&self, _pid: u32) -> Option<ObservedPidContext> {
                None
            }

            fn resolve_loopback_peer(
                &self,
                conn_id: u64,
                _peer: SocketAddr,
                _local_port: u16,
            ) -> LoopbackPeer {
                self.0.lock().unwrap().push(conn_id);
                LoopbackPeer::HostPid(42_424)
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, mut rx) = mpsc::channel(16);
            let stats = Arc::new(TelemetryStats::default());
            let resolver = Arc::new(RecordingResolver(Mutex::new(Vec::new())));
            let (stop_tx, stop_rx) = watch::channel(false);
            let addr = spawn_otlp_http(
                "127.0.0.1:0".parse().unwrap(),
                false,
                Arc::new(Mutex::new(tx)),
                Arc::clone(&stats),
                Some(Arc::clone(&resolver) as Arc<dyn PidIdentityResolver>),
                stop_rx,
            )
            .await
            .unwrap();

            let body = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"body":{"stringValue":"hi"}}]}]}]}"#;
            tokio::task::spawn_blocking(move || {
                // Shared ureq agent reuses one HTTP/1.1 keep-alive connection once
                // each response body is read to EOF.
                let agent1 = ureq::Agent::new_with_defaults();
                for _ in 0..2 {
                    let mut resp = agent1
                        .post(&format!("http://{addr}/v1/logs"))
                        .header("Content-Type", "application/json")
                        .send(body)
                        .unwrap();
                    assert_eq!(resp.status().as_u16(), 200);
                    let _ = resp.body_mut().read_to_string().unwrap();
                }
                // Separate ureq agent opens a fresh TCP connection.
                let agent2 = ureq::Agent::new_with_defaults();
                let mut resp = agent2
                    .post(&format!("http://{addr}/v1/logs"))
                    .header("Content-Type", "application/json")
                    .send(body)
                    .unwrap();
                assert_eq!(resp.status().as_u16(), 200);
                let _ = resp.body_mut().read_to_string().unwrap();
            })
            .await
            .unwrap();

            let seen = resolver.0.lock().unwrap().clone();
            assert_eq!(seen.len(), 3);
            assert_ne!(seen[0], 0);
            assert_eq!(
                seen[0], seen[1],
                "keep-alive requests must share the same conn_id"
            );
            assert_ne!(
                seen[1], seen[2],
                "a newly accepted TCP connection must get a distinct conn_id"
            );
            for _ in 0..3 {
                let TelemetryEvent::Log(log) = rx.try_recv().unwrap() else {
                    panic!("expected log");
                };
                assert!(log.sender.kernel_verified_pid);
                assert_eq!(log.sender.pid, Some(42_424));
            }
            let _ = stop_tx.send(true);
        });
    }
}
