//! Sole `unsafe` FFI module for the macOS arm64 backend.
//!
//! All Darwin-specific Mach, `libproc`, `sysctl`, `csops`, `ptrace`, and
//! `kqueue` syscalls live here behind safe Rust wrappers and RAII port guards,
//! keeping the rest of `backend::macos` `#![deny(unsafe_code)]`.

#![allow(
    unsafe_code,
    reason = "sole macOS FFI boundary wrapping Mach, libproc, sysctl, csops, ptrace, and kqueue"
)]

#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

#[allow(
    unused_imports,
    reason = "re-exports shared POSIX helpers under backend::macos::sys for sibling macOS modules"
)]
pub use super::posix::{
    access_executable, connect_nonblocking_socket, effective_uid, hostname, is_process_ptraced,
    kill_process, kqueue_create, kqueue_poll_exit, kqueue_watch_exit,
    list_listening_loopback_sockets, list_listening_tcp_ports, mkfifo_0600, monotonic_ns,
    page_size, poll_single, poll_two, proc_bsd_summary, process_cpu, process_exited,
    process_start_time, set_nonblocking, socket_error, sparse_file_holes, thread_cpu,
    waitpid_status, waitpid_stopped,
};
#[allow(
    unused_imports,
    reason = "re-exports Mach wire constants under backend::macos::sys for sibling macOS modules"
)]
pub use super::types::{
    ARM_DEBUG_STATE64_COUNT, ARM_DEBUG_STATE64_FLAVOR, ARM_NEON_STATE64_BYTES,
    ARM_NEON_STATE64_COUNT, ARM_NEON_STATE64_FLAVOR, ArmDebugState64, EXC_MASK_ARITHMETIC,
    EXC_MASK_BAD_ACCESS, EXC_MASK_BAD_INSTRUCTION, EXC_MASK_BREAKPOINT, EXC_MASK_CRASH,
    EXC_MASK_SOFTWARE, KERN_INVALID_TASK, KERN_SUCCESS, KernError, MACH_RCV_TIMED_OUT,
    ProcessSummary, ProcessTaskStats, RusageCounters, ThreadBasicInfo, VM_PROT_COPY,
    VM_PROT_EXECUTE, VM_PROT_READ, VM_PROT_WRITE, VmRegionInfo,
};
use super::types::{
    AlignedBytes, AlignedBytes16, ProcBsdInfo, ProcFdInfo, SigAction, c_bytes_to_string,
    parse_proc_taskinfo, parse_procargs2,
};
use super::wire::{
    ARM_THREAD_STATE64_BYTES, ARM_THREAD_STATE64_COUNT, ARM_THREAD_STATE64_FLAVOR, ArmThreadState64,
};

pub const O_NONBLOCK: c_int = 0x4;
pub const O_NOFOLLOW: c_int = 0x100;
pub const O_DIRECTORY: c_int = 0x10_0000;
pub const O_CLOEXEC: c_int = 0x100_0000;
pub const ESRCH: c_int = 3;

const CTL_KERN: c_int = 1;
const KERN_PROC: c_int = 14;
const KERN_PROC_PID: c_int = 1;
const KERN_PROCARGS2: c_int = 49;
const PROC_ALL_PIDS: c_uint = 1;
const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDTASKINFO: c_int = 4;
const PROC_PIDLISTTHREADIDS: c_int = 28;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROX_FDTYPE_SOCKET: u32 = 2;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

const THREAD_BASIC_INFO: u32 = 3;
const THREAD_BASIC_INFO_COUNT: u32 = 10;
const THREAD_IDENTIFIER_INFO: u32 = 4;
const THREAD_IDENTIFIER_INFO_COUNT: u32 = 6;
const THREAD_EXTENDED_INFO: u32 = 5;
const THREAD_EXTENDED_INFO_COUNT: u32 = 28;
const TASK_DYLD_INFO: u32 = 17;
const TASK_DYLD_INFO_COUNT: u32 = 5;
const MATTR_CACHE: i32 = 1;
const MATTR_VAL_CACHE_FLUSH: i32 = 6;
const VM_REGION_SUBMAP_SHORT_INFO_COUNT_64: u32 = 12;
const CS_OPS_STATUS: c_uint = 0;
const CS_OPS_ENTITLEMENTS_BLOB: c_uint = 7;
const PT_DETACH: c_int = 11;
const PT_THUPDATE: c_int = 13;
const PT_ATTACHEXC: c_int = 14;
const MACH_SEND_MSG: u32 = 0x0000_0001;
const MACH_RCV_MSG: u32 = 0x0000_0002;
const MACH_RCV_TIMEOUT: u32 = 0x0000_0100;
const SIGSEGV: c_int = 11;
const SA_ONSTACK: c_int = 0x0001;
const SA_SIGINFO: c_int = 0x0040;
const P_LNOATTACH: u32 = 0x0000_1000;
const RUSAGE_INFO_V4: c_int = 4;

unsafe extern "C" {
    fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    fn pthread_self() -> usize;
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
    fn sigaction(sig: c_int, act: *const SigAction, oact: *mut SigAction) -> c_int;
    fn task_suspend2(target_task: u32, suspend_token: *mut u32) -> i32;
    fn task_resume2(suspend_token: u32) -> i32;
    fn pid_for_task(target_task: u32, pid: *mut c_int) -> i32;
    fn thread_suspend(target_act: u32) -> i32;
    fn thread_resume(target_act: u32) -> i32;
    fn csops(pid: c_int, ops: c_uint, useraddr: *mut c_void, usersize: usize) -> c_int;
    fn ptrace(request: c_int, pid: c_int, addr: *mut c_void, data: c_int) -> c_int;
    fn mach_vm_machine_attribute(
        target_task: u32,
        address: u64,
        size: u64,
        attribute: i32,
        value: *mut i32,
    ) -> i32;
    fn task_set_state(target_task: u32, flavor: i32, new_state: *const u32, cnt: u32) -> i32;
    fn task_get_exception_ports(
        task: u32,
        mask: u32,
        masks: *mut u32,
        cnt: *mut u32,
        old_handlers: *mut u32,
        old_behaviors: *mut i32,
        old_flavors: *mut i32,
    ) -> i32;
    fn task_set_exception_ports(
        task: u32,
        mask: u32,
        new_port: u32,
        behavior: i32,
        new_flavor: i32,
    ) -> i32;
    fn thread_info(target_act: u32, flavor: u32, info_out: *mut i32, info_cnt: *mut u32) -> i32;
    fn mach_ports_register(target_task: u32, init_port_set: *const u32, cnt: u32) -> i32;
    fn task_get_special_port(task: u32, which_port: i32, special_port: *mut u32) -> i32;
    fn bootstrap_check_in(bp: u32, service_name: *const c_char, sp: *mut u32) -> i32;
    #[cfg(test)]
    fn mach_port_names(
        task: u32,
        names: *mut *mut u32,
        names_cnt: *mut u32,
        types: *mut *mut u32,
        types_cnt: *mut u32,
    ) -> i32;
    #[cfg(test)]
    fn mach_port_get_refs(task: u32, name: u32, right: u32, refs: *mut u32) -> i32;
}

// ===========================================================================
// Darwin clocks, sysctl, and libproc queries
// ===========================================================================

#[must_use]
pub fn current_thread_id() -> u32 {
    let mut tid = 0_u64;
    // SAFETY: `pthread_threadid_np(NULL, &tid)` queries the current thread and writes 8 bytes to initialized `tid`.
    let _ = unsafe { pthread_threadid_np(std::ptr::null_mut(), &raw mut tid) };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "legacy 32-bit caller token"
    )]
    {
        tid as u32
    }
}

fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    let mut len: usize = 0;
    // SAFETY: `name` is NUL-terminated, `oldp` is NULL (size query), and `&mut len` is valid writable storage.
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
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
    // SAFETY: `name` is NUL-terminated, `buf` is uniquely owned with `len` writable bytes, and `&mut len` holds its byte capacity.
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    } != 0
    {
        return None;
    }
    let text = c_bytes_to_string(&buf);
    (!text.is_empty()).then_some(text)
}

#[must_use]
pub fn os_product_version() -> Option<String> {
    sysctl_string(c"kern.osproductversion")
}

#[must_use]
pub fn cpu_brand_string() -> Option<String> {
    sysctl_string(c"machdep.cpu.brand_string")
}

#[must_use]
pub fn process_path(pid: u32) -> Option<PathBuf> {
    let raw = c_int::try_from(pid).ok()?;
    let mut buf = vec![0_u8; PROC_PIDPATHINFO_MAXSIZE];
    let cap = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is a uniquely owned writable buffer of `cap` (`PROC_PIDPATHINFO_MAXSIZE`) bytes.
    let n = unsafe { proc_pidpath(raw, buf.as_mut_ptr().cast::<c_void>(), cap) };
    if n <= 0 {
        return None;
    }
    let len = usize::try_from(n).ok()?.min(buf.len());
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(buf.get(..len)?)))
}

pub(super) fn proc_bsdinfo(pid: u32) -> Option<ProcBsdInfo> {
    let raw = c_int::try_from(pid).ok()?;
    let mut info = ProcBsdInfo::default();
    let size = c_int::try_from(size_of::<ProcBsdInfo>()).ok()?;
    // SAFETY: `info` is `#[repr(C)]` matching Darwin `struct proc_bsdinfo` (136 bytes) and `size == size_of::<ProcBsdInfo>()`.
    let n = unsafe {
        proc_pidinfo(
            raw,
            PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    (usize::try_from(n).ok()? >= size_of::<ProcBsdInfo>()).then_some(info)
}

#[must_use]
pub fn list_all_pids() -> Vec<u32> {
    // SAFETY: Passing NULL buffer and 0 size performs a Darwin `proc_listpids` byte-length query without writing.
    let needed = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Vec::new();
    }
    let count = (usize::try_from(needed).unwrap_or(0) / size_of::<c_int>()).saturating_add(32);
    let mut raw = vec![0_i32; count];
    let bytes = c_int::try_from(raw.len().saturating_mul(size_of::<c_int>())).unwrap_or(0);
    // SAFETY: `raw` is a uniquely owned `Vec<i32>` of at least `bytes` writable bytes (`bytes <= raw.len() * 4`).
    let actual =
        unsafe { proc_listpids(PROC_ALL_PIDS, 0, raw.as_mut_ptr().cast::<c_void>(), bytes) };
    if actual <= 0 {
        return Vec::new();
    }
    let used = usize::try_from(actual).unwrap_or(0) / size_of::<c_int>();
    let mut pids: Vec<u32> = raw
        .into_iter()
        .take(used)
        .filter_map(|p| u32::try_from(p).ok().filter(|&v| v > 0))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[must_use]
pub fn process_threads(pid: u32) -> Vec<u64> {
    let Ok(raw) = c_int::try_from(pid) else {
        return Vec::new();
    };
    let mut cap = 64_usize;
    loop {
        let mut tids = vec![0_u64; cap];
        let bytes = c_int::try_from(tids.len().saturating_mul(size_of::<u64>())).unwrap_or(0);
        // SAFETY: `tids` is uniquely owned with `tids.len() * 8 >= bytes` writable bytes, 8-byte aligned for `u64` thread IDs.
        let n = unsafe {
            proc_pidinfo(
                raw,
                PROC_PIDLISTTHREADIDS,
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

#[must_use]
pub fn process_task_stats(pid: u32) -> Option<ProcessTaskStats> {
    let raw = c_int::try_from(pid).ok()?;
    let mut buf = [0_u8; 96];
    let size = c_int::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is a 96-byte writable byte array (`size == 96`) matching `sizeof(struct proc_taskinfo)` for `PROC_PIDTASKINFO`.
    let n = unsafe {
        proc_pidinfo(
            raw,
            PROC_PIDTASKINFO,
            0,
            buf.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    (usize::try_from(n).ok()? >= buf.len())
        .then(|| parse_proc_taskinfo(&buf))
        .flatten()
}

pub(super) fn for_each_socket_fd(pid: u32, mut visit: impl FnMut(&[u8; 792])) {
    let Ok(raw) = c_int::try_from(pid) else {
        return;
    };
    // SAFETY: Passing NULL buffer and 0 size queries the required byte length for `PROC_PIDLISTFDS` without writing.
    let needed = unsafe { proc_pidinfo(raw, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return;
    }
    let count = (usize::try_from(needed).unwrap_or(0) / size_of::<ProcFdInfo>()).saturating_add(16);
    let mut fds = vec![ProcFdInfo::default(); count];
    let bytes = c_int::try_from(fds.len().saturating_mul(size_of::<ProcFdInfo>())).unwrap_or(0);
    // SAFETY: `fds` is a uniquely owned `Vec<#[repr(C)] ProcFdInfo>` with at least `bytes` writable bytes.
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
        return;
    }
    fds.truncate(usize::try_from(actual).unwrap_or(0) / size_of::<ProcFdInfo>());
    let mut sock_buf = [0_u8; 792];
    let sock_size = c_int::try_from(sock_buf.len()).unwrap_or(0);
    for entry in &fds {
        if entry.proc_fdtype != PROX_FDTYPE_SOCKET {
            continue;
        }
        // SAFETY: `sock_buf` is a 792-byte writable stack buffer (`sock_size == 792`) matching `sizeof(struct socket_fdinfo)`.
        let n = unsafe {
            proc_pidfdinfo(
                raw,
                entry.proc_fd,
                PROC_PIDFDSOCKETINFO,
                sock_buf.as_mut_ptr().cast::<c_void>(),
                sock_size,
            )
        };
        if usize::try_from(n).unwrap_or(0) >= sock_buf.len() {
            visit(&sock_buf);
        }
    }
}

fn sysctl_mib(mib: &[c_int]) -> io::Result<Vec<u8>> {
    let mib_len = c_uint::try_from(mib.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid sysctl mib length"))?;
    let mut size = 0_usize;
    // SAFETY: `mib` points to `mib_len` readable `c_int`s, `oldp` is NULL (size query), and `&mut size` is valid writable storage.
    if unsafe {
        sysctl(
            mib.as_ptr(),
            mib_len,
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
    // SAFETY: `mib` has `mib_len` readable elements, `buf` is uniquely owned with `actual` writable bytes, and `newp` is NULL.
    if unsafe {
        sysctl(
            mib.as_ptr(),
            mib_len,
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
    Ok(buf)
}

pub fn process_args_and_env(pid: u32) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let raw = c_int::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    let buf = sysctl_mib(&[CTL_KERN, KERN_PROCARGS2, raw])?;
    parse_procargs2(&buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed KERN_PROCARGS2"))
}

/// Reads `kp_proc.p_sigignore` from `struct kinfo_proc` (offset 232 on 64-bit Darwin).
#[must_use]
pub fn process_sigignore(pid: u32) -> Option<u32> {
    const KINFO_PROC_SIGIGNORE_OFFSET: usize = 232;
    let raw = c_int::try_from(pid).ok()?;
    let buf = sysctl_mib(&[CTL_KERN, KERN_PROC, KERN_PROC_PID, raw]).ok()?;
    let bytes: [u8; 4] = buf
        .get(KINFO_PROC_SIGIGNORE_OFFSET..KINFO_PROC_SIGIGNORE_OFFSET + 4)?
        .try_into()
        .ok()?;
    Some(u32::from_ne_bytes(bytes))
}

fn kern_ok<T>(kr: i32, value: T) -> Result<T, KernError> {
    if kr == KERN_SUCCESS {
        Ok(value)
    } else {
        Err(KernError(kr))
    }
}

pub fn self_task_send_right() -> Result<SendRight, KernError> {
    // SAFETY: `mach_task_self()` reads the process-global Mach task port name initialized by libSystem.
    let raw = unsafe { mach2::traps::mach_task_self() };
    // SAFETY: `raw` is our own valid task port; adding +1 send-right uref balances `SendRight::drop`'s deallocation.
    let kr = unsafe {
        mach2::mach_port::mach_port_mod_refs(raw, raw, mach2::port::MACH_PORT_RIGHT_SEND, 1)
    };
    kern_ok(kr, SendRight(raw))
}

pub fn pid_for_task_port(task: &SendRight) -> Result<u32, KernError> {
    let mut pid: c_int = 0;
    // SAFETY: `task` owns a live Mach task send right and `&mut pid` is valid writable storage for one `c_int`.
    let kr = unsafe { pid_for_task(task.as_raw(), &raw mut pid) };
    if kr == KERN_SUCCESS {
        u32::try_from(pid).map_err(|_| KernError(4))
    } else {
        Err(KernError(kr))
    }
}

/// RAII guard for a transient `thread_suspend` (used only while a single sibling
/// steps over a lifted breakpoint); guarantees `thread_resume` on drop/panic.
#[derive(Debug)]
pub struct ThreadSuspendGuard {
    thread: SendRight,
}

impl ThreadSuspendGuard {
    pub fn suspend(thread: &SendRight) -> Result<Self, KernError> {
        let owned = thread.try_clone()?;
        // SAFETY: `owned` is a live thread send right cloned above; `Drop` unconditionally pairs this with `thread_resume`.
        let kr = unsafe { thread_suspend(owned.as_raw()) };
        kern_ok(kr, Self { thread: owned })
    }
}

impl Drop for ThreadSuspendGuard {
    fn drop(&mut self) {
        // SAFETY: `self.thread` is the send right suspended in `Self::suspend`; `thread_resume` balances that suspend count.
        let _ = unsafe { thread_resume(self.thread.as_raw()) };
    }
}

// ===========================================================================
// Mach RAII port guards, task/thread/VM/exception/ptrace/kqueue wrappers
// ===========================================================================

/// Non-`Clone` RAII wrapper owning one Mach send-right user reference.
#[derive(Debug)]
pub struct SendRight(u32);

impl SendRight {
    #[must_use]
    pub const fn from_raw(port: u32) -> Option<Self> {
        if port == 0 || port == u32::MAX {
            None
        } else {
            Some(Self(port))
        }
    }

    #[must_use]
    pub const fn as_raw(&self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn into_raw(self) -> u32 {
        let port = self.0;
        std::mem::forget(self);
        port
    }

    pub fn try_clone(&self) -> Result<Self, KernError> {
        // SAFETY: `self.0` is an owned live send right; adding +1 send uref balances the new `SendRight`'s `Drop`.
        let kr = unsafe {
            mach2::mach_port::mach_port_mod_refs(
                mach2::traps::mach_task_self(),
                self.0,
                mach2::port::MACH_PORT_RIGHT_SEND,
                1,
            )
        };
        kern_ok(kr, Self(self.0))
    }
}

impl Drop for SendRight {
    fn drop(&mut self) {
        if self.0 != 0 && self.0 != u32::MAX {
            // SAFETY: `SendRight` uniquely owns one send-right uref for `self.0` (not MACH_PORT_NULL/DEAD); deallocate it once.
            let _ = unsafe {
                mach2::mach_port::mach_port_deallocate(mach2::traps::mach_task_self(), self.0)
            };
        }
    }
}

/// `TASK_BOOTSTRAP_PORT` from `<mach/task_special_ports.h>`.
const TASK_BOOTSTRAP_PORT: i32 = 4;

static HANDOFF_PORT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Non-`Clone` RAII wrapper owning a Mach receive right (optionally registered
/// in the user's bootstrap namespace so `fork` and `fork+exec` descendants can
/// look it up by name).
#[derive(Debug)]
pub struct ReceiveRight {
    port: u32,
    service_name: Option<String>,
}

impl ReceiveRight {
    pub fn allocate() -> Result<Self, KernError> {
        let mut name: u32 = 0;
        // SAFETY: `mach_task_self()` is valid and `&mut name` is writable storage; on success kernel grants 1 receive right.
        let kr = unsafe {
            mach2::mach_port::mach_port_allocate(
                mach2::traps::mach_task_self(),
                mach2::port::MACH_PORT_RIGHT_RECEIVE,
                &raw mut name,
            )
        };
        kern_ok(
            kr,
            Self {
                port: name,
                service_name: None,
            },
        )
    }

    /// Allocates a receive right registered under `service_name` in this
    /// task's bootstrap namespace via `bootstrap_check_in`.
    pub fn allocate_named(service_name: &str) -> Result<Self, KernError> {
        let Ok(c_name) = std::ffi::CString::new(service_name) else {
            return Err(KernError(4));
        };
        // SAFETY: Reads the immutable `mach_task_self_` task port global.
        let self_task = unsafe { mach2::traps::mach_task_self() };
        let mut bp: u32 = 0;
        // SAFETY: `self_task` is our valid task port and `&mut bp` is writable; returned send right is deallocated below.
        let kr = unsafe { task_get_special_port(self_task, TASK_BOOTSTRAP_PORT, &raw mut bp) };
        if kr != KERN_SUCCESS {
            return Err(KernError(kr));
        }
        let mut port: u32 = 0;
        // SAFETY: `bp` is a live bootstrap send right, `c_name` is NUL-terminated, and `&mut port` is writable storage.
        let kr = unsafe { bootstrap_check_in(bp, c_name.as_ptr(), &raw mut port) };
        // SAFETY: `bp` is the single send-right uref returned by `task_get_special_port` above and is not used after this.
        let _ = unsafe { mach2::mach_port::mach_port_deallocate(self_task, bp) };
        if kr == KERN_SUCCESS && port != 0 {
            Ok(Self {
                port,
                service_name: Some(service_name.to_owned()),
            })
        } else {
            Err(KernError(kr))
        }
    }

    /// Allocates a uniquely named handoff receive right for child preload
    /// discovery across `posix_spawn`, `fork`, and `fork+exec`, falling back
    /// to an anonymous receive right if bootstrap registration is unavailable.
    pub fn allocate_handoff() -> Result<Self, KernError> {
        let seq = HANDOFF_PORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("dev.microscope.handoff.{}.{seq}", std::process::id());
        Self::allocate_named(&name).or_else(|_| Self::allocate())
    }

    #[must_use]
    pub const fn as_raw(&self) -> u32 {
        self.port
    }

    #[must_use]
    pub fn service_name(&self) -> Option<&str> {
        self.service_name.as_deref()
    }

    pub fn make_send_right(&self) -> Result<SendRight, KernError> {
        // SAFETY: `self.port` is a live receive right owned by `self`; `MAKE_SEND` grants 1 send uref wrapped in `SendRight`.
        let kr = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                self.port,
                self.port,
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        kern_ok(kr, SendRight(self.port))
    }
}

impl Drop for ReceiveRight {
    fn drop(&mut self) {
        if self.port != 0 && self.port != u32::MAX {
            // SAFETY: `ReceiveRight` uniquely owns the receive right on `self.port`; delta -1 destroys it once.
            let _ = unsafe {
                mach2::mach_port::mach_port_mod_refs(
                    mach2::traps::mach_task_self(),
                    self.port,
                    mach2::port::MACH_PORT_RIGHT_RECEIVE,
                    -1,
                )
            };
        }
    }
}

/// Non-`Clone` RAII wrapper owning a Mach send-once reply port right.
#[derive(Debug)]
pub struct SendOnceRight(u32);

impl SendOnceRight {
    #[must_use]
    pub const fn from_raw(port: u32) -> Option<Self> {
        if port == 0 || port == u32::MAX {
            None
        } else {
            Some(Self(port))
        }
    }

    #[must_use]
    pub const fn as_raw(&self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn into_raw(self) -> u32 {
        let port = self.0;
        std::mem::forget(self);
        port
    }
}

impl Drop for SendOnceRight {
    fn drop(&mut self) {
        if self.0 != 0 && self.0 != u32::MAX {
            // SAFETY: `SendOnceRight` uniquely owns one unconsumed send-once right (`self.0` non-null/non-dead); deallocate once.
            let _ = unsafe {
                mach2::mach_port::mach_port_deallocate(mach2::traps::mach_task_self(), self.0)
            };
        }
    }
}

/// RAII token returned by `task_suspend2`; automatically calls `task_resume2` on drop.
#[derive(Debug)]
pub struct SuspendToken {
    _task: SendRight,
    token: u32,
}

impl Drop for SuspendToken {
    fn drop(&mut self) {
        if self.token != 0 {
            // SAFETY: `self.token` is an active suspension token from `task_suspend2`; `task_resume2` is called at most once.
            let _ = unsafe { task_resume2(self.token) };
            // SAFETY: `self.token` holds one send-right uref returned by `task_suspend2`; deallocate it once and zero the field.
            let _ = unsafe {
                mach2::mach_port::mach_port_deallocate(mach2::traps::mach_task_self(), self.token)
            };
            self.token = 0;
        }
    }
}

#[derive(Debug)]
pub struct SavedExceptionPorts {
    pub masks: Vec<u32>,
    pub ports: Vec<Option<SendRight>>,
    pub behaviors: Vec<i32>,
    pub flavors: Vec<i32>,
}

#[cfg(test)]
#[must_use]
pub fn snapshot_mach_ports() -> BTreeMap<u32, u32> {
    let (mut names_ptr, mut names_cnt) = (std::ptr::null_mut::<u32>(), 0_u32);
    let (mut types_ptr, mut types_cnt) = (std::ptr::null_mut::<u32>(), 0_u32);
    // SAFETY: `mach_task_self()` reads the process-global task port initialized by libSystem.
    let self_task = unsafe { mach2::traps::mach_task_self() };
    // SAFETY: All four out-pointers are valid writable locals; kernel-allocated arrays are freed via `mach_vm_deallocate` below.
    if unsafe {
        mach_port_names(
            self_task,
            &raw mut names_ptr,
            &raw mut names_cnt,
            &raw mut types_ptr,
            &raw mut types_cnt,
        )
    } != KERN_SUCCESS
    {
        return BTreeMap::new();
    }
    let mut map = BTreeMap::new();
    let count = usize::try_from(names_cnt).unwrap_or(0);
    if !names_ptr.is_null() && count > 0 {
        // SAFETY: `mach_port_names` succeeded and returned a non-null VM allocation of `count` initialized `u32` names.
        for &name in unsafe { std::slice::from_raw_parts(names_ptr, count) } {
            let (mut s, mut r) = (0_u32, 0_u32);
            // SAFETY: `self_task` is valid and `&mut s` is writable `u32` storage.
            let _ = unsafe {
                mach_port_get_refs(
                    self_task,
                    name,
                    mach2::port::MACH_PORT_RIGHT_SEND,
                    &raw mut s,
                )
            };
            // SAFETY: `self_task` is valid and `&mut r` is writable `u32` storage.
            let _ = unsafe {
                mach_port_get_refs(
                    self_task,
                    name,
                    mach2::port::MACH_PORT_RIGHT_RECEIVE,
                    &raw mut r,
                )
            };
            map.insert(name, s.saturating_add(r));
        }
        // SAFETY: `names_ptr` is the out-of-line VM allocation from `mach_port_names` of `count * 4` bytes, unused after this.
        let _ = unsafe {
            mach2::vm::mach_vm_deallocate(
                self_task,
                names_ptr as u64,
                (count * size_of::<u32>()) as u64,
            )
        };
    }
    if !types_ptr.is_null() && types_cnt > 0 {
        let tc = usize::try_from(types_cnt).unwrap_or(0);
        // SAFETY: `types_ptr` is the out-of-line VM allocation from `mach_port_names` of `tc * 4` bytes, unused after this.
        let _ = unsafe {
            mach2::vm::mach_vm_deallocate(
                self_task,
                types_ptr as u64,
                (tc * size_of::<u32>()) as u64,
            )
        };
    }
    map
}

pub fn task_for_pid(pid: u32) -> Result<SendRight, KernError> {
    let raw = c_int::try_from(pid).map_err(|_| KernError(KERN_INVALID_TASK))?;
    let mut port: u32 = 0;
    // SAFETY: `mach_task_self()` is valid and `&mut port` is writable; on success kernel grants 1 send right wrapped in `SendRight`.
    let kr =
        unsafe { mach2::traps::task_for_pid(mach2::traps::mach_task_self(), raw, &raw mut port) };
    if kr == KERN_SUCCESS {
        SendRight::from_raw(port).ok_or(KernError(KERN_INVALID_TASK))
    } else {
        Err(KernError(kr))
    }
}

#[must_use]
pub fn csops_status(pid: u32) -> Option<u32> {
    let raw = c_int::try_from(pid).ok()?;
    let mut flags: u32 = 0;
    // SAFETY: `&mut flags` is valid 4-byte writable `u32` storage matching `CS_OPS_STATUS` output size.
    (unsafe { csops(raw, CS_OPS_STATUS, (&raw mut flags).cast::<c_void>(), 4) } == 0)
        .then_some(flags)
}

#[must_use]
pub fn csops_entitlements(pid: u32) -> Option<String> {
    let raw = c_int::try_from(pid).ok()?;
    let mut buf = vec![0_u8; 64 * 1024];
    // SAFETY: `buf` is a uniquely owned writable 64 KiB heap buffer matching `buf.len()` passed to `csops`.
    if unsafe {
        csops(
            raw,
            CS_OPS_ENTITLEMENTS_BLOB,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len(),
        )
    } != 0
    {
        return None;
    }
    let len = usize::try_from(u32::from_be_bytes(buf.get(4..8)?.try_into().ok()?)).ok()?;
    Some(String::from_utf8_lossy(buf.get(8..len.min(buf.len()))?).into_owned())
}

pub fn suspend_task(task: &SendRight) -> Result<SuspendToken, KernError> {
    let owned = task.try_clone()?;
    let mut token: u32 = 0;
    // SAFETY: `owned` is a live task send right and `&mut token` is writable; `SuspendToken::drop` calls `task_resume2` + dealloc.
    let kr = unsafe { task_suspend2(owned.as_raw(), &raw mut token) };
    kern_ok(
        kr,
        SuspendToken {
            _task: owned,
            token,
        },
    )
}

pub fn task_threads(task: &SendRight) -> Result<Vec<SendRight>, KernError> {
    let (mut list, mut count) = (std::ptr::null_mut::<u32>(), 0_u32);
    // SAFETY: `task` is a live task send right and `&mut list`/`&mut count` are writable; returned VM array is freed below.
    let kr = unsafe { mach2::task::task_threads(task.as_raw(), &raw mut list, &raw mut count) };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    let n = usize::try_from(count).unwrap_or(0);
    let mut out = Vec::with_capacity(n);
    if !list.is_null() && n > 0 {
        // SAFETY: `task_threads` succeeded with non-null `list` of `n` initialized `u32` thread send-right names.
        for &port in unsafe { std::slice::from_raw_parts(list, n) } {
            if let Some(right) = SendRight::from_raw(port) {
                out.push(right);
            }
        }
        // SAFETY: `list` is the kernel-allocated array from `task_threads` of `n * 4` bytes, unused after this deallocation.
        let _ = unsafe {
            mach2::vm::mach_vm_deallocate(
                mach2::traps::mach_task_self(),
                list as u64,
                (n * size_of::<u32>()) as u64,
            )
        };
    }
    Ok(out)
}

pub fn task_dyld_info(task: &SendRight) -> Result<(u64, u64, u32), KernError> {
    let (mut buf, mut count) = ([0_u32; 5], TASK_DYLD_INFO_COUNT);
    // SAFETY: `buf` is 4-byte aligned with 5 `u32` words (`TASK_DYLD_INFO_COUNT == 5`, 20B) matching `struct task_dyld_info`.
    let kr = unsafe {
        mach2::task::task_info(
            task.as_raw(),
            TASK_DYLD_INFO,
            buf.as_mut_ptr().cast::<i32>(),
            &raw mut count,
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    Ok((
        u64::from(buf[0]) | (u64::from(buf[1]) << 32),
        u64::from(buf[2]) | (u64::from(buf[3]) << 32),
        buf[4],
    ))
}

pub fn get_exception_ports(task: &SendRight, mask: u32) -> Result<SavedExceptionPorts, KernError> {
    const MAX: usize = 32;
    let (mut masks, mut ports, mut behaviors, mut flavors) =
        ([0_u32; MAX], [0_u32; MAX], [0_i32; MAX], [0_i32; MAX]);
    let mut count = 32_u32;
    // SAFETY: All four output arrays have length `MAX == 32 == count` writable elements; returned send rights are wrapped in `SendRight`.
    let kr = unsafe {
        task_get_exception_ports(
            task.as_raw(),
            mask,
            masks.as_mut_ptr(),
            &raw mut count,
            ports.as_mut_ptr(),
            behaviors.as_mut_ptr(),
            flavors.as_mut_ptr(),
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    let n = usize::try_from(count).unwrap_or(0).min(MAX);
    Ok(SavedExceptionPorts {
        masks: masks.get(..n).unwrap_or_default().to_vec(),
        ports: ports
            .get(..n)
            .unwrap_or_default()
            .iter()
            .map(|&p| SendRight::from_raw(p))
            .collect(),
        behaviors: behaviors.get(..n).unwrap_or_default().to_vec(),
        flavors: flavors.get(..n).unwrap_or_default().to_vec(),
    })
}

pub fn set_exception_ports(
    task: &SendRight,
    mask: u32,
    port: Option<&SendRight>,
    behavior: u32,
    flavor: i32,
) -> Result<(), KernError> {
    // SAFETY: `task` is a live task send right; `port` is either a valid send right (kernel takes its own ref) or `MACH_PORT_NULL` (0).
    let kr = unsafe {
        task_set_exception_ports(
            task.as_raw(),
            mask,
            port.map_or(0, SendRight::as_raw),
            behavior.cast_signed(),
            flavor,
        )
    };
    kern_ok(kr, ())
}

pub fn task_set_debug_state64(task: &SendRight, state: &ArmDebugState64) -> Result<(), KernError> {
    // SAFETY: `state` is `#[repr(C)]` (520B, 8-byte aligned) matching `arm_debug_state64_t` and `ARM_DEBUG_STATE64_COUNT == 130` u32s.
    let kr = unsafe {
        task_set_state(
            task.as_raw(),
            ARM_DEBUG_STATE64_FLAVOR,
            (&raw const *state).cast::<u32>(),
            ARM_DEBUG_STATE64_COUNT,
        )
    };
    kern_ok(kr, ())
}

pub fn mach_vm_read(task: &SendRight, address: u64, out: &mut [u8]) -> Result<usize, KernError> {
    if out.is_empty() {
        return Ok(0);
    }
    let mut read_len: u64 = 0;
    // SAFETY: `task` is a live send right, `out` is uniquely owned with `out.len()` writable bytes, and `&mut read_len` is writable.
    let kr = unsafe {
        mach2::vm::mach_vm_read_overwrite(
            task.as_raw(),
            address,
            out.len() as u64,
            out.as_mut_ptr() as u64,
            &raw mut read_len,
        )
    };
    if kr == KERN_SUCCESS {
        Ok(usize::try_from(read_len)
            .unwrap_or(out.len())
            .min(out.len()))
    } else {
        Err(KernError(kr))
    }
}

pub fn mach_vm_write(task: &SendRight, address: u64, data: &[u8]) -> Result<(), KernError> {
    if data.is_empty() {
        return Ok(());
    }
    let cnt = u32::try_from(data.len()).map_err(|_| KernError(4))?;
    // SAFETY: `task` is a live send right and `data` is readable for `cnt` bytes (`cnt == data.len()`).
    let kr =
        unsafe { mach2::vm::mach_vm_write(task.as_raw(), address, data.as_ptr() as usize, cnt) };
    kern_ok(kr, ())
}

pub fn mach_vm_protect(
    task: &SendRight,
    address: u64,
    size: u64,
    set_maximum: bool,
    protection: i32,
) -> Result<(), KernError> {
    // SAFETY: `task` is a live task send right; `mach_vm_protect` operates on `task`'s virtual address space with no pointer args.
    let kr = unsafe {
        mach2::vm::mach_vm_protect(
            task.as_raw(),
            address,
            size,
            i32::from(set_maximum),
            protection,
        )
    };
    kern_ok(kr, ())
}

pub fn mach_vm_cache_flush(task: &SendRight, address: u64, size: u64) -> Result<(), KernError> {
    let mut val = MATTR_VAL_CACHE_FLUSH;
    // SAFETY: `task` is a live task send right and `&mut val` is valid writable `i32` storage for `MATTR_CACHE`.
    let kr = unsafe {
        mach_vm_machine_attribute(task.as_raw(), address, size, MATTR_CACHE, &raw mut val)
    };
    kern_ok(kr, ())
}

pub fn mach_vm_regions(task: &SendRight) -> Result<Vec<VmRegionInfo>, KernError> {
    let mut regions = Vec::new();
    let (mut address, mut depth) = (0_u64, 1_u32);
    loop {
        let region = match next_vm_region(task, address, &mut depth) {
            Ok(region) => region,
            Err(KernError(kr)) if regions.is_empty() && kr == KERN_INVALID_TASK => {
                return Err(KernError(kr));
            }
            Err(_) => return Ok(regions),
        };
        let next = region.address.checked_add(region.size);
        let from = region.address;
        regions.push(region);
        let Some(next) = next.filter(|&next| next > from) else {
            return Ok(regions);
        };
        address = next;
    }
}

/// The region that holds `address`. Far cheaper than listing them all.
pub fn mach_vm_region_at(task: &SendRight, address: u64) -> Option<VmRegionInfo> {
    next_vm_region(task, address, &mut 1)
        .ok()
        .filter(|region| region.address <= address && address - region.address < region.size)
}

/// The first region that ends after `address`, looking inside submaps.
fn next_vm_region(
    task: &SendRight,
    mut address: u64,
    depth: &mut u32,
) -> Result<VmRegionInfo, KernError> {
    let mut info = [0_i32; 12];
    loop {
        let (mut size, mut count) = (0_u64, VM_REGION_SUBMAP_SHORT_INFO_COUNT_64);
        // SAFETY: `info` has 12 `i32`s (48B, 4-byte aligned) matching `VM_REGION_SUBMAP_SHORT_INFO_COUNT_64` and all out-ptrs are valid.
        let kr = unsafe {
            mach2::vm::mach_vm_region_recurse(
                task.as_raw(),
                &raw mut address,
                &raw mut size,
                &raw mut *depth,
                info.as_mut_ptr(),
                &raw mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return Err(KernError(kr));
        }
        if info[8] != 0 && *depth < 16 {
            *depth = depth.saturating_add(1);
            continue;
        }
        return Ok(VmRegionInfo {
            address,
            size,
            protection: info[0],
            max_protection: info[1],
        });
    }
}

pub fn thread_get_state64(thread: &SendRight) -> Result<ArmThreadState64, KernError> {
    let mut raw = AlignedBytes([0_u8; ARM_THREAD_STATE64_BYTES]);
    let mut count = ARM_THREAD_STATE64_COUNT;
    // SAFETY: `raw` is 8-byte aligned and 272B (`ARM_THREAD_STATE64_COUNT == 68` u32s), matching `arm_thread_state64_t`.
    let kr = unsafe {
        mach2::thread_act::thread_get_state(
            thread.as_raw(),
            ARM_THREAD_STATE64_FLAVOR,
            (&raw mut raw).cast::<u32>(),
            &raw mut count,
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    ArmThreadState64::decode(&raw.0).map_err(|_| KernError(4))
}

pub fn thread_set_state64(thread: &SendRight, state: &ArmThreadState64) -> Result<(), KernError> {
    let mut raw = AlignedBytes(state.encode());
    // SAFETY: `raw` is 8-byte aligned and 272B (`ARM_THREAD_STATE64_COUNT == 68` u32s), matching `arm_thread_state64_t`.
    let kr = unsafe {
        mach2::thread_act::thread_set_state(
            thread.as_raw(),
            ARM_THREAD_STATE64_FLAVOR,
            (&raw mut raw).cast::<u32>(),
            ARM_THREAD_STATE64_COUNT,
        )
    };
    kern_ok(kr, ())
}

pub fn thread_get_neon_state64(
    thread: &SendRight,
) -> Result<[u8; ARM_NEON_STATE64_BYTES], KernError> {
    let mut raw = AlignedBytes16([0_u8; ARM_NEON_STATE64_BYTES]);
    let mut count = ARM_NEON_STATE64_COUNT;
    // SAFETY: `raw` is 16-byte aligned and 528B (`ARM_NEON_STATE64_COUNT == 132` u32s), matching `arm_neon_state64_t` (`__uint128_t __v[32]`).
    let kr = unsafe {
        mach2::thread_act::thread_get_state(
            thread.as_raw(),
            ARM_NEON_STATE64_FLAVOR,
            (&raw mut raw).cast::<u32>(),
            &raw mut count,
        )
    };
    kern_ok(kr, raw.0)
}

pub fn thread_set_debug_state64(
    thread: &SendRight,
    state: &ArmDebugState64,
) -> Result<(), KernError> {
    let mut copy = *state;
    // SAFETY: `copy` is `#[repr(C)]` (520B, 8-byte aligned) matching `arm_debug_state64_t` and `ARM_DEBUG_STATE64_COUNT == 130` u32s.
    let kr = unsafe {
        mach2::thread_act::thread_set_state(
            thread.as_raw(),
            ARM_DEBUG_STATE64_FLAVOR,
            (&raw mut copy).cast::<u32>(),
            ARM_DEBUG_STATE64_COUNT,
        )
    };
    kern_ok(kr, ())
}

pub fn thread_identifier_info(thread: &SendRight) -> Result<(u64, u64), KernError> {
    let (mut buf, mut count) = ([0_u32; 6], THREAD_IDENTIFIER_INFO_COUNT);
    // SAFETY: `buf` is 4-byte aligned with 6 `u32` words (`THREAD_IDENTIFIER_INFO_COUNT == 6`, 24B) matching `struct thread_identifier_info`.
    let kr = unsafe {
        thread_info(
            thread.as_raw(),
            THREAD_IDENTIFIER_INFO,
            buf.as_mut_ptr().cast::<i32>(),
            &raw mut count,
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    Ok((
        u64::from(buf[0]) | (u64::from(buf[1]) << 32),
        u64::from(buf[2]) | (u64::from(buf[3]) << 32),
    ))
}

pub fn thread_basic_info(thread: &SendRight) -> Result<ThreadBasicInfo, KernError> {
    let (mut buf, mut count) = ([0_i32; 10], THREAD_BASIC_INFO_COUNT);
    // SAFETY: `buf` is 4-byte aligned with 10 `i32` words (`THREAD_BASIC_INFO_COUNT == 10`, 40B) matching `struct thread_basic_info`.
    let kr = unsafe {
        thread_info(
            thread.as_raw(),
            THREAD_BASIC_INFO,
            buf.as_mut_ptr(),
            &raw mut count,
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    let to_us = |s: i32, u: i32| {
        u64::try_from(s)
            .unwrap_or(0)
            .saturating_mul(1_000_000)
            .saturating_add(u64::try_from(u).unwrap_or(0))
    };
    Ok(ThreadBasicInfo {
        user_time_us: to_us(buf[0], buf[1]),
        system_time_us: to_us(buf[2], buf[3]),
        cpu_usage: buf[4],
        run_state: buf[6],
        flags: buf[7],
        suspend_count: buf[8],
    })
}

#[must_use]
pub fn thread_extended_name(thread: &SendRight) -> Option<String> {
    let mut buf = AlignedBytes([0_u8; 112]);
    let mut count = THREAD_EXTENDED_INFO_COUNT;
    // SAFETY: `buf` is 8-byte aligned and 112B (`THREAD_EXTENDED_INFO_COUNT == 28` u32s) matching `struct thread_extended_info`.
    if unsafe {
        thread_info(
            thread.as_raw(),
            THREAD_EXTENDED_INFO,
            (&raw mut buf).cast::<i32>(),
            &raw mut count,
        )
    } != KERN_SUCCESS
    {
        return None;
    }
    let name = c_bytes_to_string(buf.0.get(48..112)?);
    (!name.is_empty()).then_some(name)
}

pub fn mach_ports_register_self(ports: &[u32]) -> Result<(), KernError> {
    let cnt = u32::try_from(ports.len()).map_err(|_| KernError(4))?;
    let ptr = if ports.is_empty() {
        std::ptr::null()
    } else {
        ports.as_ptr()
    };
    // SAFETY: `ptr` is either NULL (when `cnt == 0`) or points to `cnt` readable Mach port names in `ports`.
    let kr = unsafe { mach_ports_register(mach2::traps::mach_task_self(), ptr, cnt) };
    kern_ok(kr, ())
}

pub fn mach_msg_recv(
    port: &ReceiveRight,
    buf: &mut [u8],
    timeout_ms: Option<u32>,
) -> Result<usize, KernError> {
    let options = if timeout_ms.is_some() {
        MACH_RCV_MSG | MACH_RCV_TIMEOUT
    } else {
        MACH_RCV_MSG
    };
    let mut scratch = AlignedBytes([0_u8; 2048]);
    let cap = buf.len().min(scratch.0.len());
    let rcv_size = u32::try_from(cap).map_err(|_| KernError(4))?;
    // SAFETY: `scratch` is 8-byte aligned (>= `mach_msg_header_t` align) with `rcv_size <= 2048` writable bytes; `port` is a live receive right.
    let kr = unsafe {
        mach2::message::mach_msg(
            (&raw mut scratch).cast::<mach2::message::mach_msg_header_t>(),
            options.cast_signed(),
            0,
            rcv_size,
            port.as_raw(),
            timeout_ms.unwrap_or(0),
            0,
        )
    };
    if kr != KERN_SUCCESS {
        return Err(KernError(kr));
    }
    let msg_size = scratch
        .0
        .get(4..8)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, |b| usize::try_from(u32::from_le_bytes(b)).unwrap_or(0))
        .min(cap);
    if let (Some(dst), Some(src)) = (buf.get_mut(..msg_size), scratch.0.get(..msg_size)) {
        dst.copy_from_slice(src);
    }
    Ok(msg_size)
}

pub fn mach_msg_send(msg: &[u8]) -> Result<(), KernError> {
    let mut scratch = AlignedBytes([0_u8; 2048]);
    let dst = scratch.0.get_mut(..msg.len()).ok_or(KernError(4))?;
    dst.copy_from_slice(msg);
    let send_size = u32::try_from(msg.len()).map_err(|_| KernError(4))?;
    // SAFETY: `scratch` is 8-byte aligned (>= `mach_msg_header_t` align) and initialized with `send_size <= 2048` readable bytes.
    let kr = unsafe {
        mach2::message::mach_msg(
            (&raw mut scratch).cast::<mach2::message::mach_msg_header_t>(),
            MACH_SEND_MSG.cast_signed(),
            send_size,
            0,
            0,
            0,
            0,
        )
    };
    kern_ok(kr, ())
}

const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;

static ATTACHING_THREAD: AtomicUsize = AtomicUsize::new(0);
static PREV_SIGSEGV_HANDLER: AtomicUsize = AtomicUsize::new(0);
static PREV_SIGSEGV_FLAGS: AtomicI32 = AtomicI32::new(0);

extern "C" fn ptrace_deny_attach_sigsegv_handler(sig: c_int, info: *mut c_void, uctx: *mut c_void) {
    // SAFETY: `pthread_self()` is async-signal-safe on Darwin and returns the calling thread's handle.
    let me = unsafe { pthread_self() };
    if ATTACHING_THREAD.load(Ordering::Acquire) == me && me != 0 {
        return;
    }
    let prev = PREV_SIGSEGV_HANDLER.load(Ordering::Acquire);
    let prev_flags = PREV_SIGSEGV_FLAGS.load(Ordering::Acquire);
    if prev == SIG_IGN {
        return;
    }
    if prev == SIG_DFL {
        let dfl = SigAction {
            handler: SIG_DFL,
            mask: 0,
            flags: 0,
        };
        // SAFETY: `sigaction` is async-signal-safe and `&dfl` is a valid `#[repr(C)] SigAction` restoring `SIG_DFL`.
        unsafe {
            let _ = sigaction(SIGSEGV, &raw const dfl, std::ptr::null_mut());
        }
    } else if (prev_flags & SA_SIGINFO) != 0 {
        // SAFETY: `prev` was read from `sigaction(SIGSEGV)` with `SA_SIGINFO` set, so it is a valid 3-arg `sa_sigaction`.
        let func: extern "C" fn(c_int, *mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(prev) };
        func(sig, info, uctx);
    } else {
        // SAFETY: `prev` was read from `sigaction(SIGSEGV)` without `SA_SIGINFO`, so it is a valid 1-arg `sa_handler`.
        let func: extern "C" fn(c_int) = unsafe { std::mem::transmute(prev) };
        func(sig);
    }
}

struct SigsegvRestoreGuard {
    prev: SigAction,
    installed: bool,
}

impl Drop for SigsegvRestoreGuard {
    fn drop(&mut self) {
        ATTACHING_THREAD.store(0, Ordering::Release);
        if self.installed {
            // SAFETY: `self.prev` was returned by `sigaction(SIGSEGV)` before installation; restoring while `GUARD_LOCK` is held.
            unsafe {
                let _ = sigaction(SIGSEGV, &raw const self.prev, std::ptr::null_mut());
            }
            PREV_SIGSEGV_HANDLER.store(0, Ordering::Release);
            PREV_SIGSEGV_FLAGS.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
pub(super) fn test_dispatch_sigsegv_handler(
    as_attaching_thread: bool,
    prev_handler: usize,
    prev_flags: c_int,
    sig: c_int,
    info: *mut c_void,
    uctx: *mut c_void,
) {
    let me = if as_attaching_thread {
        // SAFETY: `pthread_self()` returns the calling thread handle without preconditions.
        unsafe { pthread_self() }
    } else {
        0
    };
    PREV_SIGSEGV_HANDLER.store(prev_handler, Ordering::Release);
    PREV_SIGSEGV_FLAGS.store(prev_flags, Ordering::Release);
    ATTACHING_THREAD.store(me, Ordering::Release);
    ptrace_deny_attach_sigsegv_handler(sig, info, uctx);
    ATTACHING_THREAD.store(0, Ordering::Release);
    PREV_SIGSEGV_HANDLER.store(0, Ordering::Release);
    PREV_SIGSEGV_FLAGS.store(0, Ordering::Release);
}

pub fn ptrace_attachexc(pid: i32) -> io::Result<()> {
    static GUARD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    if let Ok(u_pid) = u32::try_from(pid)
        && proc_bsdinfo(u_pid).is_some_and(|info| (info.pbi_flags & P_LNOATTACH) != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "target process denied attachment via PT_DENY_ATTACH",
        ));
    }
    let _guard = GUARD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut prev = SigAction {
        handler: 0,
        mask: 0,
        flags: 0,
    };
    // SAFETY: Querying `sigaction(SIGSEGV, NULL, &prev)` reads the current disposition without modifying it so globals are populated before install.
    if unsafe { sigaction(SIGSEGV, std::ptr::null(), &raw mut prev) } == 0 {
        PREV_SIGSEGV_HANDLER.store(prev.handler, Ordering::Release);
        PREV_SIGSEGV_FLAGS.store(prev.flags, Ordering::Release);
    }
    // SAFETY: `pthread_self()` returns the calling thread handle without preconditions.
    ATTACHING_THREAD.store(unsafe { pthread_self() }, Ordering::Release);
    let mut actual_prev = prev;
    let next = SigAction {
        handler: ptrace_deny_attach_sigsegv_handler as *const () as usize,
        mask: 0,
        flags: SA_SIGINFO | SA_ONSTACK,
    };
    // SAFETY: `&next` and `&mut actual_prev` are valid `#[repr(C)] SigAction` structs matching Darwin `struct sigaction`; serialized by `GUARD_LOCK`.
    let installed = unsafe { sigaction(SIGSEGV, &raw const next, &raw mut actual_prev) } == 0;
    if installed {
        PREV_SIGSEGV_HANDLER.store(actual_prev.handler, Ordering::Release);
        PREV_SIGSEGV_FLAGS.store(actual_prev.flags, Ordering::Release);
    } else {
        ATTACHING_THREAD.store(0, Ordering::Release);
        PREV_SIGSEGV_HANDLER.store(0, Ordering::Release);
        PREV_SIGSEGV_FLAGS.store(0, Ordering::Release);
    }
    let _restore = SigsegvRestoreGuard {
        prev: actual_prev,
        installed,
    };
    // SAFETY: `ptrace(PT_ATTACHEXC, pid, NULL, 0)` passes no user pointer; `SIGSEGV` guard above catches `PT_DENY_ATTACH`.
    let rc = unsafe { ptrace(PT_ATTACHEXC, pid, std::ptr::null_mut(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn ptrace_detach(pid: i32, sig: i32) -> io::Result<()> {
    // SAFETY: `ptrace(PT_DETACH, pid, NULL, sig)` passes no user pointer; kernel validates `pid` and `sig`.
    if unsafe { ptrace(PT_DETACH, pid, std::ptr::null_mut(), sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn ptrace_thupdate(pid: i32, thread_port: u32, sig: i32) -> io::Result<()> {
    // SAFETY: `PT_THUPDATE` interprets `addr` as a Mach thread port name (not a dereferenced pointer); kernel validates port and `pid`.
    if unsafe { ptrace(PT_THUPDATE, pid, thread_port as usize as *mut c_void, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Queries Darwin `proc_pid_rusage(RUSAGE_INFO_V4)` (296 bytes: `ri_instructions`
/// at offset 248, `ri_cycles` at offset 256, `ri_user_time` at 16, `ri_system_time` at 24).
#[must_use]
pub fn proc_rusage(pid: u32) -> Option<RusageCounters> {
    let raw_pid = c_int::try_from(pid).ok()?;
    let mut buf = [0_u64; 37];
    // SAFETY: `buf` is 8-byte aligned and 296 bytes (`37 * 8`), matching Darwin `sizeof(struct rusage_info_v4)`.
    let rc = unsafe { proc_pid_rusage(raw_pid, RUSAGE_INFO_V4, buf.as_mut_ptr().cast::<c_void>()) };
    (rc == 0).then_some(RusageCounters {
        instructions: buf[31],
        cycles: buf[32],
        user_time_ns: buf[2],
        system_time_ns: buf[3],
    })
}
