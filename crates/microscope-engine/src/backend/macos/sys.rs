//! Sole `unsafe` FFI module for the macOS arm64 backend.
//!
//! All Darwin `libSystem` / Mach syscalls live here behind safe Rust wrappers so
//! the rest of `backend::macos` remains `#![deny(unsafe_code)]`.

#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_int, c_long, c_short, c_uint, c_void};
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const O_NONBLOCK: c_int = 0x4;
pub const O_NOFOLLOW: c_int = 0x100;
pub const O_DIRECTORY: c_int = 0x10_0000;
pub const O_CLOEXEC: c_int = 0x100_0000;

const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;

const SEEK_HOLE: c_int = 3;
const SEEK_DATA: c_int = 4;

const SC_PAGESIZE: c_int = 29;
const X_OK: c_int = 1;

const CLOCK_MONOTONIC: c_int = 6;
const CLOCK_THREAD_CPUTIME_ID: c_int = 16;

const POLLIN: c_short = 0x1;
const POLLOUT: c_short = 0x4;

const AF_INET: c_int = 2;
const AF_INET6: c_int = 30;
const SOCK_STREAM: c_int = 1;
const SOL_SOCKET: c_int = 0xffff;
const SO_ERROR: c_int = 0x1007;

const EINTR: c_int = 4;
const EINPROGRESS: c_int = 36;
pub const ESRCH: c_int = 3;

const RUSAGE_SELF: c_int = 0;

const CTL_KERN: c_int = 1;
const KERN_PROCARGS2: c_int = 49;

const PROC_ALL_PIDS: c_uint = 1;
const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDTASKINFO: c_int = 4;
#[cfg(test)]
const PROC_PIDTHREADINFO: c_int = 5;
const PROC_PIDLISTTHREADS: c_int = 6;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROX_FDTYPE_SOCKET: u32 = 2;
const SOCKINFO_TCP: i32 = 2;
const IPPROTO_TCP: i32 = 6;
const TSI_S_LISTEN: i32 = 1;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeVal {
    tv_sec: i64,
    tv_usec: i32,
    _pad: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rusage {
    ru_utime: TimeVal,
    ru_stime: TimeVal,
    _rest: [u64; 14],
}

/// Binary layout of `struct proc_bsdinfo` on macOS arm64 (136 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    _rfu_1: u32,
    pbi_comm: [u8; 16],
    pbi_name: [u8; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "matches POSIX sockaddr_in layout"
)]
struct SockAddrIn {
    sin_len: u8,
    sin_family: u8,
    sin_port: u16,
    sin_addr: u32,
    sin_zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "matches POSIX sockaddr_in6 layout"
)]
struct SockAddrIn6 {
    sin6_len: u8,
    sin6_family: u8,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

unsafe extern "C" {
    fn clock_gettime_nsec_np(clock_id: c_int) -> u64;
    fn sysconf(name: c_int) -> c_long;
    fn gethostname(name: *mut c_char, namelen: usize) -> c_int;
    fn geteuid() -> u32;
    fn pthread_threadid_np(thread: *mut c_void, thread_id: *mut u64) -> c_int;
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;
    fn sysctl(
        name: *const c_int,
        namelen: c_uint,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;
    fn proc_listpids(
        r#type: c_uint,
        typeinfo: u32,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidfdinfo(
        pid: c_int,
        fd: c_int,
        flavor: c_int,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    fn mkfifo(path: *const c_char, mode: u16) -> c_int;
    fn access(path: *const c_char, mode: c_int) -> c_int;
    fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_uint, timeout: c_int) -> c_int;
    fn socket(domain: c_int, r#type: c_int, protocol: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const c_void, addrlen: u32) -> c_int;
    fn getsockopt(
        fd: c_int,
        level: c_int,
        option_name: c_int,
        option_value: *mut c_void,
        option_len: *mut u32,
    ) -> c_int;
    fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
}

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

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

fn c_bytes_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(bytes.get(..end).unwrap_or_default()).into_owned()
}

#[must_use]
pub fn monotonic_ns() -> u64 {
    // SAFETY: `clock_gettime_nsec_np` is a thread-safe libSystem clock query.
    unsafe { clock_gettime_nsec_np(CLOCK_MONOTONIC) }
}

#[must_use]
pub fn page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let value = unsafe { sysconf(SC_PAGESIZE) };
    usize::try_from(value)
        .ok()
        .filter(|&v| v > 0)
        .unwrap_or(16384)
}

#[must_use]
pub fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { geteuid() }
}

#[must_use]
pub fn current_thread_id() -> u32 {
    let mut tid = 0_u64;
    // SAFETY: Passing NULL queries the current thread's 64-bit Darwin thread ID.
    let _ = unsafe { pthread_threadid_np(std::ptr::null_mut(), &raw mut tid) };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "legacy 32-bit caller token"
    )]
    {
        tid as u32
    }
}

#[must_use]
pub fn hostname() -> Option<String> {
    let mut buf = [0_u8; 256];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let rc = unsafe { gethostname(buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let name = c_bytes_to_string(&buf);
    (!name.is_empty()).then_some(name)
}

#[must_use]
pub fn os_product_version() -> Option<String> {
    let key = CString::new("kern.osproductversion").ok()?;
    let mut len = 0_usize;
    // SAFETY: Passing NULL queries required buffer length for `kern.osproductversion`.
    if unsafe {
        sysctlbyname(
            key.as_ptr(),
            std::ptr::null_mut(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    } != 0
        || len == 0
    {
        return None;
    }
    let mut buf = vec![0_u8; len];
    // SAFETY: `buf` has capacity `len` as reported by the previous `sysctlbyname`.
    if unsafe {
        sysctlbyname(
            key.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    } != 0
    {
        return None;
    }
    let version = c_bytes_to_string(buf.get(..len).unwrap_or(&buf));
    (!version.is_empty()).then_some(version)
}

#[must_use]
pub fn process_path(pid: u32) -> Option<PathBuf> {
    let raw = c_int::try_from(pid).ok()?;
    let mut buf = vec![0_u8; PROC_PIDPATHINFO_MAXSIZE];
    let cap = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is valid for writes of `cap` bytes.
    let n = unsafe { proc_pidpath(raw, buf.as_mut_ptr().cast::<c_void>(), cap) };
    if n <= 0 {
        return None;
    }
    let len = usize::try_from(n).ok()?;
    let slice = buf.get(..len)?;
    let path = std::ffi::OsStr::from_bytes(slice);
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn bsd_info(pid: u32) -> Option<ProcBsdInfo> {
    let raw = c_int::try_from(pid).ok()?;
    let mut info = ProcBsdInfo::default();
    let size = c_int::try_from(size_of::<ProcBsdInfo>()).ok()?;
    // SAFETY: `info` is `#[repr(C)]` matching `struct proc_bsdinfo` (136 bytes).
    let n = unsafe {
        proc_pidinfo(
            raw,
            PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    (n == size).then_some(info)
}

#[must_use]
pub fn process_start_time(pid: i32) -> Option<u64> {
    let pid = u32::try_from(pid).ok()?;
    let info = bsd_info(pid)?;
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

#[must_use]
pub fn process_exited(pid: u32) -> bool {
    bsd_info(pid).is_none()
}

#[must_use]
pub fn list_all_pids() -> Vec<u32> {
    // SAFETY: Passing NULL queries the current byte count needed for PIDs.
    let bytes = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Vec::new();
    }
    let count = usize::try_from(bytes)
        .unwrap_or(0)
        .div_ceil(size_of::<c_int>())
        .saturating_add(64);
    let mut pids = vec![0_i32; count];
    let cap = c_int::try_from(pids.len().saturating_mul(size_of::<c_int>())).unwrap_or(c_int::MAX);
    // SAFETY: `pids` is valid for writes of `cap` bytes.
    let actual =
        unsafe { proc_listpids(PROC_ALL_PIDS, 0, pids.as_mut_ptr().cast::<c_void>(), cap) };
    if actual <= 0 {
        return Vec::new();
    }
    let used = usize::try_from(actual).unwrap_or(0) / size_of::<c_int>();
    pids.into_iter()
        .take(used)
        .filter_map(|p| u32::try_from(p).ok().filter(|&p| p > 0))
        .collect()
}

#[must_use]
pub fn list_user_processes() -> Vec<ProcessSummary> {
    let uid = effective_uid();
    let mut out = Vec::new();
    for pid in list_all_pids() {
        let Some(info) = bsd_info(pid) else {
            continue;
        };
        if info.pbi_uid != uid {
            continue;
        }
        let name = {
            let full = c_bytes_to_string(&info.pbi_name);
            if full.is_empty() {
                c_bytes_to_string(&info.pbi_comm)
            } else {
                full
            }
        };
        let path = process_path(pid);
        let start_time_us = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        out.push(ProcessSummary {
            pid: info.pbi_pid,
            ppid: info.pbi_ppid,
            uid: info.pbi_uid,
            name,
            path,
            start_time_us,
        });
    }
    out.sort_by_key(|p| p.pid);
    out
}

#[must_use]
pub fn process_threads(pid: u32) -> Vec<u64> {
    let Ok(raw) = c_int::try_from(pid) else {
        return Vec::new();
    };
    let mut cap = 64_usize;
    loop {
        let mut tids = vec![0_u64; cap];
        let bytes =
            c_int::try_from(tids.len().saturating_mul(size_of::<u64>())).unwrap_or(c_int::MAX);
        // SAFETY: `tids` is valid for writes of `bytes` bytes.
        let n = unsafe {
            proc_pidinfo(
                raw,
                PROC_PIDLISTTHREADS,
                0,
                tids.as_mut_ptr().cast::<c_void>(),
                bytes,
            )
        };
        if n <= 0 {
            return Vec::new();
        }
        let used = usize::try_from(n).unwrap_or(0) / size_of::<u64>();
        if used < cap || cap >= 16_384 {
            tids.truncate(used);
            tids.sort_unstable();
            return tids;
        }
        cap = cap.saturating_mul(2);
    }
}

/// Reads resident memory, CPU time, and thread count for `pid` via `PROC_PIDTASKINFO`.
#[must_use]
pub fn process_task_stats(pid: u32) -> Option<ProcessTaskStats> {
    let raw = c_int::try_from(pid).ok()?;
    let mut buf = [0_u8; 96];
    let size = c_int::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is 96 bytes matching `sizeof(struct proc_taskinfo)` on Darwin arm64.
    let n = unsafe {
        proc_pidinfo(
            raw,
            PROC_PIDTASKINFO,
            0,
            buf.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    if usize::try_from(n).ok()? < buf.len() {
        return None;
    }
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

/// Returns all local TCP listening ports owned by `pid` via `PROC_PIDLISTFDS`
/// and `PROC_PIDFDSOCKETINFO`.
#[must_use]
pub fn list_listening_tcp_ports(pid: u32) -> Vec<u16> {
    let Ok(raw) = c_int::try_from(pid) else {
        return Vec::new();
    };
    // SAFETY: Passing NULL queries the byte size required for `PROC_PIDLISTFDS`.
    let needed = unsafe { proc_pidinfo(raw, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Vec::new();
    }
    let count = (usize::try_from(needed).unwrap_or(0) / size_of::<ProcFdInfo>()).saturating_add(16);
    let mut fds = vec![ProcFdInfo::default(); count];
    let bytes = c_int::try_from(fds.len().saturating_mul(size_of::<ProcFdInfo>())).unwrap_or(0);
    // SAFETY: `fds` has capacity `bytes`.
    let actual = unsafe {
        proc_pidinfo(
            raw,
            PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast::<c_void>(),
            bytes,
        )
    };
    if actual <= 0 {
        return Vec::new();
    }
    let used = usize::try_from(actual).unwrap_or(0) / size_of::<ProcFdInfo>();
    fds.truncate(used);

    let mut ports = Vec::new();
    let mut sock_buf = [0_u8; 792];
    let sock_size = c_int::try_from(sock_buf.len()).unwrap_or(0);
    for entry in &fds {
        if entry.proc_fdtype != PROX_FDTYPE_SOCKET {
            continue;
        }
        // SAFETY: `sock_buf` is 792 bytes matching `sizeof(struct socket_fdinfo)` on Darwin arm64.
        let n = unsafe {
            proc_pidfdinfo(
                raw,
                entry.proc_fd,
                PROC_PIDFDSOCKETINFO,
                sock_buf.as_mut_ptr().cast::<c_void>(),
                sock_size,
            )
        };
        if usize::try_from(n).unwrap_or(0) < sock_buf.len() {
            continue;
        }
        let read_i32 = |off: usize| -> Option<i32> {
            let bytes: [u8; 4] = sock_buf.get(off..off + 4)?.try_into().ok()?;
            Some(i32::from_ne_bytes(bytes))
        };
        if read_i32(180) != Some(IPPROTO_TCP)
            || read_i32(256) != Some(SOCKINFO_TCP)
            || read_i32(344) != Some(TSI_S_LISTEN)
        {
            continue;
        }
        if let Some(raw_port) = read_i32(268) {
            let port = u16::from_be(u16::try_from(raw_port & 0xffff).unwrap_or(0));
            if port > 0 {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Reads the raw `KERN_PROCARGS2` buffer for `pid` and splits it into
/// `(nul_separated_cmdline, nul_separated_environ)`.
pub fn process_args_and_env(pid: u32) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let raw = c_int::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    let mib = [CTL_KERN, KERN_PROCARGS2, raw];
    let mut size = 0_usize;
    // SAFETY: Queries required buffer size for `KERN_PROCARGS2`.
    if unsafe {
        sysctl(
            mib.as_ptr(),
            3,
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0_u8; size.max(16)];
    let mut actual = buf.len();
    // SAFETY: `buf` has capacity `actual` bytes.
    if unsafe {
        sysctl(
            mib.as_ptr(),
            3,
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut actual,
            std::ptr::null(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(actual);
    parse_procargs2(&buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed KERN_PROCARGS2"))
}

fn parse_procargs2(buf: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let argc_bytes: [u8; 4] = buf.get(..4)?.try_into().ok()?;
    let argc = usize::try_from(i32::from_ne_bytes(argc_bytes)).ok()?;
    let mut pos = 4_usize;
    // Skip exec_path (NUL-terminated) and trailing NUL padding bytes.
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

pub fn mkfifo_0600(path: &Path) -> io::Result<()> {
    let c = c_path(path)?;
    // SAFETY: `c` is a valid NUL-terminated path.
    if unsafe { mkfifo(c.as_ptr(), 0o600) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn access_executable(path: &Path) -> bool {
    let Ok(c) = c_path(path) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path.
    unsafe { access(c.as_ptr(), X_OK) == 0 }
}

pub fn sparse_file_holes(file: &std::fs::File, len: u64) -> Vec<Range<u64>> {
    let fd = file.as_raw_fd();
    let seek = |offset: u64, whence: c_int| -> Option<u64> {
        let offset = i64::try_from(offset).ok()?;
        // SAFETY: `fd` is borrowed from a live `std::fs::File`.
        let found = unsafe { lseek(fd, offset, whence) };
        u64::try_from(found).ok()
    };
    let mut holes = Vec::new();
    let mut offset = 0;
    while offset < len {
        let Some(hole) = seek(offset, SEEK_HOLE).filter(|hole| *hole < len) else {
            break;
        };
        let data = seek(hole, SEEK_DATA).unwrap_or(len).min(len);
        if data <= hole {
            break;
        }
        holes.push(hole..data);
        offset = data;
    }
    holes
}

pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFL)` / `fcntl(F_SETFL)` on a valid descriptor; Darwin arm64 variadic signature is exact.
    let flags = unsafe { fcntl(fd, F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fcntl(F_SETFL)` updates the file status flags on a valid open descriptor.
    if unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn poll_single(
    fd: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    timeout: Duration,
) -> io::Result<bool> {
    let mut events: c_short = 0;
    if readable {
        events |= POLLIN;
    }
    if writable {
        events |= POLLOUT;
    }
    let ms = c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX);
    let mut pfd = [PollFd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    }];
    loop {
        // SAFETY: `pfd` points to 1 initialized `PollFd` with a valid borrowed descriptor.
        let rc = unsafe { poll(pfd.as_mut_ptr(), 1, ms) };
        if rc >= 0 {
            return Ok(pfd[0].revents != 0);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(EINTR) {
            return Err(err);
        }
    }
}

pub fn poll_two(
    socket: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    wake: BorrowedFd<'_>,
) -> io::Result<(bool, bool)> {
    let mut events: c_short = 0;
    if readable {
        events |= POLLIN;
    }
    if writable {
        events |= POLLOUT;
    }
    let mut pfds = [
        PollFd {
            fd: socket.as_raw_fd(),
            events,
            revents: 0,
        },
        PollFd {
            fd: wake.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `pfds` points to 2 initialized `PollFd` entries with valid borrowed descriptors.
        let rc = unsafe { poll(pfds.as_mut_ptr(), 2, -1) };
        if rc >= 0 {
            return Ok((pfds[0].revents != 0, pfds[1].revents != 0));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(EINTR) {
            return Err(err);
        }
    }
}

pub fn connect_nonblocking_socket(address: SocketAddr) -> io::Result<OwnedFd> {
    let domain = if address.is_ipv4() { AF_INET } else { AF_INET6 };
    // SAFETY: Standard POSIX `socket(2)` call.
    let raw = unsafe { socket(domain, SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created owned socket descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_nonblocking(fd.as_raw_fd())?;
    let rc = match address {
        SocketAddr::V4(v4) => {
            let sa = SockAddrIn {
                sin_len: 16,
                sin_family: u8::try_from(AF_INET).unwrap_or(2),
                sin_port: v4.port().to_be(),
                sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                sin_zero: [0; 8],
            };
            // SAFETY: `sa` is initialized `sockaddr_in` of length 16.
            unsafe { connect(fd.as_raw_fd(), (&raw const sa).cast::<c_void>(), 16) }
        }
        SocketAddr::V6(v6) => {
            let sa = SockAddrIn6 {
                sin6_len: 28,
                sin6_family: u8::try_from(AF_INET6).unwrap_or(30),
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: v6.ip().octets(),
                sin6_scope_id: v6.scope_id(),
            };
            // SAFETY: `sa` is initialized `sockaddr_in6` of length 28.
            unsafe { connect(fd.as_raw_fd(), (&raw const sa).cast::<c_void>(), 28) }
        }
    };
    if rc == 0 {
        return Ok(fd);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(EINPROGRESS) {
        Ok(fd)
    } else {
        Err(err)
    }
}

pub fn socket_error(fd: BorrowedFd<'_>) -> io::Result<Option<io::Error>> {
    let mut err_code: c_int = 0;
    let mut len: u32 = u32::try_from(size_of::<c_int>()).unwrap_or(4);
    // SAFETY: `err_code` and `len` are valid initialized out-params for `SO_ERROR`.
    if unsafe {
        getsockopt(
            fd.as_raw_fd(),
            SOL_SOCKET,
            SO_ERROR,
            (&raw mut err_code).cast::<c_void>(),
            &raw mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if err_code == 0 {
        Ok(None)
    } else {
        Ok(Some(io::Error::from_raw_os_error(err_code)))
    }
}

#[must_use]
pub fn process_cpu() -> Duration {
    let mut usage = Rusage::default();
    // SAFETY: `usage` matches `struct rusage` (144 bytes) on macOS arm64.
    if unsafe { getrusage(RUSAGE_SELF, &raw mut usage) } != 0 {
        return Duration::ZERO;
    }
    let to_dur = |tv: TimeVal| {
        let secs = u64::try_from(tv.tv_sec).unwrap_or(0);
        let micros = u32::try_from(tv.tv_usec).unwrap_or(0);
        Duration::new(secs, micros.saturating_mul(1000))
    };
    to_dur(usage.ru_utime).saturating_add(to_dur(usage.ru_stime))
}

#[must_use]
pub fn thread_cpu() -> Duration {
    // SAFETY: `clock_gettime_nsec_np` is a thread-safe libSystem clock query.
    Duration::from_nanos(unsafe { clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) })
}

#[cfg(test)]
#[must_use]
pub fn has_thread_named(pid: u32, needle: &str) -> bool {
    let Ok(raw_pid) = c_int::try_from(pid) else {
        return false;
    };
    for tid in process_threads(pid) {
        let mut raw = [0_u8; 112];
        // SAFETY: `raw` is 112 bytes matching `sizeof(struct proc_threadinfo)` on macOS arm64;
        // `pth_name` lives at bytes 48..112.
        let rc = unsafe {
            proc_pidinfo(
                raw_pid,
                PROC_PIDTHREADINFO,
                tid,
                raw.as_mut_ptr().cast::<c_void>(),
                112,
            )
        };
        if rc == 112 {
            let name_bytes = &raw[48..112];
            let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(64);
            if let Ok(name) = std::str::from_utf8(&name_bytes[..end])
                && name == needle
            {
                return true;
            }
        }
    }
    false
}

/// Reads memory from the current process via `mach_vm_read_overwrite`, or
/// reports `ESRCH` if `pid` has already exited (Phase 4/5 extends this to
/// arbitrary traced tasks via `MacosTask`).
pub fn read_process_memory(pid: u32, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
    if process_exited(pid) {
        return Err(io::Error::from_raw_os_error(ESRCH));
    }
    if pid != std::process::id() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            super::LIVE_PROFILE_UNAVAILABLE,
        ));
    }
    if buffer.is_empty() {
        return Ok(0);
    }
    let mut out_size: mach2::vm_types::mach_vm_size_t = 0;
    // SAFETY: `mach_vm_read_overwrite` safely copies from our own task's virtual address
    // `address` into `buffer`, returning `KERN_INVALID_ADDRESS` on unmapped pages instead
    // of faulting.
    let kr = unsafe {
        mach2::vm::mach_vm_read_overwrite(
            mach2::traps::mach_task_self(),
            address,
            buffer.len() as u64,
            buffer.as_mut_ptr() as u64,
            &raw mut out_size,
        )
    };
    if kr == mach2::kern_return::KERN_SUCCESS {
        Ok(usize::try_from(out_size)
            .unwrap_or(buffer.len())
            .min(buffer.len()))
    } else {
        Err(io::Error::from_raw_os_error(14)) // EFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_host_queries_work() {
        let t1 = monotonic_ns();
        let t2 = monotonic_ns();
        assert!(t1 > 0 && t2 >= t1);
        assert!(page_size() >= 4096);
        assert!(os_product_version().is_some());
        assert!(hostname().is_some());
        assert!(current_thread_id() > 0);
        let me = std::process::id();
        assert!(process_path(me).is_some());
        assert!(process_start_time(i32::try_from(me).unwrap()).is_some());
        assert!(!process_exited(me));
        assert!(!process_threads(me).is_empty());
        assert!(list_user_processes().iter().any(|p| p.pid == me));
    }

    #[test]
    fn darwin_procargs2_parses_self_cmdline_and_env() {
        let (cmd, env) = process_args_and_env(std::process::id()).expect("procargs2");
        assert!(!cmd.is_empty());
        assert!(!env.is_empty());
    }
}
