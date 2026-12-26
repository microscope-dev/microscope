//! Log file tailer state machine for CRI, Docker `json-file`, globs, and `/var/log` files.
//!
//! Uses confined `openat(..., O_NOFOLLOW)`, atomic `(sha256_256B, dev, ino, offset)`
//! checkpoints, partial-line rejoining across rotations, multi-line stack-trace joining,
//! and JSON field extraction.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read as _, Seek as _, SeekFrom, Write as _},
    os::fd::AsFd as _,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

use aws_lc_rs::digest::{SHA256, digest};
use microscope_data::object::MAX_LOG_BODY_BYTES;
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use regex::Regex;

use super::{
    normalizer::{RawLog, RawSenderContext, TelemetryEvent, unix_now_ns},
    otlp_json::{parse_hex_16, parse_hex_u64},
};

const OFFSETS_MAGIC: &[u8; 8] = b"MSLOF01\0";
/// Multi-line idle flush threshold (200 ms in nanoseconds).
pub const MULTILINE_IDLE_NS: i64 = 200_000_000;
const FINGERPRINT_BYTES: usize = 256;

/// Log format detected or configured for a tailed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Cri,
    DockerJson,
    Plain,
}

/// Identity extracted from `/var/log/pods/<ns>_<pod>_<uid>/<container>/<restart>.log`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodLogIdentity {
    pub namespace: String,
    pub pod: String,
    pub uid: String,
    pub container: String,
}

/// Parses Kubernetes pod log path `/var/log/pods/<ns>_<pod>_<uid>/<container>/<restart>.log`.
#[must_use]
pub fn parse_pod_log_path(path: &Path) -> Option<PodLogIdentity> {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let idx = parts.iter().position(|&p| p == "pods")?;
    let pod_dir = *parts.get(idx + 1)?;
    let container = (*parts.get(idx + 2)?).to_owned();
    let _file = *parts.get(idx + 3)?;
    // Format: <namespace>_<pod>_<uid>
    let (namespace, rest) = pod_dir.split_once('_')?;
    let (pod, uid) = rest.rsplit_once('_')?;
    if namespace.is_empty() || pod.is_empty() || container.is_empty() {
        return None;
    }
    Some(PodLogIdentity {
        namespace: namespace.to_owned(),
        pod: pod.to_owned(),
        uid: uid.to_owned(),
        container,
    })
}

/// One parsed line from CRI, Docker JSON, or plain file before multi-line joining.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRawLine {
    pub ts_ns: i64,
    pub stream: &'static str,
    pub is_partial: bool,
    pub message: String,
}

/// Parses a CRI log line: `<RFC3339Nano> <stdout|stderr> <P|F> <msg>`.
#[must_use]
pub fn parse_cri_line(line: &str) -> Option<ParsedRawLine> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (ts_str, rest) = line.split_once(' ')?;
    let ts_ns = parse_rfc3339_ns(ts_str)?;
    let (stream_str, rest) = rest.split_once(' ')?;
    let stream = match stream_str {
        "stdout" => "stdout",
        "stderr" => "stderr",
        _ => return None,
    };
    let (flag, msg) = rest.split_once(' ').unwrap_or((rest, ""));
    let is_partial = match flag {
        "P" => true,
        "F" => false,
        _ => return None,
    };
    Some(ParsedRawLine {
        ts_ns,
        stream,
        is_partial,
        message: msg.to_owned(),
    })
}

/// Parses a Docker `json-file` line: `{"log":"...","stream":"stdout","time":"..."}`.
#[must_use]
pub fn parse_docker_json_line(line: &str) -> Option<ParsedRawLine> {
    let line = line.trim_end_matches(['\r', '\n']);
    if !line.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(line).ok()?;
    let log_str = val.get("log")?.as_str()?;
    let stream = match val.get("stream").and_then(serde_json::Value::as_str) {
        Some("stderr") => "stderr",
        _ => "stdout",
    };
    let ts_ns = val
        .get("time")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_rfc3339_ns)
        .unwrap_or(0);
    let is_partial = !log_str.ends_with('\n');
    let message = log_str.trim_end_matches(['\r', '\n']).to_owned();
    Some(ParsedRawLine {
        ts_ns,
        stream,
        is_partial,
        message,
    })
}

/// Parses an RFC 3339 timestamp with optional fractional nanoseconds into Unix ns.
#[must_use]
pub fn parse_rfc3339_ns(s: &str) -> Option<i64> {
    // Minimal zero-dep RFC 3339 parser: YYYY-MM-DD[T| ]HH:MM:SS[.frac](Z|+HH:MM|-HH:MM)
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if !matches!(b.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    if b.get(13) != Some(&b':') || b.get(16) != Some(&b':') {
        return None;
    }
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut pos = 19;
    let mut nanos: i64 = 0;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac = s.get(start..pos)?;
        let mut mul = 100_000_000_i64;
        for ch in frac.bytes().take(9) {
            nanos += i64::from(ch - b'0') * mul;
            mul /= 10;
        }
    }
    let tz_offset_secs: i64 = match b.get(pos) {
        Some(b'Z' | b'z') => 0,
        Some(&sign @ (b'+' | b'-')) => {
            let tz_h: i64 = s.get(pos + 1..pos + 3)?.parse().ok()?;
            let colon_off = usize::from(b.get(pos + 3) == Some(&b':'));
            let tz_m: i64 = s
                .get(pos + 3 + colon_off..pos + 5 + colon_off)?
                .parse()
                .ok()?;
            let off = tz_h * 3600 + tz_m * 60;
            if sign == b'+' { off } else { -off }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .saturating_mul(86_400)
        .saturating_add(hour * 3600 + min * 60 + sec)
        .saturating_sub(tz_offset_secs);
    Some(
        total_secs
            .saturating_mul(1_000_000_000)
            .saturating_add(nanos),
    )
}

const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Checks whether a line looks like a continuation of a Java, Python, Go, or Rust stack trace.
#[must_use]
pub fn is_stack_continuation(line: &str) -> bool {
    // Java: "\tat ...", "Caused by: ...", "    ... 12 more"
    if line.starts_with("\tat ")
        || line.starts_with("    at ")
        || line.starts_with("Caused by:")
        || (line.trim_start().starts_with("... ") && line.trim_end().ends_with(" more"))
    {
        return true;
    }
    // Python: "  File \"...", "    <code line>" inside traceback
    if line.starts_with("  File \"") {
        return true;
    }
    // Go: "\t/path/file.go:123", "goroutine N [...]"
    if line.starts_with('\t') && line.contains(".go:") {
        return true;
    }
    // Rust: "stack backtrace:", "   0: 0x...", "             at /..."
    if line.starts_with("stack backtrace:")
        || line.starts_with("             at ")
        || (line.starts_with("   ")
            && line
                .trim_start()
                .split_once(": ")
                .is_some_and(|(num, _)| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())))
    {
        return true;
    }
    false
}

/// Stateful multi-line stack-trace joiner (Java/Python/Go/Rust + optional regex).
#[derive(Debug)]
pub struct MultilineJoiner {
    start_regex: Option<Regex>,
    pending_ts_ns: i64,
    pending_stream: &'static str,
    pending_buf: String,
    last_append_ns: i64,
}

impl Default for MultilineJoiner {
    fn default() -> Self {
        Self::new(None)
    }
}

impl MultilineJoiner {
    #[must_use]
    pub const fn new(start_regex: Option<Regex>) -> Self {
        Self {
            start_regex,
            pending_ts_ns: 0,
            pending_stream: "stdout",
            pending_buf: String::new(),
            last_append_ns: 0,
        }
    }

    /// Feeds one complete line (after partial-line rejoining). Returns any
    /// flushed record ready to emit.
    pub fn push(
        &mut self,
        ts_ns: i64,
        stream: &'static str,
        line: &str,
        now_ns: i64,
    ) -> Option<(i64, &'static str, String)> {
        let is_cont = if self.pending_buf.is_empty() {
            false
        } else if let Some(re) = &self.start_regex {
            !re.is_match(line)
        } else {
            is_stack_continuation(line)
        };

        if is_cont && self.pending_buf.len() + 1 + line.len() <= MAX_LOG_BODY_BYTES {
            self.pending_buf.push('\n');
            self.pending_buf.push_str(line);
            self.last_append_ns = now_ns;
            return None;
        }

        let flushed = if self.pending_buf.is_empty() {
            None
        } else {
            Some((
                self.pending_ts_ns,
                self.pending_stream,
                std::mem::take(&mut self.pending_buf),
            ))
        };

        self.pending_ts_ns = ts_ns;
        self.pending_stream = stream;
        self.pending_buf.push_str(line);
        self.last_append_ns = now_ns;
        flushed
    }

    /// Flushes the buffered multi-line record if it has been idle for `>= 200 ms`
    /// (or unconditionally when `force` is true).
    pub fn flush_idle(&mut self, now_ns: i64, force: bool) -> Option<(i64, &'static str, String)> {
        if self.pending_buf.is_empty() {
            return None;
        }
        if force || now_ns.saturating_sub(self.last_append_ns) >= MULTILINE_IDLE_NS {
            Some((
                self.pending_ts_ns,
                self.pending_stream,
                std::mem::take(&mut self.pending_buf),
            ))
        } else {
            None
        }
    }
}

/// Converts a finalized log line into a `RawLog`, extracting JSON object fields
/// (`level`, `msg`, `trace_id`, `span_id`, `ts`, and top-level `attrs`) when present.
#[must_use]
pub fn line_to_raw_log(
    ts_ns: i64,
    stream: &'static str,
    line: String,
    base_sender: &RawSenderContext,
) -> RawLog {
    let mut attrs = BTreeMap::new();
    attrs.insert("log.iostream".to_owned(), stream.to_owned());
    let mut severity = if stream == "stderr" { 17_u8 } else { 9_u8 };
    let mut severity_text = if stream == "stderr" { "ERROR" } else { "INFO" }.to_owned();
    let mut body = line;
    let mut trace_id = [0_u8; 16];
    let mut span_id = 0_u64;
    let mut effective_ts = ts_ns;

    let trimmed = body.trim();
    if trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
    {
        if let Some(msg) = map
            .get("msg")
            .or_else(|| map.get("message"))
            .and_then(serde_json::Value::as_str)
        {
            msg.clone_into(&mut body);
        }
        if let Some((num, txt)) = map
            .get("level")
            .or_else(|| map.get("severity"))
            .and_then(parse_level_value)
        {
            severity = num;
            txt.clone_into(&mut severity_text);
        }
        if let Some(tid) = map
            .get("trace_id")
            .or_else(|| map.get("traceId"))
            .and_then(serde_json::Value::as_str)
            .and_then(parse_hex_16)
        {
            trace_id = tid;
        }
        if let Some(sid) = map
            .get("span_id")
            .or_else(|| map.get("spanId"))
            .and_then(serde_json::Value::as_str)
            .and_then(parse_hex_u64)
        {
            span_id = sid;
        }
        if let Some(ts_val) = map
            .get("ts")
            .or_else(|| map.get("time"))
            .or_else(|| map.get("timestamp"))
            && let Some(parsed_ts) = parse_json_timestamp_ns(ts_val)
        {
            effective_ts = parsed_ts;
        }
        for (k, v) in map {
            if matches!(
                k.as_str(),
                "msg"
                    | "message"
                    | "level"
                    | "severity"
                    | "trace_id"
                    | "traceId"
                    | "span_id"
                    | "spanId"
                    | "ts"
                    | "time"
                    | "timestamp"
            ) {
                continue;
            }
            let rendered = match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            };
            attrs.insert(k, rendered);
        }
    }

    let now = unix_now_ns();
    RawLog {
        ts_ns: if effective_ts == 0 { now } else { effective_ts },
        observed_ts_ns: now,
        trace_id,
        span_id,
        severity,
        severity_text,
        event: String::new(),
        body,
        scope: "log_file".to_owned(),
        attrs,
        sender: base_sender.clone(),
    }
}

/// Parses a JSON log timestamp (`ts`, `time`, `timestamp`) into Unix nanoseconds.
/// Accepts RFC 3339 strings and numeric Unix epochs in s, ms, µs, or ns (int or float).
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn parse_json_timestamp_ns(val: &serde_json::Value) -> Option<i64> {
    const MIN_S: i64 = 100_000_000; // 1973-03-03 (avoids mistaking durations for 1970 epochs)
    const MAX_S: i64 = 100_000_000_000;
    const MAX_MS: i64 = 100_000_000_000_000;
    const MAX_US: i64 = 100_000_000_000_000_000;

    if let Some(s) = val.as_str() {
        return parse_rfc3339_ns(s);
    }
    if let Some(n) = val.as_i64() {
        return match n {
            ..MIN_S => None,
            MIN_S..MAX_S => n.checked_mul(1_000_000_000),
            MAX_S..MAX_MS => n.checked_mul(1_000_000),
            MAX_MS..MAX_US => n.checked_mul(1_000),
            MAX_US.. => Some(n),
        };
    }
    let f = val.as_f64()?;
    if !f.is_finite() || f < (MIN_S as f64) || f >= (i64::MAX as f64) {
        return None;
    }
    let whole = f.trunc() as i64;
    let frac = f - f.trunc();
    if f < (MAX_S as f64) {
        whole
            .checked_mul(1_000_000_000)?
            .checked_add((frac * 1_000_000_000.0).round() as i64)
    } else if f < (MAX_MS as f64) {
        whole
            .checked_mul(1_000_000)?
            .checked_add((frac * 1_000_000.0).round() as i64)
    } else if f < (MAX_US as f64) {
        whole
            .checked_mul(1_000)?
            .checked_add((frac * 1_000.0).round() as i64)
    } else {
        Some(f.round() as i64)
    }
}

fn parse_level_value(val: &serde_json::Value) -> Option<(u8, &'static str)> {
    if let Some(s) = val.as_str() {
        return Some(parse_level_str(s));
    }
    val.as_i64().and_then(parse_pino_level)
}

const fn parse_pino_level(level: i64) -> Option<(u8, &'static str)> {
    match level {
        10..=19 => Some((1, "TRACE")),
        20..=29 => Some((5, "DEBUG")),
        30..=39 => Some((9, "INFO")),
        40..=49 => Some((13, "WARN")),
        50..=59 => Some((17, "ERROR")),
        60.. => Some((21, "FATAL")),
        _ => None,
    }
}

fn parse_level_str(lvl: &str) -> (u8, &'static str) {
    match lvl.trim().to_ascii_lowercase().as_str() {
        "trace" | "trc" => (1, "TRACE"),
        "debug" | "dbg" => (5, "DEBUG"),
        "warn" | "warning" | "wrn" => (13, "WARN"),
        "error" | "err" => (17, "ERROR"),
        "fatal" | "crit" | "critical" | "panic" | "dpanic" => (21, "FATAL"),
        _ => (9, "INFO"),
    }
}

// ---------------------------------------------------------------------------
// File identity, checkpoints, and abstract FS for rotation torture testing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileCheckpoint {
    pub fingerprint: [u8; 32],
    pub dev: u64,
    pub ino: u64,
    pub offset: u64,
}

/// Abstract open file handle for the tailer state machine (real `File` or simulated).
#[allow(clippy::len_without_is_empty)]
pub trait TailHandle: Send {
    fn file_id(&self) -> io::Result<FileId>;
    fn len(&self) -> io::Result<u64>;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// Abstract filesystem for confined `openat(..., O_NOFOLLOW)` opening and statting.
pub trait TailFs: Send {
    type Handle: TailHandle;
    fn stat_path(&self, path: &Path) -> io::Result<FileId>;
    fn open_confined(&self, path: &Path) -> io::Result<Self::Handle>;
}

/// Real Linux filesystem implementation using safe `nix::fcntl::openat(..., O_NOFOLLOW)`.
#[derive(Debug, Default)]
pub struct RealTailFs;

pub struct RealTailHandle {
    file: File,
    id: FileId,
}

impl TailHandle for RealTailHandle {
    fn file_id(&self) -> io::Result<FileId> {
        Ok(self.id)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read(buf)
    }
}

/// Opens `path` component-by-component with `openat(..., O_NOFOLLOW)` so a
/// symlink swap inside `/var/log/pods` cannot escape confinement (zero `unsafe`).
pub fn open_confined_nofollow(path: &Path) -> io::Result<File> {
    let mut comps = path.components().peekable();
    let mut dir: File = if matches!(comps.peek(), Some(Component::RootDir)) {
        comps.next();
        File::open("/")?
    } else {
        File::open(".")?
    };

    while let Some(comp) = comps.next() {
        let Component::Normal(name) = comp else {
            continue;
        };
        let is_last = comps.peek().is_none();
        let flags = if is_last {
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK
        } else {
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
        };
        let fd = openat(dir.as_fd(), name, flags, Mode::empty()).map_err(io::Error::from)?;
        dir = File::from(fd);
    }
    if !dir.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular log file"));
    }
    Ok(dir)
}

impl TailFs for RealTailFs {
    type Handle = RealTailHandle;

    fn stat_path(&self, path: &Path) -> io::Result<FileId> {
        let meta = fs::symlink_metadata(path)?;
        Ok(FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn open_confined(&self, path: &Path) -> io::Result<Self::Handle> {
        let file = open_confined_nofollow(path)?;
        let meta = file.metadata()?;
        Ok(RealTailHandle {
            file,
            id: FileId {
                dev: meta.dev(),
                ino: meta.ino(),
            },
        })
    }
}

fn fingerprint_handle<H: TailHandle>(h: &mut H) -> io::Result<([u8; 32], usize)> {
    let mut head = [0_u8; FINGERPRINT_BYTES];
    let n = h.read_at(0, &mut head)?;
    let d = digest(&SHA256, &head[..n]);
    let mut out = [0_u8; 32];
    out.copy_from_slice(d.as_ref());
    Ok((out, n))
}

fn prefix_matches<H: TailHandle>(h: &mut H, expected: [u8; 32], expected_len: usize) -> bool {
    if expected_len == 0 {
        return true;
    }
    let mut head = vec![0_u8; expected_len];
    let Ok(n) = h.read_at(0, &mut head) else {
        return true;
    };
    if n < expected_len {
        return false;
    }
    digest(&SHA256, &head[..expected_len]).as_ref() == expected
}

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
        let Ok(bytes) = fs::read(path) else {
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
            fs::create_dir_all(parent)?;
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
        fs::rename(&tmp, path)?;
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
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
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
                let Ok(entries) = fs::read_dir(parent) else {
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
    paths.retain(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()));
    paths
}

pub(super) fn run(
    src: &super::Source,
    mut cfg: super::LogSourceConfig,
    checkpoint: &Path,
) -> anyhow::Result<()> {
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
            .retain(|p, tf| p.exists() || !tf.multiline.pending_buf.is_empty());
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn parses_pod_path_cri_docker_json_and_multiline_stack_traces() {
        let pod = parse_pod_log_path(Path::new(
            "/var/log/pods/shop_checkout-7f9b_uid123/checkout/0.log",
        ))
        .unwrap();
        assert_eq!(pod.namespace, "shop");
        assert_eq!(pod.pod, "checkout-7f9b");
        assert_eq!(pod.uid, "uid123");
        assert_eq!(pod.container, "checkout");

        let cri = parse_cri_line("2026-12-11T10:00:00.123456789Z stderr F boom!").unwrap();
        assert_eq!(cri.stream, "stderr");
        assert!(!cri.is_partial);
        assert_eq!(cri.message, "boom!");
        assert!(cri.ts_ns > 1_700_000_000_000_000_000);

        let dj = parse_docker_json_line(
            r#"{"log":"{\"level\":\"error\",\"msg\":\"db failed\",\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\",\"user\":\"u1\"}\n","stream":"stdout","time":"2026-12-11T10:00:00Z"}"#,
        )
        .unwrap();
        assert!(!dj.is_partial);
        let raw = line_to_raw_log(
            dj.ts_ns,
            dj.stream,
            dj.message,
            &RawSenderContext::default(),
        );
        assert_eq!(raw.severity, 17);
        assert_eq!(raw.body, "db failed");
        assert_eq!(raw.attrs.get("user").map(String::as_str), Some("u1"));
        assert_ne!(raw.trace_id, [0; 16]);

        // Multi-line Java stack trace joins cleanly
        let mut ml = MultilineJoiner::default();
        assert!(
            ml.push(100, "stderr", "java.lang.NullPointerException: bad", 100)
                .is_none()
        );
        assert!(
            ml.push(101, "stderr", "\tat com.shop.Order.pay(Order.java:42)", 101)
                .is_none()
        );
        assert!(
            ml.push(102, "stderr", "Caused by: java.io.IOException", 102)
                .is_none()
        );
        let flushed = ml.push(103, "stderr", "INFO next request", 103).unwrap();
        assert!(flushed.2.contains("NullPointerException"));
        assert!(flushed.2.contains("Order.java:42"));
        assert!(flushed.2.contains("Caused by:"));
    }

    // --- Simulated-filesystem rotation, rename, truncation & restart torture test ---

    #[derive(Default)]
    struct SimFsState {
        next_ino: u64,
        paths: BTreeMap<PathBuf, u64>,
        inodes: BTreeMap<u64, Arc<Mutex<Vec<u8>>>>,
    }

    #[derive(Clone, Default)]
    struct SimFs(Arc<Mutex<SimFsState>>);

    struct SimHandle {
        ino: u64,
        data: Arc<Mutex<Vec<u8>>>,
    }

    impl TailHandle for SimHandle {
        fn file_id(&self) -> io::Result<FileId> {
            Ok(FileId {
                dev: 1,
                ino: self.ino,
            })
        }

        fn len(&self) -> io::Result<u64> {
            Ok(self.data.lock().unwrap().len() as u64)
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.data.lock().unwrap();
            let off = usize::try_from(offset).unwrap_or(usize::MAX);
            if off >= data.len() {
                drop(data);
                return Ok(0);
            }
            let n = buf.len().min(data.len() - off);
            buf[..n].copy_from_slice(&data[off..off + n]);
            drop(data);
            Ok(n)
        }
    }

    impl TailFs for SimFs {
        type Handle = SimHandle;

        fn stat_path(&self, path: &Path) -> io::Result<FileId> {
            let st = self.0.lock().unwrap();
            let ino = *st
                .paths
                .get(path)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            drop(st);
            Ok(FileId { dev: 1, ino })
        }

        fn open_confined(&self, path: &Path) -> io::Result<Self::Handle> {
            let st = self.0.lock().unwrap();
            let ino = *st
                .paths
                .get(path)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            let data = Arc::clone(st.inodes.get(&ino).unwrap());
            drop(st);
            Ok(SimHandle { ino, data })
        }
    }

    impl SimFs {
        fn create(&self, path: &Path) {
            let mut st = self.0.lock().unwrap();
            st.next_ino += 1;
            let ino = st.next_ino;
            st.inodes.insert(ino, Arc::new(Mutex::new(Vec::new())));
            st.paths.insert(path.to_path_buf(), ino);
        }

        fn append(&self, path: &Path, bytes: &[u8]) {
            let data = {
                let st = self.0.lock().unwrap();
                let ino = *st.paths.get(path).unwrap();
                Arc::clone(st.inodes.get(&ino).unwrap())
            };
            data.lock().unwrap().extend_from_slice(bytes);
        }

        fn rotate_rename(&self, path: &Path, old_tail_extra: &[u8]) {
            // Write final bytes to old inode AFTER rename (race!) and create fresh inode at path.
            let old_data = {
                let mut st = self.0.lock().unwrap();
                let old_ino = *st.paths.get(path).unwrap();
                let old_data = Arc::clone(st.inodes.get(&old_ino).unwrap());
                st.next_ino += 1;
                let new_ino = st.next_ino;
                st.inodes.insert(new_ino, Arc::new(Mutex::new(Vec::new())));
                st.paths.insert(path.to_path_buf(), new_ino);
                old_data
            };
            old_data.lock().unwrap().extend_from_slice(old_tail_extra);
        }

        fn truncate(&self, path: &Path) {
            let data = {
                let st = self.0.lock().unwrap();
                let ino = *st.paths.get(path).unwrap();
                Arc::clone(st.inodes.get(&ino).unwrap())
            };
            data.lock().unwrap().clear();
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn rotation_rename_truncation_partial_and_restart_torture_loses_and_duplicates_zero_lines() {
        let scratch = crate::scratch::Scratch::new();
        let ckpt_path = scratch.path().join("log_offsets.bin");
        let sim = SimFs::default();
        let log_path = PathBuf::from("/var/log/pods/prod_api-0_u1/api/0.log");
        sim.create(&log_path);

        let mut tailer = LogTailer::new(sim.clone(), None);
        tailer
            .watch_path(
                log_path.clone(),
                LogFormat::Cri,
                RawSenderContext::default(),
            )
            .unwrap();

        let mut expected = Vec::new();
        let mut observed = Vec::new();
        let mut seq = 0_u64;
        let mut now_ns = 1_700_000_000_000_000_000_i64;
        // Deterministic LCG PRNG for reproducible torture sequence
        let mut rng = 0x5eed_cafe_1234_5678_u64;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            rng
        };

        for step in 0..200_u64 {
            now_ns += 500_000_000;
            let op = next_u64() % 10;
            if op < 5 {
                // Normal write of 1..=4 complete CRI lines
                let n = (next_u64() % 4) + 1;
                for _ in 0..n {
                    seq += 1;
                    let msg = format!("line-{seq:05}");
                    expected.push(msg.clone());
                    let cri = format!("2026-12-11T10:00:00.000000001Z stdout F {msg}\n");
                    sim.append(&log_path, cri.as_bytes());
                }
            } else if op == 5 {
                // Partial CRI line split RIGHT ACROSS a log rotation!
                seq += 1;
                let msg = format!("split-across-rotation-{seq:05}");
                expected.push(msg.clone());
                let (part1, part2) = msg.split_at(10);
                let p1 = format!("2026-12-11T10:00:00.000000001Z stdout P {part1}\n");
                let p2 = format!("2026-12-11T10:00:00.000000002Z stdout F {part2}\n");
                sim.rotate_rename(&log_path, p1.as_bytes());
                sim.append(&log_path, p2.as_bytes());
            } else if op == 6 {
                // Rename rotation with trailing line written to old inode after rename
                seq += 1;
                let old_last = format!("old-inode-last-{seq:05}");
                expected.push(old_last.clone());
                let extra = format!("2026-12-11T10:00:00.000000001Z stdout F {old_last}\n");
                sim.rotate_rename(&log_path, extra.as_bytes());
                seq += 1;
                let new_first = format!("new-inode-first-{seq:05}");
                expected.push(new_first.clone());
                let nf = format!("2026-12-11T10:00:00.000000002Z stdout F {new_first}\n");
                sim.append(&log_path, nf.as_bytes());
            } else if op == 7 {
                // Poll first (drain current), then copytruncate + write fresh line
                for ev in tailer.poll_all(now_ns, true) {
                    if let TelemetryEvent::Log(l) = ev {
                        observed.push(l.body);
                    }
                }
                sim.truncate(&log_path);
                seq += 1;
                let after_trunc = format!("after-trunc-{seq:05}");
                expected.push(after_trunc.clone());
                let line = format!("2026-12-11T10:00:00.000000001Z stdout F {after_trunc}\n");
                sim.append(&log_path, line.as_bytes());
            } else {
                // Simulate full agent restart: poll -> save checkpoint -> drop -> reload!
                for ev in tailer.poll_all(now_ns, true) {
                    if let TelemetryEvent::Log(l) = ev {
                        observed.push(l.body);
                    }
                }
                tailer.save_checkpoints(&ckpt_path).unwrap();
                let mut restarted = LogTailer::new(sim.clone(), None);
                restarted.load_checkpoints(&ckpt_path).unwrap();
                restarted
                    .watch_path(
                        log_path.clone(),
                        LogFormat::Cri,
                        RawSenderContext::default(),
                    )
                    .unwrap();
                tailer = restarted;
                if step % 3 == 0 {
                    seq += 1;
                    let after_rs = format!("after-restart-{seq:05}");
                    expected.push(after_rs.clone());
                    let line = format!("2026-12-11T10:00:00.000000001Z stdout F {after_rs}\n");
                    sim.append(&log_path, line.as_bytes());
                }
            }

            for ev in tailer.poll_all(now_ns, false) {
                if let TelemetryEvent::Log(l) = ev {
                    observed.push(l.body);
                }
            }
        }
        // Final forced flush
        for ev in tailer.poll_all(now_ns + MULTILINE_IDLE_NS, true) {
            if let TelemetryEvent::Log(l) = ev {
                observed.push(l.body);
            }
        }

        assert_eq!(
            observed, expected,
            "torture test must lose zero lines and duplicate zero lines in exact order"
        );
    }
}

#[cfg(test)]
#[path = "logs_tail_tests.rs"]
mod timestamp_tests;
