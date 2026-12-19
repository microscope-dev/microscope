//! Shared [`MacosTask`] primitive for Phase 4 debugging, Phase 5 profiling,
//! Phase 7 runtime inspection, and Phase 8 syscall tracing.
//!
//! Owns the target's Mach task port ([`SendRight`]), stages and injects the
//! embedded `libmicroscope_preload.dylib`, classifies `task_for_pid` / launch
//! refusals using `csops` and `LC_CODE_SIGNATURE`, and provides page-batched
//! icache-flushed code patching and VM read/write helpers.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::debug_info::macho::parse_code_signature;
use crate::protocol::LaunchOptions;
use crate::{Error, Result};

use super::sys::{
    self, KernError, MACH_RCV_TIMED_OUT, ReceiveRight, SendOnceRight, SendRight, SuspendToken,
    VM_PROT_COPY, VM_PROT_EXECUTE, VM_PROT_READ, VM_PROT_WRITE, VmRegionInfo,
};
use super::wire::{
    DecodedMessage, PreloadHandoff, decode_message, encode_preload_go_ahead,
    encode_preload_go_ahead_stop,
};

const PRELOAD_DYLIB_BYTES: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/libmicroscope_preload.dylib"));

pub const PRELOAD_DYLIB_BASENAME: &str = "libmicroscope_preload.dylib";

const CS_GET_TASK_ALLOW: u32 = 0x0000_0004;
const CS_RUNTIME: u32 = 0x0001_0000;
const CS_PLATFORM_BINARY: u32 = 0x0400_0000;
const PAGE_SIZE: u64 = 16 * 1024;
const PAGE_MASK: u64 = !(PAGE_SIZE - 1);

static SPAWN_LOCK: Mutex<()> = Mutex::new(());
static STAGED_PRELOAD: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();

/// Stages the embedded, ad-hoc signed `libmicroscope_preload.dylib` into a
/// private `0700` directory owned by the current effective UID.
pub fn stage_preload_dylib() -> io::Result<PathBuf> {
    let cached =
        STAGED_PRELOAD.get_or_init(|| stage_preload_dylib_inner().map_err(|e| e.to_string()));
    match cached {
        Ok(path) if path.is_file() => Ok(path.clone()),
        Ok(_) => stage_preload_dylib_inner(),
        Err(msg) => Err(io::Error::other(msg.clone())),
    }
}

fn stage_preload_dylib_inner() -> io::Result<PathBuf> {
    let uid = sys::effective_uid();
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("microscope-preload-{uid}"));
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let meta = fs::symlink_metadata(&dir)?;
    if meta.file_type().is_symlink() || meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to stage preload dylib into untrusted directory {}",
                dir.display()
            ),
        ));
    }

    let hash = fnv1a_64(PRELOAD_DYLIB_BYTES);
    let target = dir.join(format!("{hash:016x}-{PRELOAD_DYLIB_BASENAME}"));
    if !target.is_file() {
        let tmp = dir.join(format!(".tmp-{}-{hash:016x}", std::process::id()));
        fs::write(&tmp, PRELOAD_DYLIB_BYTES)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700))?;
        if let Err(err) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            if !target.is_file() {
                return Err(err);
            }
        }
    }
    Ok(target)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Checks whether a Mach-O binary on disk is blocked from preload launch
/// (Apple platform binary, hardened runtime without `get-task-allow`, or
/// unsupported Rosetta x86-64 / `arm64e` slice).
#[must_use]
pub fn classify_binary_refusal(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let display = path.display();
    let short = path
        .file_name()
        .map_or_else(|| display.to_string(), |n| n.to_string_lossy().into_owned());

    if let Some(reason) = check_unsupported_macho_arch(&bytes, &short) {
        return Some(reason);
    }

    let sig = parse_code_signature(&bytes)?;
    if sig.is_platform_binary {
        return Some(format!(
            "macOS refused access to {display}\n  \
             {short} is an Apple platform binary (CS_PLATFORM_BINARY). \
             macOS blocks debugging system binaries while System Integrity Protection is enabled."
        ));
    }
    if sig.is_hardened_runtime() && !sig.has_get_task_allow && !sig.has_cs_get_task_allow_flag() {
        return Some(format!(
            "macOS refused access to {display}\n  \
             {short} uses the hardened runtime without com.apple.security.get-task-allow. \
             macOS blocks library injection and task_for_pid on hardened binaries without get-task-allow."
        ));
    }
    None
}

fn check_unsupported_macho_arch(bytes: &[u8], short: &str) -> Option<String> {
    let magic = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    if magic == 0xfeed_facf && bytes.len() >= 12 {
        let cputype = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
        let cpusubtype = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) & 0x00ff_ffff;
        if cputype == 0x0100_0007 {
            return Some(format!(
                "{short} is an x86-64 (Rosetta) binary; microscope on macOS supports native arm64 binaries only"
            ));
        }
        if cputype == 0x0100_000c && cpusubtype == 2 {
            return Some(format!(
                "{short} is an arm64e binary; XNU blocks register writes from an arm64 debugger to an arm64e process"
            ));
        }
    }
    None
}

/// Formats the exact Section 2 actionable diagnostic when `task_for_pid(pid)` fails.
#[must_use]
pub fn classify_pid_refusal(pid: u32) -> String {
    let path = sys::process_path(pid);
    let path_str = path
        .as_ref()
        .map_or_else(|| format!("pid {pid}"), |p| p.display().to_string());
    let short = path.as_ref().and_then(|p| p.file_name()).map_or_else(
        || format!("pid {pid}"),
        |n| n.to_string_lossy().into_owned(),
    );

    let flags = sys::csops_status(pid).unwrap_or(0);
    if (flags & CS_PLATFORM_BINARY) != 0 {
        return format!(
            "macOS refused access to pid {pid} ({path_str})\n  \
             {short} is an Apple platform binary (CS_PLATFORM_BINARY). \
             macOS blocks debugging system binaries while System Integrity Protection is enabled."
        );
    }
    if (flags & CS_RUNTIME) != 0 && (flags & CS_GET_TASK_ALLOW) == 0 {
        return format!(
            "macOS refused access to pid {pid} ({path_str})\n  \
             {short} uses the hardened runtime (CS_RUNTIME) without get-task-allow. \
             macOS blocks debugging hardened binaries unless they are signed with com.apple.security.get-task-allow."
        );
    }
    let launch_hint = path
        .as_ref()
        .map_or_else(|| "./app".to_owned(), |p| p.display().to_string());
    format!(
        "macOS refused access to pid {pid} ({path_str})\n  \
         Target is ad-hoc signed without get-task-allow, and this session has no GUI authorization prompt. One of these will work:\n    \
         - launch it under microscope: microscope debug {launch_hint}\n    \
         - re-sign it with com.apple.security.get-task-allow\n    \
         - run from Terminal in a logged-in macOS desktop session and approve the prompt\n    \
         - run with sudo: sudo microscope debug --pid {pid}"
    )
}

/// A secondary child process handoff received while waiting for a launched target.
pub type QueuedHandoff = (PreloadHandoff, SendRight, Option<SendOnceRight>);

/// Result of spawning a macOS target with `libmicroscope_preload.dylib`.
pub struct PreloadSpawn {
    pub child: Child,
    pub task: MacosTask,
    pub other_handoffs: Vec<QueuedHandoff>,
}

/// Owned handle to a target macOS process's Mach task port.
pub struct MacosTask {
    pid: u32,
    task: RwLock<SendRight>,
    preload_reply: Mutex<Option<SendOnceRight>>,
    preload_dylib_path: Option<PathBuf>,
}

impl std::fmt::Debug for MacosTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacosTask")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl MacosTask {
    /// Wraps a task port delivered by `libmicroscope_preload.dylib`.
    #[must_use]
    pub fn from_handoff(
        pid: u32,
        task_port: SendRight,
        reply_port: Option<SendOnceRight>,
        preload_dylib_path: Option<PathBuf>,
    ) -> Self {
        Self {
            pid,
            task: RwLock::new(task_port),
            preload_reply: Mutex::new(reply_port),
            preload_dylib_path,
        }
    }

    /// Acquires a task port for a running PID via `task_for_pid(2)`, producing
    /// an actionable Section 2 refusal diagnostic on failure.
    pub fn attach_pid(pid: u32) -> Result<Self> {
        let port =
            sys::task_for_pid(pid).map_err(|_| Error::internal(classify_pid_refusal(pid)))?;
        Ok(Self {
            pid,
            task: RwLock::new(port),
            preload_reply: Mutex::new(None),
            preload_dylib_path: None,
        })
    }

    /// Spawns `executable` with `libmicroscope_preload.dylib` injected and
    /// blocks until the target's constructor hands over its task port.
    ///
    /// The returned child stays paused in `microscope_preload_handoff` until
    /// [`Self::release_preload`] is called. Any extra handoff messages from
    /// spawned grandchildren that arrive during the wait are returned in the
    /// third tuple element (or released immediately if `release_others` is set).
    pub fn spawn_with_preload(
        executable: &Path,
        options: &LaunchOptions,
        handoff_port: &ReceiveRight,
        extra_env: &[(&str, &str)],
        release_others: bool,
    ) -> Result<PreloadSpawn> {
        let resolved = crate::backend::resolve_shebang_env_command(executable, &options.arguments);
        let (spawn_program, spawn_args): (PathBuf, Vec<OsString>) = match resolved {
            Some((interp, args)) => (interp, args),
            None => (
                executable.to_path_buf(),
                options.arguments.iter().map(OsString::from).collect(),
            ),
        };

        if let Some(refusal) = classify_binary_refusal(&spawn_program) {
            return Err(Error::internal(refusal));
        }

        let mut cmd = Command::new(&spawn_program);
        cmd.args(&spawn_args);
        if let Some(dir) = &options.working_directory {
            cmd.current_dir(dir);
        }
        for (key, value) in &options.environment {
            match value {
                Some(val) => {
                    cmd.env(key, val);
                }
                None => {
                    cmd.env_remove(key);
                }
            }
        }
        Self::spawn_prepared_command_with_preload(
            cmd,
            &spawn_program,
            handoff_port,
            extra_env,
            release_others,
        )
    }

    /// Spawns a caller-configured [`Command`] (preserving stdio redirections,
    /// pipes, working directory, and environment) with `libmicroscope_preload.dylib`
    /// injected and blocks until the target hands over its task port.
    pub fn spawn_command_with_preload(
        cmd: Command,
        resolved_program: &Path,
        handoff_port: &ReceiveRight,
        extra_env: &[(&str, &str)],
        release_others: bool,
    ) -> Result<PreloadSpawn> {
        if let Some(refusal) = classify_binary_refusal(resolved_program) {
            return Err(Error::internal(refusal));
        }
        Self::spawn_prepared_command_with_preload(
            cmd,
            resolved_program,
            handoff_port,
            extra_env,
            release_others,
        )
    }

    fn spawn_prepared_command_with_preload(
        mut cmd: Command,
        spawn_program: &Path,
        handoff_port: &ReceiveRight,
        extra_env: &[(&str, &str)],
        release_others: bool,
    ) -> Result<PreloadSpawn> {
        let dylib = stage_preload_dylib()
            .map_err(|e| Error::internal(format!("failed to stage macOS preload dylib: {e}")))?;

        let send_right = handoff_port
            .make_send_right()
            .map_err(|e| Error::internal(format!("make_send_right failed: {e}")))?;

        let existing_insert = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "DYLD_INSERT_LIBRARIES").then_some(v.map(ToOwned::to_owned)))
            .flatten()
            .or_else(|| std::env::var_os("DYLD_INSERT_LIBRARIES"));
        let mut dyld_insert = dylib.as_os_str().to_os_string();
        if let Some(existing) = existing_insert
            && !existing.is_empty()
        {
            dyld_insert.push(":");
            dyld_insert.push(existing);
        }
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.env("DYLD_INSERT_LIBRARIES", &dyld_insert);

        let mut child = {
            let _guard = SPAWN_LOCK
                .lock()
                .map_err(|_| Error::internal("macOS spawn lock poisoned"))?;
            sys::mach_ports_register_self(&[send_right.as_raw()])
                .map_err(|e| Error::internal(format!("mach_ports_register failed: {e}")))?;
            let spawned = cmd.spawn();
            let _ = sys::mach_ports_register_self(&[]);
            spawned.map_err(|e| {
                Error::internal(format!("failed to spawn {}: {e}", spawn_program.display()))
            })?
        };
        drop(send_right);

        let child_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut buf = [0_u8; 256];
        let mut others = Vec::new();

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::internal(format!(
                    "timed out waiting for macOS preload task-port handoff from pid {child_pid} ({})",
                    spawn_program.display()
                )));
            }
            let slice_ms = u32::try_from(remaining.as_millis().min(50)).unwrap_or(50);
            match sys::mach_msg_recv(handoff_port, &mut buf, Some(slice_ms)) {
                Ok(n) => {
                    let msg_bytes = buf.get(..n).unwrap_or_default();
                    let Ok(DecodedMessage::PreloadHandoff(handoff)) = decode_message(msg_bytes)
                    else {
                        continue;
                    };
                    let task_port = SendRight::from_raw(handoff.task_port);
                    let reply_port = SendOnceRight::from_raw(handoff.reply_port);
                    let Some(task_port) = task_port else {
                        continue;
                    };
                    if handoff.pid == child_pid {
                        let task =
                            Self::from_handoff(child_pid, task_port, reply_port, Some(dylib));
                        return Ok(PreloadSpawn {
                            child,
                            task,
                            other_handoffs: others,
                        });
                    }
                    if release_others {
                        if let Some(reply) = reply_port {
                            let go = encode_preload_go_ahead(reply.as_raw());
                            let _ = sys::mach_msg_send(&go);
                            let _ = reply.into_raw();
                        }
                    } else {
                        others.push((handoff, task_port, reply_port));
                    }
                }
                Err(KernError(code)) if code == MACH_RCV_TIMED_OUT => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Err(Error::internal(format!(
                            "target {} exited ({status}) before macOS preload handoff completed",
                            spawn_program.display()
                        )));
                    }
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::internal(format!(
                        "mach_msg receive failed during preload handoff: {err}"
                    )));
                }
            }
        }
    }

    /// Releases the target from `libmicroscope_preload.dylib`'s constructor
    /// barrier by replying with `MSG_ID_PRELOAD_GO_AHEAD`. Idempotent.
    pub fn release_preload(&self) -> Result<()> {
        self.release_preload_inner(false)
    }

    /// Releases the target from `libmicroscope_preload.dylib`'s constructor
    /// barrier and asks it to raise `SIGSTOP` immediately (initial launch stop).
    pub fn release_preload_with_stop(&self) -> Result<()> {
        self.release_preload_inner(true)
    }

    fn release_preload_inner(&self, stop_after: bool) -> Result<()> {
        let reply = self
            .preload_reply
            .lock()
            .map_err(|_| Error::internal("preload reply lock poisoned"))?
            .take();
        if let Some(reply_port) = reply {
            let msg = if stop_after {
                encode_preload_go_ahead_stop(reply_port.as_raw())
            } else {
                encode_preload_go_ahead(reply_port.as_raw())
            };
            let kr = sys::mach_msg_send(&msg);
            // `MACH_MSG_TYPE_MOVE_SEND_ONCE` consumes the send-once right on success.
            if kr.is_ok() {
                let _ = reply_port.into_raw();
            } else {
                // Drop cleans up the send-once right if send failed.
                drop(reply_port);
                if let Err(err) = kr {
                    return Err(Error::internal(format!(
                        "failed to send preload go-ahead to pid {}: {err}",
                        self.pid
                    )));
                }
            }
        }
        Ok(())
    }

    /// Atomically swaps in a new Mach task port and preload reply barrier from
    /// an `execve(2)` handoff for the same PID.
    pub fn swap_exec_handoff(
        &self,
        new_port: SendRight,
        new_reply: Option<SendOnceRight>,
    ) -> Result<()> {
        self.swap_task_port(new_port)?;
        let mut guard = self
            .preload_reply
            .lock()
            .map_err(|_| Error::internal("preload reply lock poisoned"))?;
        *guard = new_reply;
        drop(guard);
        Ok(())
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    #[must_use]
    pub fn preload_dylib_path(&self) -> Option<&Path> {
        self.preload_dylib_path.as_deref()
    }

    /// Executes `f` with a shared borrow of the current Mach task port.
    pub fn with_port<R>(&self, f: impl FnOnce(&SendRight) -> R) -> Result<R> {
        let guard = self
            .task
            .read()
            .map_err(|_| Error::internal("task port lock poisoned"))?;
        Ok(f(&guard))
    }

    /// Atomically replaces the task port after `execve(2)` replaces the Mach task.
    pub fn swap_task_port(&self, new_port: SendRight) -> Result<()> {
        let mut guard = self
            .task
            .write()
            .map_err(|_| Error::internal("task port lock poisoned"))?;
        *guard = new_port;
        drop(guard);
        Ok(())
    }

    /// Suspends the task using XNU's crash-safe `task_suspend2` token.
    pub fn suspend(&self) -> Result<SuspendToken> {
        self.with_port(sys::suspend_task)?
            .map_err(|e| Error::internal(format!("task_suspend2 failed for pid {}: {e}", self.pid)))
    }

    pub fn read_memory(&self, address: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let guard = self
            .task
            .read()
            .map_err(|_| io::Error::other("task port lock poisoned"))?;
        match sys::mach_vm_read(&guard, address, buf) {
            Ok(n) => Ok(n),
            Err(first_err) => {
                // `mach_vm_read_overwrite` is all-or-nothing when a read crosses
                // into an unmapped page (e.g., reading `dyld` image 0's path near
                // the top of the initial stack under a minimal environment, or
                // reading C strings / stack copies near a guard page). Fall back
                // to page-clamped reads so callers observe partial-read semantics
                // matching Linux `process_vm_readv`.
                let page_size = sys::page_size().max(4096) as u64;
                let offset_in_page = address % page_size;
                let first_chunk = usize::try_from(page_size - offset_in_page)
                    .unwrap_or(buf.len())
                    .min(buf.len());
                if first_chunk >= buf.len() {
                    return Err(io::Error::other(format!(
                        "mach_vm_read_overwrite({address:#x}): {first_err}"
                    )));
                }
                let mut total = 0_usize;
                let mut addr = address;
                let mut chunk_len = first_chunk;
                while total < buf.len() {
                    let end = (total + chunk_len).min(buf.len());
                    let Some(slice) = buf.get_mut(total..end) else {
                        break;
                    };
                    match sys::mach_vm_read(&guard, addr, slice) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            total += n;
                            addr = addr.saturating_add(n as u64);
                            if n < slice.len() {
                                break;
                            }
                            chunk_len = usize::try_from(page_size).unwrap_or(4096);
                        }
                    }
                }
                if total > 0 {
                    Ok(total)
                } else {
                    Err(io::Error::other(format!(
                        "mach_vm_read_overwrite({address:#x}): {first_err}"
                    )))
                }
            }
        }
    }

    pub fn read_memory_exact(&self, address: u64, buf: &mut [u8]) -> io::Result<()> {
        let n = self.read_memory(address, buf)?;
        if n == buf.len() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "short Mach VM read at {address:#x}: got {n} of {} bytes",
                    buf.len()
                ),
            ))
        }
    }

    pub fn read_u64(&self, address: u64) -> io::Result<u64> {
        let mut buf = [0_u8; 8];
        self.read_memory_exact(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub fn read_u32(&self, address: u64) -> io::Result<u32> {
        let mut buf = [0_u8; 4];
        self.read_memory_exact(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub fn write_memory(&self, address: u64, data: &[u8]) -> io::Result<()> {
        let guard = self
            .task
            .read()
            .map_err(|_| io::Error::other("task port lock poisoned"))?;
        sys::mach_vm_write(&guard, address, data)
            .map_err(|e| io::Error::other(format!("mach_vm_write({address:#x}): {e}")))
    }

    /// Patches one or more code sites using 16 KiB page-batched
    /// `VM_PROT_READ|VM_PROT_WRITE|VM_PROT_COPY` -> `mach_vm_write` ->
    /// `MATTR_VAL_CACHE_FLUSH` -> restore `R|X`.
    pub fn patch_instructions(&self, patches: &[(u64, &[u8])]) -> Result<()> {
        if patches.is_empty() {
            return Ok(());
        }

        // Split any patch that straddles a 16 KiB page boundary and group by page.
        let mut by_page: BTreeMap<u64, Vec<(u64, &[u8])>> = BTreeMap::new();
        for &(addr, bytes) in patches {
            let mut cursor = addr;
            let mut rest = bytes;
            while !rest.is_empty() {
                let page = cursor & PAGE_MASK;
                let page_end = page.saturating_add(PAGE_SIZE);
                let avail = usize::try_from(page_end.saturating_sub(cursor)).unwrap_or(rest.len());
                let take = rest.len().min(avail);
                if let (Some(chunk), Some(tail)) = (rest.get(..take), rest.get(take..)) {
                    by_page.entry(page).or_default().push((cursor, chunk));
                    cursor = cursor.saturating_add(take as u64);
                    rest = tail;
                } else {
                    break;
                }
            }
        }

        self.with_port(|task| -> Result<()> {
            let regions = sys::mach_vm_regions(task).unwrap_or_default();
            for (page, page_patches) in by_page {
                let restore_prot = regions
                    .iter()
                    .find(|r| page >= r.address && page < r.address.saturating_add(r.size))
                    .map_or(VM_PROT_READ | VM_PROT_EXECUTE, |r| {
                        (r.protection & (VM_PROT_READ | VM_PROT_WRITE | VM_PROT_EXECUTE))
                            | VM_PROT_READ
                            | VM_PROT_EXECUTE
                    });
                let rw = VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY;
                if let Err(err) = sys::mach_vm_protect(task, page, PAGE_SIZE, false, rw) {
                    // Fallback without VM_PROT_COPY for already-writable anonymous/JIT pages.
                    sys::mach_vm_protect(
                        task,
                        page,
                        PAGE_SIZE,
                        false,
                        VM_PROT_READ | VM_PROT_WRITE,
                    )
                    .map_err(|e2| {
                        Error::internal(format!(
                            "mach_vm_protect(RW) failed at {page:#x}: {err}; fallback: {e2}"
                        ))
                    })?;
                }

                let mut write_err = None;
                for (addr, chunk) in page_patches {
                    if let Err(err) = sys::mach_vm_write(task, addr, chunk) {
                        write_err = Some(Error::internal(format!(
                            "mach_vm_write failed at {addr:#x}: {err}"
                        )));
                        break;
                    }
                }

                let _ = sys::mach_vm_cache_flush(task, page, PAGE_SIZE);
                let restore = sys::mach_vm_protect(task, page, PAGE_SIZE, false, restore_prot);

                if let Some(err) = write_err {
                    return Err(err);
                }
                restore.map_err(|e| {
                    Error::internal(format!(
                        "mach_vm_protect({restore_prot:#x}) restore failed at {page:#x}: {e}"
                    ))
                })?;
            }
            Ok(())
        })?
    }

    pub fn vm_regions(&self) -> Result<Vec<VmRegionInfo>> {
        self.with_port(sys::mach_vm_regions)?
            .map_err(|e| Error::internal(format!("mach_vm_region_recurse failed: {e}")))
    }

    pub fn is_executable(&self, address: u64) -> Result<bool> {
        let regions = self.vm_regions()?;
        Ok(regions.iter().any(|r| {
            address >= r.address
                && address < r.address.saturating_add(r.size)
                && (r.protection & VM_PROT_EXECUTE) != 0
        }))
    }

    pub fn task_events(&self) -> Result<sys::TaskEventsInfo> {
        self.with_port(sys::task_events_info)?
            .map_err(|e| Error::internal(format!("task_info(TASK_EVENTS_INFO) failed: {e}")))
    }

    /// Reads up to `out.len()` active stack bytes starting at `sp` using an
    /// already-borrowed task port, stopping cleanly at the first unmapped guard
    /// page without failing the whole read.
    pub fn read_stack_from_port(task_port: &SendRight, sp: u64, out: &mut [u8]) -> usize {
        if sp == 0 || out.is_empty() {
            return 0;
        }
        if let Ok(n) = sys::mach_vm_read(task_port, sp, out) {
            return n;
        }
        // Fallback: read page-aligned chunks until hitting the stack guard page.
        let mut copied = 0_usize;
        while copied < out.len() {
            let addr = sp.saturating_add(copied as u64);
            let next_page = (addr & PAGE_MASK).saturating_add(PAGE_SIZE);
            let page_rem = usize::try_from(next_page.saturating_sub(addr)).unwrap_or(0);
            let step = page_rem.min(out.len() - copied);
            if step == 0 {
                break;
            }
            let Some(dst) = out.get_mut(copied..copied + step) else {
                break;
            };
            match sys::mach_vm_read(task_port, addr, dst) {
                Ok(n) if n > 0 => {
                    copied += n;
                    if n < step {
                        break;
                    }
                }
                _ => break,
            }
        }
        copied
    }

    /// Reads up to `out.len()` active stack bytes starting at `sp`, stopping
    /// cleanly at the first unmapped guard page without failing the whole read.
    #[allow(dead_code)]
    pub fn read_stack(&self, sp: u64, out: &mut [u8]) -> usize {
        self.with_port(|port| Self::read_stack_from_port(port, sp, out))
            .unwrap_or(0)
    }
}

static LIVE_TASKS: OnceLock<Mutex<BTreeMap<u32, Weak<MacosTask>>>> = OnceLock::new();

fn live_tasks() -> &'static Mutex<BTreeMap<u32, Weak<MacosTask>>> {
    LIVE_TASKS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Registers an active [`MacosTask`] so [`crate::process_atlas::ProcessAccess`]
/// (`Collector`, `Jit`, `LiveProcessMemory`, `Snapshotter`) can access live
/// memory and mappings without calling `task_for_pid(2)` again.
pub fn register_live_task(task: &Arc<MacosTask>) {
    if let Ok(mut guard) = live_tasks().lock() {
        guard.retain(|_, weak| weak.strong_count() > 0);
        guard.insert(task.pid(), Arc::downgrade(task));
    }
}

/// Looks up a previously registered live [`MacosTask`] by BSD PID.
#[must_use]
pub fn lookup_live_task(pid: u32) -> Option<Arc<MacosTask>> {
    let guard = live_tasks().lock().ok()?;
    guard.get(&pid).and_then(Weak::upgrade)
}
