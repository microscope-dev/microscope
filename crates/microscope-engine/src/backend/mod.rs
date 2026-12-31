//! Symmetric host OS backend seam for `microscope-engine`.
//!
//! All OS-specific live process, debugger, sampler, syscall-tracer, and
//! filesystem/socket operations live under `backend::linux` and `backend::macos`,
//! sharing safe POSIX primitives via `backend::unix` and OS-neutral executable
//! and channel types via `backend::executable`. Adding a future host target
//! (such as `backend::windows` or Linux `arm64`) plugs into this single seam.

#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
compile_error!("microscope currently supports Linux x86-64 and macOS arm64");

#[cfg(target_os = "linux")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Linux;
#[cfg(target_os = "macos")]
pub const HOST_OS: crate::TargetOs = crate::TargetOs::Macos;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const HOST_TARGET: crate::TargetDescription = crate::TargetDescription::X86_64;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const HOST_TARGET: crate::TargetDescription = crate::TargetDescription::AARCH64_MACOS;

#[cfg(unix)]
pub(crate) mod agent_files;
pub mod bpf;
mod executable;
mod jit;
pub(crate) mod process_names;
pub mod syscall_engines;
pub(crate) mod syscalls;
pub mod types;
#[cfg(unix)]
pub(crate) mod unix;

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod linux;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod macos;

#[cfg(not(target_os = "macos"))]
#[doc(hidden)]
#[path = "macos/wire.rs"]
pub mod macos_wire;

#[cfg(not(target_os = "macos"))]
#[doc(hidden)]
#[path = "macos/syscalls/stubs.rs"]
pub mod macos_syscall_stubs;

#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "Linux waitpid coordination helpers are unused on macOS, which only uses REAPED.hold"
    )
)]
pub(crate) mod reaped;

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;

pub use crate::core_file::{PostMortemSession, fuzz_core_dump, open_core};
pub use crate::group::following::{Capacity, GroupNotice, Joined, Started, program_runtime};
pub use crate::inspect::async_frames::resume_address;
#[doc(hidden)]
pub use crate::process_atlas::interpreted_walk;

#[cfg(target_os = "macos")]
pub use macos::syscalls::stubs::fuzz_darwin_syscall_stubs;
#[cfg(target_os = "macos")]
pub use macos::wire::fuzz_mach_exception;
#[cfg(not(target_os = "macos"))]
pub use macos_syscall_stubs::fuzz_darwin_syscall_stubs;
#[cfg(not(target_os = "macos"))]
pub use macos_wire::fuzz_mach_exception;

#[cfg(target_os = "macos")]
pub(crate) use executable::resolve_shebang_env_command;
pub use executable::{
    AttachableProcess, ControllerChannels, ControllerMessage, EventSender, Executable,
    ExecutableSource, FileIdentity, KeptModules, command_line_from_nul_bytes, executable_source,
    parse_proc_net_tcp_listen, process_executable_source, signal_codes, signal_name, signal_named,
    watchpoint_capabilities,
};

#[cfg(unix)]
pub use unix::{
    OWNER_PID_FILE, access_executable, cleanup_stale_microscope_dirs, esrch_error,
    host_kernel_release, hostname, is_esrch, mkfifo_0600, open_fifo_rdwr_nonblock_nofollow,
    open_nonblock_no_follow, open_nonblock_read, page_size, readable_fd, sparse_file_holes,
    validate_private_dir,
};

pub use jit::{
    jit_fallback_jitdump_paths, jit_identify, jit_read_jitdump, jit_read_map_with_identity,
};

#[cfg(test)]
pub use os::bind_unlistening_tcp_socket;
pub(crate) use os::process_exe_link;
pub use os::{
    Asleep, BenchAffinityGuard, BenchPmuGuard, ControllerJoin, GroupBackend, ProcessAccessTable,
    ProcessHandle, RunningTls, ThreadFiles, apply_bench_cpu_affinity, attached_process_threads,
    capture_thread_id, children_cpu_time_ns, clear_ambient_caps_on_exec, current_thread_id,
    debugger_entitlement_remediation, descendant_pids, hardware_cycles_error_detail,
    host_cpu_model, in_system_cache, list_attachable_processes, listening_tcp_ports,
    live_memory_pid, live_process_threads, load_system_cached_module, loopback_listeners,
    mapped_executable_paths, mapped_kernel_thread_id, monotonic_ns, open_bench_pmu,
    open_in_sysroot, open_regular_path, open_sysroot, os_product_version, own_vdso, perf,
    pid_namespace_id, process_began_by, process_cmdline, process_cpu, process_cwd, process_environ,
    process_executable_path, process_exited, process_path, process_start_time, processes_named,
    running_thread_pointers, set_tcp_quickack, spawn_controller, spawn_group, target_thread_id,
    target_thread_ids, thread_cpu, thread_start_time, trace_on_exec, with_system_cached_object,
};

#[doc(hidden)]
pub mod unsafe_parts {
    #[cfg(target_os = "linux")]
    pub use super::linux::perf::sys::{DATA_HEAD, DATA_TAIL, HEAP_DATA, RingMemory};
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &b in digest.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn sha256_file_hex(path: &std::path::Path) -> std::io::Result<String> {
    use std::fmt::Write as _;
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        ctx.update(buf.get(..read).unwrap_or_default());
    }
    let digest = ctx.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &b in digest.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

pub fn read_process_memory(pid: u32, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    perf::read_memory(pid, address, buffer)
}

pub fn read_process_memory_each(
    pid: u32,
    reads: &mut [(crate::VirtualAddress, &mut [u8])],
) -> Vec<bool> {
    perf::read_memory_each(pid, reads)
}

pub fn write_process_memory(pid: u32, address: u64, bytes: &[u8]) -> std::io::Result<()> {
    perf::write_memory(pid, address, bytes)
}

pub fn process_mappings(pid: u32) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    perf::mappings(pid)
}

pub fn process_mapping_at(
    pid: u32,
    address: u64,
) -> std::io::Result<Option<crate::target::perf_types::Mapped>> {
    perf::mapping_at(pid, address)
}

pub fn process_mappings_at(
    pid: u32,
    addresses: &[u64],
) -> std::io::Result<Vec<crate::target::perf_types::Mapped>> {
    perf::mappings_at(pid, addresses)
}

#[must_use]
pub fn identify_mmap(
    mmap: &crate::target::perf_decode::Mmap<'_>,
) -> Option<(PathBuf, crate::LoadBias)> {
    perf::identify(mmap)
}

pub fn copy_of_process_memory<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    perf::copy_of(pid, range, sources)
}

#[must_use]
pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<Arc<dyn crate::runtime_model::RuntimeModel>> {
    perf::code_keepers(info)
}

pub fn stored_code_of(
    keepers: &[Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    perf::stored_code_of(keepers, pid, loaded, mapped)
}

#[must_use]
pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    range: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    perf::stored_code(pid, info, loaded, range)
}

#[must_use]
pub fn tsc_anchor() -> (u64, u64) {
    perf::tsc_anchor()
}

#[must_use]
#[allow(
    clippy::missing_const_for_fn,
    reason = "non-const on Linux where perf::tsc_is_the_clock probes the host clocksource"
)]
pub fn tsc_is_the_clock() -> bool {
    perf::tsc_is_the_clock()
}

#[cfg(test)]
mod tests;
