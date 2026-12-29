//! CRI, Docker `json-file`, RFC 3339, JSON-log, and multi-line stack-trace parsing.

use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

use microscope_data::object::MAX_LOG_BODY_BYTES;
use regex::Regex;

pub use crate::logs_parse::is_stack_continuation;
use crate::{
    logs_parse::{
        continues_go_panic, is_python_exception_line, is_python_traceback_chain,
        is_python_traceback_header, is_rust_panic_header, parse_level_value, parse_text_level,
        strip_ansi_prefix,
    },
    normalizer::{RawLog, RawSenderContext, unix_now_ns},
    otlp_json::{parse_hex_16, parse_hex_u64},
};

/// Multi-line idle flush threshold (200 ms in nanoseconds).
pub const MULTILINE_IDLE_NS: i64 = 200_000_000;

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

/// Stateful multi-line stack-trace joiner (Java/Python/Go/Rust + optional regex).
#[derive(Debug)]
pub struct MultilineJoiner {
    start_regex: Option<Regex>,
    pending_ts_ns: i64,
    pending_stream: &'static str,
    pending_buf: String,
    last_append_ns: i64,
    in_python_tb: bool,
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
            in_python_tb: false,
        }
    }

    /// Returns true if a log record is currently buffered waiting for possible
    /// continuation lines.
    #[must_use]
    pub const fn has_pending(&self) -> bool {
        !self.pending_buf.is_empty()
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
        let mut next_in_python_tb = self.in_python_tb;
        let is_cont = if self.pending_buf.is_empty() {
            false
        } else if let Some(re) = &self.start_regex {
            !re.is_match(line)
        } else if self.in_python_tb {
            if line.starts_with("  ") || line.starts_with('\t') || is_python_traceback_header(line)
            {
                true
            } else if is_python_exception_line(line) {
                next_in_python_tb = false;
                true
            } else {
                false
            }
        } else if is_python_traceback_chain(line) {
            next_in_python_tb = true;
            true
        } else if is_python_traceback_header(line) {
            if parse_text_level(&self.pending_buf).is_some_and(|(sev, _)| sev >= 13) {
                next_in_python_tb = true;
                true
            } else {
                false
            }
        } else {
            let message_follows =
                is_rust_panic_header(&self.pending_buf) && !self.pending_buf.contains('\n');
            message_follows
                || is_stack_continuation(line)
                || continues_go_panic(&self.pending_buf, line)
        };

        if is_cont && self.pending_buf.len() + 1 + line.len() <= MAX_LOG_BODY_BYTES {
            self.pending_buf.push('\n');
            self.pending_buf.push_str(line);
            self.last_append_ns = now_ns;
            self.in_python_tb = next_in_python_tb;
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
        self.in_python_tb = is_python_traceback_header(line);
        flushed
    }

    /// Flushes the buffered multi-line record if it has been idle for `>= 200 ms`
    /// (or unconditionally when `force` is true).
    pub fn flush_idle(&mut self, now_ns: i64, force: bool) -> Option<(i64, &'static str, String)> {
        if self.pending_buf.is_empty() {
            return None;
        }
        if force || now_ns.saturating_sub(self.last_append_ns) >= MULTILINE_IDLE_NS {
            self.in_python_tb = false;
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

struct ParsedLogFields {
    body: String,
    severity: u8,
    severity_text: String,
    trace_id: [u8; 16],
    span_id: u64,
    effective_ts: i64,
    attrs: BTreeMap<String, String>,
}

fn extract_json_log_fields(
    map: serde_json::Map<String, serde_json::Value>,
    fields: &mut ParsedLogFields,
) {
    if let Some(msg) = map
        .get("msg")
        .or_else(|| map.get("message"))
        .or_else(|| map.get("record").and_then(|r| r.get("message")))
        .and_then(serde_json::Value::as_str)
    {
        msg.clone_into(&mut fields.body);
    }
    let nested_level = map
        .get("record")
        .and_then(|r| r.get("level"))
        .and_then(|l| l.get("name").or(Some(l)));
    if let Some((num, txt)) = map
        .get("level")
        .or_else(|| map.get("severity"))
        .or_else(|| map.get("levelname"))
        .or(nested_level)
        .and_then(parse_level_value)
    {
        fields.severity = num;
        txt.clone_into(&mut fields.severity_text);
    }
    if let Some(tid) = map
        .get("trace_id")
        .or_else(|| map.get("traceId"))
        .and_then(serde_json::Value::as_str)
        .and_then(parse_hex_16)
    {
        fields.trace_id = tid;
    }
    if let Some(sid) = map
        .get("span_id")
        .or_else(|| map.get("spanId"))
        .and_then(serde_json::Value::as_str)
        .and_then(parse_hex_u64)
    {
        fields.span_id = sid;
    }
    if let Some(ts_val) = map
        .get("ts")
        .or_else(|| map.get("time"))
        .or_else(|| map.get("timestamp"))
        && let Some(parsed_ts) = parse_json_timestamp_ns(ts_val)
    {
        fields.effective_ts = parsed_ts;
    }
    for (k, v) in map {
        if matches!(
            k.as_str(),
            "msg"
                | "message"
                | "level"
                | "severity"
                | "levelname"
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
        fields.attrs.insert(k, rendered);
    }
}

/// Converts a finalized log line into a `RawLog`.
///
/// Extracts structured JSON fields (`level`, `levelname`, `record.level.name`,
/// `msg`, `message`, `trace_id`, `span_id`, `ts`, and top-level `attrs`) or a
/// leading plain-text level when present.
#[must_use]
pub fn line_to_raw_log(
    ts_ns: i64,
    stream: &'static str,
    line: String,
    base_sender: &RawSenderContext,
) -> RawLog {
    let mut attrs = BTreeMap::new();
    attrs.insert("log.iostream".to_owned(), stream.to_owned());
    let mut fields = ParsedLogFields {
        body: line,
        severity: 0,
        severity_text: String::new(),
        trace_id: [0_u8; 16],
        span_id: 0,
        effective_ts: ts_ns,
        attrs,
    };

    let trimmed = fields.body.trim();
    if trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
    {
        extract_json_log_fields(map, &mut fields);
    } else if let Some((num, txt)) = parse_text_level(&fields.body) {
        fields.severity = num;
        txt.clone_into(&mut fields.severity_text);
    }

    // Colours are for the terminal. Between two words they break a search.
    if fields.body.contains('\x1b') {
        fields.body = strip_ansi_prefix(&fields.body, usize::MAX);
    }

    let now = unix_now_ns();
    RawLog {
        ts_ns: if fields.effective_ts == 0 {
            now
        } else {
            fields.effective_ts
        },
        observed_ts_ns: now,
        trace_id: fields.trace_id,
        span_id: fields.span_id,
        severity: fields.severity,
        severity_text: fields.severity_text,
        event: String::new(),
        body: fields.body,
        scope: "log_file".to_owned(),
        attrs: fields.attrs,
        sender: base_sender.clone(),
    }
}

/// Parses a JSON log timestamp (`ts`, `time`, `timestamp`) into Unix nanoseconds.
/// Accepts RFC 3339 strings and numeric Unix epochs in s, ms, µs, or ns (int or float).
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "JSON floating-point Unix timestamps are bounded to finite epoch range before scaling to i64 ns"
)]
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
