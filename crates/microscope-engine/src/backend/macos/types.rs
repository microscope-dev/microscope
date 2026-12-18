//! Safe Darwin data types and byte-slice parsers shared by `backend::macos`.

#![allow(dead_code)]

use std::fmt;
use std::path::PathBuf;

pub const KERN_SUCCESS: i32 = 0;
pub const KERN_INVALID_TASK: i32 = 16;
pub const MACH_RCV_TIMED_OUT: i32 = 0x1000_4003;

pub const VM_PROT_READ: i32 = 1;
pub const VM_PROT_WRITE: i32 = 2;
pub const VM_PROT_EXECUTE: i32 = 4;
pub const VM_PROT_COPY: i32 = 0x10;

pub const EXC_MASK_BAD_ACCESS: u32 = 1 << 1;
pub const EXC_MASK_BAD_INSTRUCTION: u32 = 1 << 2;
pub const EXC_MASK_ARITHMETIC: u32 = 1 << 3;
pub const EXC_MASK_SOFTWARE: u32 = 1 << 5;
pub const EXC_MASK_BREAKPOINT: u32 = 1 << 6;
pub const EXC_MASK_CRASH: u32 = 1 << 10;

pub const ARM_DEBUG_STATE64_FLAVOR: i32 = 15;
pub const ARM_DEBUG_STATE64_COUNT: u32 = 130;
pub const ARM_NEON_STATE64_FLAVOR: i32 = 17;
pub const ARM_NEON_STATE64_COUNT: u32 = 132;
pub const ARM_NEON_STATE64_BYTES: usize = 528;

/// Basic process metadata from `proc_pidinfo(PROC_PIDTBSDINFO)` + `proc_pidpath`.
#[derive(Debug, Clone)]
pub struct ProcessSummary {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub name: String,
    pub path: Option<PathBuf>,
    pub start_time_us: u64,
}

/// Process resource counters from `proc_pidinfo(PROC_PIDTASKINFO)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessTaskStats {
    pub rss_bytes: u64,
    pub total_cpu_ns: u64,
    pub threads: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernError(pub i32);

impl KernError {
    #[must_use]
    pub const fn is_invalid_task(self) -> bool {
        self.0 == KERN_INVALID_TASK || self.0 == 0x1000_0003
    }

    #[must_use]
    pub const fn is_timed_out(self) -> bool {
        self.0 == MACH_RCV_TIMED_OUT
    }
}

impl fmt::Display for KernError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mach kernel error {:#x} ({})", self.0, self.0)
    }
}

impl std::error::Error for KernError {}

/// Binary layout matching `arm_debug_state64_t` (520 bytes on Apple SDK 14.4).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArmDebugState64 {
    pub bvr: [u64; 16],
    pub bcr: [u64; 16],
    pub wvr: [u64; 16],
    pub wcr: [u64; 16],
    pub mdscr_el1: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadBasicInfo {
    pub user_time_us: u64,
    pub system_time_us: u64,
    pub cpu_usage: i32,
    pub run_state: i32,
    pub flags: i32,
    pub suspend_count: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskEventsInfo {
    pub faults: i32,
    pub pageins: i32,
    pub cow_faults: i32,
    pub messages_sent: i32,
    pub messages_received: i32,
    pub syscalls_mach: i32,
    pub syscalls_unix: i32,
    pub csw: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmRegionInfo {
    pub address: u64,
    pub size: u64,
    pub protection: i32,
    pub max_protection: i32,
}

#[must_use]
pub fn c_bytes_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(bytes.get(..end).unwrap_or_default()).into_owned()
}

#[must_use]
pub fn parse_procargs2(buf: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let argc_bytes: [u8; 4] = buf.get(..4)?.try_into().ok()?;
    let argc = usize::try_from(i32::from_ne_bytes(argc_bytes)).ok()?;
    let mut pos = 4_usize;
    while *buf.get(pos)? != 0 {
        pos += 1;
    }
    while buf.get(pos) == Some(&0) {
        pos += 1;
    }
    let mut cmdline = Vec::new();
    for _ in 0..argc {
        let start = pos;
        while pos < buf.len() && buf.get(pos) != Some(&0) {
            pos += 1;
        }
        cmdline.extend_from_slice(buf.get(start..pos)?);
        cmdline.push(0);
        if pos < buf.len() {
            pos += 1;
        }
    }
    let mut environ = Vec::new();
    while pos < buf.len() {
        let start = pos;
        while pos < buf.len() && buf.get(pos) != Some(&0) {
            pos += 1;
        }
        if pos > start {
            environ.extend_from_slice(buf.get(start..pos)?);
            environ.push(0);
        }
        if pos < buf.len() {
            pos += 1;
        }
    }
    Some((cmdline, environ))
}

#[must_use]
pub fn parse_proc_taskinfo(buf: &[u8; 96]) -> Option<ProcessTaskStats> {
    let u64_at = |off: usize| -> Option<u64> {
        let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
        Some(u64::from_ne_bytes(bytes))
    };
    let thread_bytes: [u8; 4] = buf.get(84..88)?.try_into().ok()?;
    let rss_bytes = u64_at(8)?;
    let total_user = u64_at(16)?;
    let total_system = u64_at(24)?;
    let threads = u32::try_from(i32::from_ne_bytes(thread_bytes))
        .unwrap_or(1)
        .max(1);
    Some(ProcessTaskStats {
        rss_bytes,
        total_cpu_ns: total_user.saturating_add(total_system),
        threads,
    })
}

#[must_use]
pub fn parse_listening_tcp_port(sock_buf: &[u8; 792]) -> Option<u16> {
    const IPPROTO_TCP: i32 = 6;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    let i32_at = |off: usize| -> Option<i32> {
        let bytes: [u8; 4] = sock_buf.get(off..off + 4)?.try_into().ok()?;
        Some(i32::from_ne_bytes(bytes))
    };
    if i32_at(180) != Some(IPPROTO_TCP)
        || i32_at(256) != Some(SOCKINFO_TCP)
        || i32_at(344) != Some(TSI_S_LISTEN)
    {
        return None;
    }
    let raw_port = i32_at(268)?;
    let port = u16::from_be(u16::try_from(raw_port & 0xffff).unwrap_or(0));
    (port > 0).then_some(port)
}

pub fn parse_listening_loopback_socket(sock_buf: &[u8; 792]) -> Option<std::net::SocketAddr> {
    const INI_IPV4: u8 = 1;
    const INI_IPV6: u8 = 2;
    let port = parse_listening_tcp_port(sock_buf)?;
    let vflag = *sock_buf.get(288)?;
    if (vflag & INI_IPV4) != 0 {
        let octets: [u8; 4] = sock_buf.get(324..328)?.try_into().ok()?;
        let addr = std::net::Ipv4Addr::from(octets);
        if addr.is_loopback() {
            return Some(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                addr, port,
            )));
        }
    }
    if (vflag & INI_IPV6) != 0 {
        let octets: [u8; 16] = sock_buf.get(312..328)?.try_into().ok()?;
        let addr = std::net::Ipv6Addr::from(octets);
        if addr.is_loopback() {
            return Some(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                addr, port, 0, 0,
            )));
        }
    }
    None
}

/// Checks whether an embedded Mach-O XML entitlements plist grants boolean `true`
/// for `key` (for example `com.apple.security.cs.debugger`).
#[must_use]
pub fn plist_has_true_entitlement(xml: &str, key: &str) -> bool {
    let needle = format!("<key>{key}</key>");
    let Some(pos) = xml.find(&needle) else {
        return false;
    };
    let rest = xml
        .get(pos.saturating_add(needle.len())..)
        .unwrap_or_default()
        .trim_start();
    rest.starts_with("<true/>") || rest.starts_with("<true />")
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ProcBsdInfo {
    pub(super) pbi_flags: u32,
    pub(super) pbi_status: u32,
    pub(super) pbi_xstatus: u32,
    pub(super) pbi_pid: u32,
    pub(super) pbi_ppid: u32,
    pub(super) pbi_uid: u32,
    pub(super) pbi_gid: u32,
    pub(super) pbi_ruid: u32,
    pub(super) pbi_rgid: u32,
    pub(super) pbi_svuid: u32,
    pub(super) pbi_svgid: u32,
    pub(super) _rfu_1: u32,
    pub(super) pbi_comm: [u8; 16],
    pub(super) pbi_name: [u8; 32],
    pub(super) pbi_nfiles: u32,
    pub(super) pbi_pgid: u32,
    pub(super) pbi_pjobc: u32,
    pub(super) e_tdev: u32,
    pub(super) e_tpgid: u32,
    pub(super) pbi_nice: i32,
    pub(super) pbi_start_tvsec: u64,
    pub(super) pbi_start_tvusec: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ProcFdInfo {
    pub(super) proc_fd: i32,
    pub(super) proc_fdtype: u32,
}

#[repr(C, align(8))]
pub(super) struct AlignedBytes<const N: usize>(pub(super) [u8; N]);

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SigAction {
    pub(super) handler: usize,
    pub(super) mask: u32,
    pub(super) flags: std::ffi::c_int,
}

/// Snapshot of Darwin `proc_pid_rusage(RUSAGE_INFO_V4)` counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RusageCounters {
    pub instructions: u64,
    pub cycles: u64,
    pub user_time_ns: u64,
    pub system_time_ns: u64,
}
