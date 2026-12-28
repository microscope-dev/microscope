//! Log file tailer state machine for CRI, Docker `json-file`, globs, and `/var/log` files.
//!
//! Uses confined `openat(..., O_NOFOLLOW)`, atomic `(sha256_256B, dev, ino, offset)`
//! checkpoints, partial-line rejoining across rotations, multi-line stack-trace joining,
//! and JSON field extraction.

mod format;
mod fs;
#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "../logs_tail_tests.rs"]
mod timestamp_tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self as stdfs, File},
    io::{self, Write as _},
    path::{Component, Path, PathBuf},
};

use microscope_data::object::MAX_LOG_BODY_BYTES;
use regex::Regex;

use crate::{
    Result,
    normalizer::{RawSenderContext, TelemetryEvent, unix_now_ns},
};

pub use self::format::{
    LogFormat, MULTILINE_IDLE_NS, MultilineJoiner, ParsedRawLine, PodLogIdentity,
    is_stack_continuation, line_to_raw_log, parse_cri_line, parse_docker_json_line,
    parse_json_timestamp_ns, parse_pod_log_path, parse_rfc3339_ns,
};
pub use self::fs::{
    FileCheckpoint, FileId, RealTailFs, RealTailHandle, TailFs, TailHandle, open_confined_nofollow,
};

use self::fs::{FINGERPRINT_BYTES, fingerprint_handle, prefix_matches};

const OFFSETS_MAGIC: &[u8; 8] = b"MSLOF01\0";

struct TrackedFile<H: TailHandle> {
    path: PathBuf,
    format: LogFormat,
    sender: RawSenderContext,
    handle: H,
    id: FileId,
    fingerprint: [u8; 32],
    fingerprint_len: usize,
    offset: u64,
    /// Unterminated raw byte line buffer (no `\n` yet).
    line_buf: Vec<u8>,
    /// Rejoined CRI `P` / Docker partial message buffer (survives rotation!).
    partial_buf: String,
    partial_ts_ns: i64,
    partial_stream: &'static str,
    multiline: MultilineJoiner,
    /// Previously rotated-out file still being drained to EOF before closing.
    draining_old: Option<(H, u64)>,
}

/// Deterministic log tailer state machine handling rotations, truncations,
/// partial lines across rotations, multi-line stack traces, and offset checkpoints.
pub struct LogTailer<F: TailFs> {
    fs: F,
    files: BTreeMap<PathBuf, TrackedFile<F::Handle>>,
    checkpoints: BTreeMap<PathBuf, FileCheckpoint>,
    multiline_regex: Option<Regex>,
}

impl<F: TailFs> LogTailer<F> {
    #[must_use]
    pub const fn new(fs: F, multiline_regex: Option<Regex>) -> Self {
        Self {
            fs,
            files: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
            multiline_regex,
        }
    }

    pub fn load_checkpoints(&mut self, path: &Path) -> io::Result<()> {
        let Ok(bytes) = stdfs::read(path) else {
            return Ok(());
        };
        let mut cur = bytes.as_slice();
        if cur.len() < 12 || &cur[..8] != OFFSETS_MAGIC {
            return Ok(());
        }
        cur = &cur[8..];
        let count = u32::from_le_bytes(cur[..4].try_into().unwrap_or([0; 4])) as usize;
        cur = &cur[4..];
        for _ in 0..count {
            if cur.len() < 4 {
                break;
            }
            let plen = u32::from_le_bytes(cur[..4].try_into().unwrap_or([0; 4])) as usize;
            cur = &cur[4..];
            if cur.len() < plen + 32 + 24 {
                break;
            }
            let Ok(pstr) = std::str::from_utf8(&cur[..plen]) else {
                break;
            };
            cur = &cur[plen..];
            let mut fp = [0_u8; 32];
            fp.copy_from_slice(&cur[..32]);
            cur = &cur[32..];
            let dev = u64::from_le_bytes(cur[..8].try_into().unwrap_or([0; 8]));
            let ino = u64::from_le_bytes(cur[8..16].try_into().unwrap_or([0; 8]));
            let offset = u64::from_le_bytes(cur[16..24].try_into().unwrap_or([0; 8]));
            cur = &cur[24..];
            self.checkpoints.insert(
                PathBuf::from(pstr),
                FileCheckpoint {
                    fingerprint: fp,
                    dev,
                    ino,
                    offset,
                },
            );
        }
        Ok(())
    }

    pub fn save_checkpoints(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            stdfs::create_dir_all(parent)?;
        }
        let mut all = self.checkpoints.clone();
        for (p, tf) in &self.files {
            all.insert(
                p.clone(),
                FileCheckpoint {
                    fingerprint: tf.fingerprint,
                    dev: tf.id.dev,
                    ino: tf.id.ino,
                    offset: tf.offset,
                },
            );
        }
        let mut buf = Vec::with_capacity(64 + all.len() * 128);
        buf.extend_from_slice(OFFSETS_MAGIC);
        let n = u32::try_from(all.len()).unwrap_or(u32::MAX);
        buf.extend_from_slice(&n.to_le_bytes());
        for (p, ckpt) in &all {
            let pb = p.to_string_lossy();
            let pb_bytes = pb.as_bytes();
            let plen = u32::try_from(pb_bytes.len()).unwrap_or(u32::MAX);
            buf.extend_from_slice(&plen.to_le_bytes());
            buf.extend_from_slice(pb_bytes);
            buf.extend_from_slice(&ckpt.fingerprint);
            buf.extend_from_slice(&ckpt.dev.to_le_bytes());
            buf.extend_from_slice(&ckpt.ino.to_le_bytes());
            buf.extend_from_slice(&ckpt.offset.to_le_bytes());
        }
        let tmp = path.with_extension("bin.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        stdfs::rename(&tmp, path)?;
        Ok(())
    }

    /// Registers a path to tail (resuming from saved checkpoint if fingerprint/inode matches).
    pub fn watch_path(
        &mut self,
        path: PathBuf,
        format: LogFormat,
        mut sender: RawSenderContext,
    ) -> io::Result<()> {
        if self.files.contains_key(&path) {
            return Ok(());
        }
        if let Some(pod_id) = parse_pod_log_path(&path) {
            sender.namespace = pod_id.namespace;
            sender.container.clone_from(&pod_id.container);
            if sender.service.is_empty() {
                sender.service = pod_id.container;
            }
            sender
                .resource
                .insert("k8s.pod.name".to_owned(), pod_id.pod);
            sender.resource.insert("k8s.pod.uid".to_owned(), pod_id.uid);
        }
        let mut handle = self.fs.open_confined(&path)?;
        let id = handle.file_id()?;
        let (fingerprint, fingerprint_len) = fingerprint_handle(&mut handle)?;
        let len = handle.len()?;

        let offset = self
            .checkpoints
            .get(&path)
            .filter(|c| {
                c.dev == id.dev
                    && c.ino == id.ino
                    && c.offset <= len
                    && (c.fingerprint == fingerprint
                        || (c.offset < FINGERPRINT_BYTES as u64
                            && prefix_matches(
                                &mut handle,
                                c.fingerprint,
                                usize::try_from(c.offset).unwrap_or(0),
                            )))
            })
            .map_or(0, |c| c.offset);

        self.files.insert(
            path.clone(),
            TrackedFile {
                path,
                format,
                sender,
                handle,
                id,
                fingerprint,
                fingerprint_len,
                offset,
                line_buf: Vec::new(),
                partial_buf: String::new(),
                partial_ts_ns: 0,
                partial_stream: "stdout",
                multiline: MultilineJoiner::new(self.multiline_regex.clone()),
                draining_old: None,
            },
        );
        Ok(())
    }

    /// Polls all tracked files for new lines, handling rotations (rename + create)
    /// and copytruncate (`len < offset`), returning newly emitted `TelemetryEvent::Log`s.
    pub fn poll_all(&mut self, now_ns: i64, force_flush: bool) -> Vec<TelemetryEvent> {
        let mut events = Vec::new();
        self.poll_into(now_ns, force_flush, || true, |ev| events.push(ev));
        events
    }

    fn poll_into(
        &mut self,
        now_ns: i64,
        force_flush: bool,
        reading: impl Fn() -> bool,
        mut emit: impl FnMut(TelemetryEvent),
    ) {
        let mut buf = vec![0_u8; 64 * 1024];

        for tf in self.files.values_mut() {
            // 1. Check if the path was rotated to a new inode.
            if let Ok(path_id) = self.fs.stat_path(&tf.path)
                && path_id != tf.id
                && let Ok(mut new_handle) = self.fs.open_confined(&tf.path)
                && let Ok(new_id) = new_handle.file_id()
            {
                let (new_fp, new_fp_len) =
                    fingerprint_handle(&mut new_handle).unwrap_or(([0; 32], 0));
                let old_handle = std::mem::replace(&mut tf.handle, new_handle);
                let old_offset = tf.offset;
                tf.id = new_id;
                tf.fingerprint = new_fp;
                tf.fingerprint_len = new_fp_len;
                tf.offset = 0;
                // Keep old FD to drain to EOF before reading new file!
                tf.draining_old = Some((old_handle, old_offset));
            }

            // 2. Drain rotated-out FD completely to EOF before advancing into the new inode.
            if let Some((mut old_h, mut old_off)) = tf.draining_old.take() {
                while reading() {
                    match old_h.read_at(old_off, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            old_off = old_off.saturating_add(n as u64);
                            feed_bytes(tf, &buf[..n], now_ns, &mut emit);
                        }
                    }
                }
            }

            // 3. Check for in-place truncation/overwrite (copytruncate):
            //    len < offset OR the hashed prefix [0..fingerprint_len] changed!
            let truncated = tf.handle.len().is_ok_and(|len| len < tf.offset)
                || (tf.offset > 0
                    && !prefix_matches(&mut tf.handle, tf.fingerprint, tf.fingerprint_len));
            if truncated {
                tf.offset = 0;
                tf.line_buf.clear();
                tf.fingerprint_len = 0;
                if let Ok((fp, fp_len)) = fingerprint_handle(&mut tf.handle) {
                    tf.fingerprint = fp;
                    tf.fingerprint_len = fp_len;
                }
            }

            // 4. Read new bytes from current handle.
            while reading() {
                match tf.handle.read_at(tf.offset, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        tf.offset = tf.offset.saturating_add(n as u64);
                        feed_bytes(tf, &buf[..n], now_ns, &mut emit);
                    }
                }
            }

            // Keep fingerprint synced until the file has a full 256-byte prefix.
            if tf.fingerprint_len < FINGERPRINT_BYTES
                && let Ok((fp, fp_len)) = fingerprint_handle(&mut tf.handle)
            {
                tf.fingerprint = fp;
                tf.fingerprint_len = fp_len;
            }

            // 5. Flush idle multi-line buffer if idle >= 200ms (or forced).
            if let Some((ts, stream, body)) = tf.multiline.flush_idle(now_ns, force_flush) {
                emit(TelemetryEvent::Log(line_to_raw_log(
                    ts, stream, body, &tf.sender,
                )));
            }
        }
    }
}

fn feed_bytes<H: TailHandle>(
    tf: &mut TrackedFile<H>,
    data: &[u8],
    now_ns: i64,
    emit: &mut impl FnMut(TelemetryEvent),
) {
    for &b in data {
        if b == b'\n' {
            let raw_line = String::from_utf8_lossy(&tf.line_buf).into_owned();
            tf.line_buf.clear();
            process_raw_line(tf, &raw_line, now_ns, emit);
        } else if tf.line_buf.len() < MAX_LOG_BODY_BYTES {
            tf.line_buf.push(b);
        }
    }
}

fn process_raw_line<H: TailHandle>(
    tf: &mut TrackedFile<H>,
    raw_line: &str,
    now_ns: i64,
    emit: &mut impl FnMut(TelemetryEvent),
) {
    let parsed = match tf.format {
        LogFormat::Cri => parse_cri_line(raw_line).unwrap_or_else(|| ParsedRawLine {
            ts_ns: now_ns,
            stream: "stdout",
            is_partial: false,
            message: raw_line.to_owned(),
        }),
        LogFormat::DockerJson => {
            parse_docker_json_line(raw_line).unwrap_or_else(|| ParsedRawLine {
                ts_ns: now_ns,
                stream: "stdout",
                is_partial: false,
                message: raw_line.to_owned(),
            })
        }
        LogFormat::Plain => ParsedRawLine {
            ts_ns: now_ns,
            stream: "stdout",
            is_partial: false,
            message: raw_line.to_owned(),
        },
    };

    if parsed.is_partial {
        if tf.partial_buf.is_empty() {
            tf.partial_ts_ns = parsed.ts_ns;
            tf.partial_stream = parsed.stream;
        }
        let avail = MAX_LOG_BODY_BYTES.saturating_sub(tf.partial_buf.len());
        if avail > 0 {
            let take = parsed.message.len().min(avail);
            let mut end = take;
            while end > 0 && !parsed.message.is_char_boundary(end) {
                end -= 1;
            }
            tf.partial_buf.push_str(&parsed.message[..end]);
        }
        return;
    }

    let (ts_ns, stream, full_msg) = if tf.partial_buf.is_empty() {
        (parsed.ts_ns, parsed.stream, parsed.message)
    } else {
        let mut combined = std::mem::take(&mut tf.partial_buf);
        let avail = MAX_LOG_BODY_BYTES.saturating_sub(combined.len());
        if avail > 0 {
            let take = parsed.message.len().min(avail);
            let mut end = take;
            while end > 0 && !parsed.message.is_char_boundary(end) {
                end -= 1;
            }
            combined.push_str(&parsed.message[..end]);
        }
        (tf.partial_ts_ns, tf.partial_stream, combined)
    };

    if let Some((ets, estream, ebody)) = tf.multiline.push(ts_ns, stream, &full_msg, now_ns) {
        emit(TelemetryEvent::Log(line_to_raw_log(
            ets, estream, ebody, &tf.sender,
        )));
    }
}

/// Scans `/proc/<pid>/fd` for regular files open under `/var/log` by tracked PIDs.
#[must_use]
pub fn discover_tracked_var_log_files(pids: &[u32]) -> Vec<(u32, PathBuf)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for &pid in pids {
        let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        let Ok(entries) = stdfs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = stdfs::read_link(entry.path()) else {
                continue;
            };
            if target.starts_with("/var/log") && target.is_file() && seen.insert(target.clone()) {
                out.push((pid, target));
            }
        }
    }
    out
}

fn expand_glob(pattern: &str) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(if pattern.starts_with('/') {
        "/"
    } else {
        "."
    })];
    for component in Path::new(pattern).components() {
        let Component::Normal(part) = component else {
            if component == Component::ParentDir {
                return Vec::new();
            }
            continue;
        };
        let part = part.to_string_lossy();
        if part.contains(['*', '?']) {
            let mut matches = Vec::new();
            for parent in paths {
                let Ok(entries) = stdfs::read_dir(parent) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if microscope_cloud_wire::select::glob_matches(
                        &part,
                        &entry.file_name().to_string_lossy(),
                    ) && entry.file_type().is_ok_and(|t| !t.is_symlink())
                    {
                        matches.push(entry.path());
                    }
                }
            }
            paths = matches;
        } else {
            for path in &mut paths {
                path.push(part.as_ref());
            }
        }
    }
    paths.retain(|p| stdfs::symlink_metadata(p).is_ok_and(|m| m.is_file()));
    paths
}

pub(crate) fn run(
    src: &crate::Source,
    mut cfg: crate::LogSourceConfig,
    checkpoint: &Path,
) -> Result<()> {
    use notify::Watcher as _;
    use std::time::{Duration, Instant};

    if cfg.pod_logs {
        cfg.globs.push("/var/log/pods/*/*/*.log".into());
        cfg.globs
            .push("/var/lib/docker/containers/*/*-json.log".into());
    }
    let regex = cfg.multiline_regex.as_deref().map(Regex::new).transpose()?;
    let mut tailer = LogTailer::new(RealTailFs, regex);
    tailer.load_checkpoints(checkpoint)?;
    let thread = std::thread::current();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|e| !e.kind.is_access()) {
            thread.unpark();
        }
    })
    .ok();
    let mut next_scan = Instant::now();
    let mut last_ckpt = Instant::now();
    let emit = |ev| {
        let _ = src.tx.blocking_send(ev);
    };
    while src.running() {
        if Instant::now() >= next_scan {
            let mut paths: BTreeMap<_, _> = discover_tracked_var_log_files(&src.tracked_pids())
                .into_iter()
                .map(|(pid, path)| (path, Some(pid)))
                .collect();
            for path in cfg.globs.iter().flat_map(|g| expand_glob(g)) {
                paths.entry(path).or_default();
            }
            // Never attribute later writes to a process that closed the file.
            tailer.files.retain(|path, file| {
                if file.sender.pid.is_some() && paths.get(path) != Some(&file.sender.pid) {
                    tailer.checkpoints.insert(
                        path.clone(),
                        FileCheckpoint {
                            fingerprint: file.fingerprint,
                            dev: file.id.dev,
                            ino: file.id.ino,
                            offset: file.offset,
                        },
                    );
                    return false;
                }
                true
            });
            for (path, pid) in paths {
                if tailer.files.contains_key(&path) {
                    continue;
                }
                let format = if parse_pod_log_path(&path).is_some() {
                    LogFormat::Cri
                } else if path.to_string_lossy().ends_with("-json.log") {
                    LogFormat::DockerJson
                } else {
                    LogFormat::Plain
                };
                let sender = RawSenderContext {
                    pid,
                    kernel_verified_pid: pid.is_some(),
                    project: src.project.clone(),
                    ..Default::default()
                };
                if let Err(e) = tailer.watch_path(path.clone(), format, sender) {
                    src.stats
                        .set_receiver_status("logs_tail", format!("open error: {e}"));
                } else if let (Some(w), Some(parent)) = (&mut watcher, path.parent()) {
                    let _ = w.watch(parent, notify::RecursiveMode::NonRecursive);
                }
            }
            next_scan = Instant::now() + Duration::from_secs(1);
        }
        tailer.poll_into(unix_now_ns(), false, || src.running(), emit);
        tailer
            .files
            .retain(|p, tf| p.exists() || tf.multiline.has_pending());
        if last_ckpt.elapsed() >= Duration::from_secs(30) {
            tailer.save_checkpoints(checkpoint)?;
            last_ckpt = Instant::now();
        }
        std::thread::park_timeout(Duration::from_millis(200));
    }
    tailer.poll_into(unix_now_ns(), true, || false, emit);
    tailer.save_checkpoints(checkpoint)?;
    Ok(())
}

/// Fuzz entry point for CRI and Docker JSON log parsing + multi-line joining.
pub fn fuzz_cri_and_docker(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let mut ml = MultilineJoiner::default();
    let sender = RawSenderContext::default();
    for line in text.lines() {
        if let Some(p) = parse_cri_line(line) {
            let _ = ml.push(p.ts_ns, p.stream, &p.message, 1_700_000_000_000_000_000);
        }
        if let Some(p) = parse_docker_json_line(line) {
            let _ = line_to_raw_log(p.ts_ns, p.stream, p.message, &sender);
        }
    }
    let _ = ml.flush_idle(1_700_000_001_000_000_000, true);
}
