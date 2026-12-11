//! Columnar wire format (`USCOPEOB v2` sections `40..=64`) for logs, traces, and metrics.
//!
//! Includes deterministic SHA-256 series hashing, per-record truncation enforcement,
//! and multi-signal `USCOPEOB v2` post assembly.

#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;

use foldhash::HashMap;
use serde::{Deserialize, Serialize};

use super::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionReader, SectionWriter, WHOLE_SECTION_GROUP,
    zigzag_decode, zigzag_encode,
};
use super::tables::{SanitizerCountRow, TABLE_VERSION};
use super::{
    DEFAULT_ZSTD_LEVEL, EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, MAX_TOTAL_ROWS, ObjectError,
    ObjectKind, ObjectLevel, ObjectWriter, PartKind, PartSpecRef, RawSection, SectionKind, Signal,
    TimeUnit,
};

/// Per-record hard limits enforced before wire encoding.
pub const MAX_LOG_BODY_BYTES: usize = 64 * 1024;
pub const MAX_ATTR_VALUE_BYTES: usize = 4 * 1024;
pub const MAX_ATTRS_PER_RECORD: usize = 128;
pub const MAX_POST_BYTES: usize = 8 * 1024 * 1024;

/// Counts of hard-limit truncations applied while preparing a chunk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationCounts {
    pub log_bodies: u64,
    pub attr_values: u64,
    pub attr_entries: u64,
}

impl TruncationCounts {
    pub const fn merge(&mut self, other: Self) {
        self.log_bodies = self.log_bodies.saturating_add(other.log_bodies);
        self.attr_values = self.attr_values.saturating_add(other.attr_values);
        self.attr_entries = self.attr_entries.saturating_add(other.attr_entries);
    }

    #[must_use]
    pub const fn total(self) -> u64 {
        self.log_bodies
            .saturating_add(self.attr_values)
            .saturating_add(self.attr_entries)
    }
}

/// Chunk metadata carried in `LogChunkMeta` (43), `SpanChunkMeta` (55), and `MetricChunkMeta` (64).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryMeta {
    pub agent: u64,
    pub number: u64,
    pub start_ns: i64,
    pub end_ns: i64,
    pub policy: u64,
    pub rules: String,
    pub sanitizer_counts: Vec<SanitizerCountRow>,
}

/// One structured log line or lifecycle/kernel/Kubernetes event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    pub ts_ns: i64,
    pub observed_ts_ns: i64,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub pid: u32,
    pub tid: u32,
    pub severity: u8,
    pub severity_text: String,
    pub event: String,
    pub body: String,
    pub service: String,
    pub env: String,
    pub version: String,
    pub process: String,
    pub container: String,
    pub namespace: String,
    pub scope: String,
    pub resource: BTreeMap<String, String>,
    pub attrs: BTreeMap<String, String>,
}

/// One chunk of logs encoded as sections `40..=43`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsChunk {
    pub meta: TelemetryMeta,
    pub records: Vec<LogRecord>,
}

impl LogsChunk {
    pub fn enforce_limits(&mut self) -> TruncationCounts {
        let mut counts = TruncationCounts::default();
        for rec in &mut self.records {
            if truncate_utf8_in_place(&mut rec.body, MAX_LOG_BODY_BYTES) {
                counts.log_bodies += 1;
            }
            enforce_map_limits(&mut rec.resource, &mut counts);
            enforce_map_limits(&mut rec.attrs, &mut counts);
        }
        counts
    }
}

/// Event attached to a trace span.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanEventRecord {
    pub ts_ns: i64,
    pub name: String,
    pub attrs: BTreeMap<String, String>,
}

/// Link attached to a trace span.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanLinkRecord {
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub attrs: BTreeMap<String, String>,
}

/// One distributed trace span.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub ts_ns: i64,
    pub duration_ns: u64,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub parent_span_id: u64,
    pub pid: u32,
    pub tid: u32,
    pub name: String,
    pub kind: u8,
    pub status: u8,
    pub status_message: String,
    pub service: String,
    pub env: String,
    pub version: String,
    pub process: String,
    pub container: String,
    pub namespace: String,
    pub scope: String,
    pub resource: BTreeMap<String, String>,
    pub attrs: BTreeMap<String, String>,
    pub events: Vec<SpanEventRecord>,
    pub links: Vec<SpanLinkRecord>,
}

/// One chunk of trace spans encoded as sections `50..=55`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TracesChunk {
    pub meta: TelemetryMeta,
    pub spans: Vec<SpanRecord>,
}

impl TracesChunk {
    pub fn enforce_limits(&mut self) -> TruncationCounts {
        let mut counts = TruncationCounts::default();
        for sp in &mut self.spans {
            if truncate_utf8_in_place(&mut sp.status_message, MAX_ATTR_VALUE_BYTES) {
                counts.attr_values += 1;
            }
            enforce_map_limits(&mut sp.resource, &mut counts);
            enforce_map_limits(&mut sp.attrs, &mut counts);
            for ev in &mut sp.events {
                enforce_map_limits(&mut ev.attrs, &mut counts);
            }
            for lk in &mut sp.links {
                enforce_map_limits(&mut lk.attrs, &mut counts);
            }
        }
        counts
    }
}

/// Metric series descriptor emitted once per chunk in `MetricSeries` (61).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricSeriesRecord {
    pub series: u64,
    pub metric: String,
    pub service: String,
    pub env: String,
    pub version: String,
    pub process: String,
    pub container: String,
    pub namespace: String,
    /// `"counter"`, `"gauge"`, or `"histogram"`.
    pub kind: String,
    pub unit: String,
    /// `0 = unspecified`, `1 = delta`, `2 = cumulative`.
    pub temporality: u8,
    pub monotonic: bool,
    pub bounds: Vec<f64>,
    pub resource: BTreeMap<String, String>,
    pub attrs: BTreeMap<String, String>,
}

/// One counter or gauge sample in `MetricPoints` (62).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricPointRecord {
    pub series: u64,
    pub metric: String,
    pub ts_ms: i64,
    pub value: f64,
    pub increase: f64,
}

/// One explicit or exponential histogram sample in `MetricHistograms` (63).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricHistogramRecord {
    pub series: u64,
    pub metric: String,
    pub ts_ms: i64,
    pub count_increase: u64,
    pub sum_increase: f64,
    /// `i8::MIN` (`-128`) signals explicit bucket boundaries in `bounds`.
    pub scale: i8,
    pub bounds: Vec<f64>,
    pub counts_increase: Vec<u64>,
    pub zero_count_increase: u64,
    pub positive_offset: i32,
    pub negative_offset: i32,
    pub negative_counts_increase: Vec<u64>,
}

/// One chunk of metrics encoded as sections `60..=64`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsChunk {
    pub meta: TelemetryMeta,
    pub series: Vec<MetricSeriesRecord>,
    pub points: Vec<MetricPointRecord>,
    pub histograms: Vec<MetricHistogramRecord>,
}

impl MetricsChunk {
    pub fn enforce_limits(&mut self) -> TruncationCounts {
        let mut counts = TruncationCounts::default();
        for s in &mut self.series {
            enforce_map_limits(&mut s.resource, &mut counts);
            enforce_map_limits(&mut s.attrs, &mut counts);
        }
        counts
    }
}

/// Computes the canonical `ms.metric_series.series` `UInt64` identifier.
///
/// Uses the first 8 bytes (little-endian, min 1) of SHA-256 over
/// `(metric, service, env, version, machine, proc, kind, bounds, sorted resource, sorted attrs)`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn compute_series_hash(
    metric: &str,
    service: &str,
    env: &str,
    version: &str,
    machine: u64,
    proc_id: u64,
    kind: &str,
    bounds: &[f64],
    resource: &BTreeMap<String, String>,
    attrs: &BTreeMap<String, String>,
) -> u64 {
    let mut h = Sha256Hasher::new();
    h.update_str(metric);
    h.update_str(service);
    h.update_str(env);
    h.update_str(version);
    h.update(&machine.to_le_bytes());
    h.update(&proc_id.to_le_bytes());
    h.update_str(kind);
    h.update(&(bounds.len() as u64).to_le_bytes());
    for &b in bounds {
        let norm = if b == 0.0 { 0.0_f64 } else { b };
        h.update(&norm.to_bits().to_le_bytes());
    }
    h.update(&(resource.len() as u64).to_le_bytes());
    for (k, v) in resource {
        h.update_str(k);
        h.update_str(v);
    }
    h.update(&(attrs.len() as u64).to_le_bytes());
    for (k, v) in attrs {
        h.update_str(k);
        h.update_str(v);
    }
    let digest = h.finish();
    let mut first8 = [0_u8; 8];
    first8.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(first8).max(1)
}

#[cfg(not(target_arch = "wasm32"))]
struct Sha256Hasher(aws_lc_rs::digest::Context);

#[cfg(not(target_arch = "wasm32"))]
impl Sha256Hasher {
    fn new() -> Self {
        Self(aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256))
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn update_str(&mut self, s: &str) {
        self.update(&(s.len() as u64).to_le_bytes());
        self.update(s.as_bytes());
    }

    fn finish(self) -> [u8; 32] {
        let d = self.0.finish();
        let mut out = [0_u8; 32];
        out.copy_from_slice(d.as_ref());
        out
    }
}

#[cfg(target_arch = "wasm32")]
struct Sha256Hasher(Vec<u8>);

#[cfg(target_arch = "wasm32")]
impl Sha256Hasher {
    const fn new() -> Self {
        Self(Vec::new())
    }

    fn update(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    fn update_str(&mut self, s: &str) {
        self.update(&(s.len() as u64).to_le_bytes());
        self.update(s.as_bytes());
    }

    #[allow(clippy::unreadable_literal, clippy::many_single_char_names)]
    fn finish(self) -> [u8; 32] {
        // Pure-Rust RFC 6234 SHA-256 for wasm32 builds without aws-lc-rs.
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let mut msg = self.0;
        let bit_len = (msg.len() as u64).wrapping_mul(8);
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.as_chunks::<64>().0 {
            let mut w = [0_u32; 64];
            for (i, c) in chunk.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_be_bytes(*c);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = hh
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(t1);
                d = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            for (dst, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                *dst = dst.wrapping_add(v);
            }
        }
        let mut out = [0_u8; 32];
        for (i, v) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }
}

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) -> bool {
    if s.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    true
}

fn enforce_map_limits(map: &mut BTreeMap<String, String>, counts: &mut TruncationCounts) {
    if map.len() > MAX_ATTRS_PER_RECORD {
        let excess = map.len() - MAX_ATTRS_PER_RECORD;
        counts.attr_entries += excess as u64;
        let keys_to_drop: Vec<String> = map.keys().skip(MAX_ATTRS_PER_RECORD).cloned().collect();
        for k in keys_to_drop {
            map.remove(&k);
        }
    }
    for v in map.values_mut() {
        if truncate_utf8_in_place(v, MAX_ATTR_VALUE_BYTES) {
            counts.attr_values += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// 1-based dense string interner (0 = empty / NONE)
// ---------------------------------------------------------------------------

struct StringTableBuilder<'a> {
    index: HashMap<&'a str, u32>,
    strings: Vec<&'a str>,
    total_bytes: usize,
}

impl<'a> StringTableBuilder<'a> {
    fn new() -> Self {
        Self {
            index: HashMap::default(),
            strings: Vec::new(),
            total_bytes: 0,
        }
    }

    fn intern(&mut self, s: &'a str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = u32::try_from(self.strings.len() + 1).unwrap_or(u32::MAX);
        self.strings.push(s);
        self.index.insert(s, id);
        self.total_bytes = self.total_bytes.saturating_add(s.len());
        id
    }

    fn encode_section(
        &self,
        kind: SectionKind,
        key: u64,
        zstd_level: i32,
    ) -> Result<EncodedSection, ObjectError> {
        let rows = count_u32(self.strings.len())?;
        let mut w = SectionWriter::new(kind, TABLE_VERSION, TimeUnit::Ns, rows, 0, zstd_level);
        let mut lengths = Vec::with_capacity(self.strings.len());
        let mut bytes = Vec::with_capacity(self.total_bytes);
        for &s in &self.strings {
            lengths.push(s.len() as u64);
            bytes.extend_from_slice(s.as_bytes());
        }
        w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &lengths, false)?;
        w.add_column(WHOLE_SECTION_GROUP, 1, Coding::Bytes, NO_KEY_COLUMN, &bytes)?;
        w.finish(key)
    }
}

struct StringTable {
    strings: Vec<String>,
}

impl StringTable {
    fn decode_section(
        raw: &RawSection<'_>,
        expected_kind: SectionKind,
        budget: &DecodeBudget,
    ) -> Result<Self, ObjectError> {
        let reader = open_section(raw.bytes, expected_kind, budget)?;
        let rows = reader.rows as usize;
        if rows == 0 {
            return Ok(Self {
                strings: Vec::new(),
            });
        }
        let page = reader.read_single_page()?;
        let lengths = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(rows, Some(budget))?;
        let data = page.column(WHOLE_SECTION_GROUP, 1)?.data;
        budget.take(
            data.len()
                .saturating_add(rows.saturating_mul(size_of::<String>())),
        )?;
        let mut strings = Vec::with_capacity(rows);
        let mut off = 0_usize;
        for len_u64 in lengths {
            let len = usize::try_from(len_u64)
                .map_err(|_| ObjectError::Limit("string length overflow"))?;
            let end = off.checked_add(len).ok_or(ObjectError::Truncated)?;
            let slice = data.get(off..end).ok_or(ObjectError::Truncated)?;
            let s = std::str::from_utf8(slice).map_err(|_| {
                ObjectError::Layout("invalid UTF-8 in telemetry string table".into())
            })?;
            strings.push(s.to_owned());
            off = end;
        }
        if off != data.len() {
            return Err(ObjectError::Layout(
                "trailing bytes in telemetry string table".into(),
            ));
        }
        Ok(Self { strings })
    }

    fn get(&self, id: u32) -> Result<&str, ObjectError> {
        if id == 0 {
            return Ok("");
        }
        self.strings
            .get((id - 1) as usize)
            .map(String::as_str)
            .ok_or_else(|| ObjectError::Layout(format!("string ID {id} out of range")))
    }
}

// ---------------------------------------------------------------------------
// Chunk metadata section (LogChunkMeta / SpanChunkMeta / MetricChunkMeta)
// ---------------------------------------------------------------------------

fn encode_meta_section(
    kind: SectionKind,
    meta: &TelemetryMeta,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let payload = serde_json::to_vec(meta)
        .map_err(|e| ObjectError::Layout(format!("meta serialize failed: {e}")))?;
    let mut w = SectionWriter::new(
        kind,
        TABLE_VERSION,
        TimeUnit::Ns,
        1,
        meta.start_ns,
        zstd_level,
    );
    w.add_column(
        WHOLE_SECTION_GROUP,
        0,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &payload,
    )?;
    w.finish(key)
}

fn decode_meta_section(
    raw: &RawSection<'_>,
    expected_kind: SectionKind,
    budget: &DecodeBudget,
) -> Result<TelemetryMeta, ObjectError> {
    let reader = open_section(raw.bytes, expected_kind, budget)?;
    let page = reader.read_single_page()?;
    let bytes = page.column(WHOLE_SECTION_GROUP, 0)?.data;
    serde_json::from_slice(bytes)
        .map_err(|e| ObjectError::Layout(format!("invalid telemetry meta JSON: {e}")))
}

// ---------------------------------------------------------------------------
// Logs columnar codec (sections 40..=43)
// ---------------------------------------------------------------------------

pub fn encode_logs_sections(
    chunk: &LogsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let n = chunk.records.len();

    let mut ts_ns = Vec::with_capacity(n);
    let mut obs_delta = Vec::with_capacity(n);
    let mut trace_ids = Vec::with_capacity(n * 16);
    let mut span_ids = Vec::with_capacity(n);
    let mut pids = Vec::with_capacity(n);
    let mut tids = Vec::with_capacity(n);
    let mut severities = Vec::with_capacity(n);
    let mut sev_texts = Vec::with_capacity(n);
    let mut events = Vec::with_capacity(n);
    let mut bodies = Vec::with_capacity(n);
    let mut services = Vec::with_capacity(n);
    let mut envs = Vec::with_capacity(n);
    let mut versions = Vec::with_capacity(n);
    let mut processes = Vec::with_capacity(n);
    let mut containers = Vec::with_capacity(n);
    let mut namespaces = Vec::with_capacity(n);
    let mut scopes = Vec::with_capacity(n);

    let mut attr_rec_idx = Vec::new();
    let mut attr_is_res = Vec::new();
    let mut attr_keys = Vec::new();
    let mut attr_vals = Vec::new();

    for (idx, rec) in chunk.records.iter().enumerate() {
        ts_ns.push(rec.ts_ns);
        obs_delta.push(zigzag_encode(rec.observed_ts_ns.saturating_sub(rec.ts_ns)));
        trace_ids.extend_from_slice(&rec.trace_id);
        span_ids.push(rec.span_id);
        pids.push(u64::from(rec.pid));
        tids.push(u64::from(rec.tid));
        severities.push(u64::from(rec.severity));
        sev_texts.push(u64::from(strs.intern(&rec.severity_text)));
        events.push(u64::from(strs.intern(&rec.event)));
        bodies.push(u64::from(strs.intern(&rec.body)));
        services.push(u64::from(strs.intern(&rec.service)));
        envs.push(u64::from(strs.intern(&rec.env)));
        versions.push(u64::from(strs.intern(&rec.version)));
        processes.push(u64::from(strs.intern(&rec.process)));
        containers.push(u64::from(strs.intern(&rec.container)));
        namespaces.push(u64::from(strs.intern(&rec.namespace)));
        scopes.push(u64::from(strs.intern(&rec.scope)));

        for (k, v) in &rec.resource {
            attr_rec_idx.push(idx as u64);
            attr_is_res.push(1_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for (k, v) in &rec.attrs {
            attr_rec_idx.push(idx as u64);
            attr_is_res.push(0_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
    }

    let mut sections = Vec::with_capacity(4);
    sections.push(strs.encode_section(SectionKind::LogStrings, key, zstd_level)?);

    let base_ts = ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Logs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(n)?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &obs_delta, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &severities, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &sev_texts, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &events, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &bodies, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &scopes, false)?;
    sections.push(w.finish(key)?);

    let mut aw = SectionWriter::new(
        SectionKind::LogAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(attr_rec_idx.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &attr_rec_idx, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &attr_is_res, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &attr_vals, false)?;
    sections.push(aw.finish(key)?);

    sections.push(encode_meta_section(
        SectionKind::LogChunkMeta,
        &chunk.meta,
        key,
        zstd_level,
    )?);
    Ok(sections)
}

pub fn decode_logs_sections(sections: &[RawSection<'_>]) -> Result<LogsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_logs_sections_budgeted(sections, &budget)
}

pub fn decode_logs_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<LogsChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::LogStrings)?;
    let logs_sec = find_section(sections, SectionKind::Logs)?;
    let attrs_sec = find_section(sections, SectionKind::LogAttrs)?;
    let meta_sec = find_section(sections, SectionKind::LogChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::LogStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::LogChunkMeta, budget)?;

    let reader = open_section(logs_sec.bytes, SectionKind::Logs, budget)?;
    let n = reader.rows as usize;
    let mut records = Vec::with_capacity(n);
    if n > 0 {
        let page = reader.read_single_page()?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(n, Some(budget))?;
        let obs_deltas = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u64(n, Some(budget))?;
        let trace_bytes = page.column(WHOLE_SECTION_GROUP, 2)?.data;
        if trace_bytes.len() != n.saturating_mul(16) {
            return Err(ObjectError::Layout(
                "trace_id column byte length mismatch".into(),
            ));
        }
        let span_ids = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u64(n, Some(budget))?;
        let pids = page
            .column(WHOLE_SECTION_GROUP, 4)?
            .decode_u32(n, Some(budget))?;
        let tids = page
            .column(WHOLE_SECTION_GROUP, 5)?
            .decode_u32(n, Some(budget))?;
        let severities = page
            .column(WHOLE_SECTION_GROUP, 6)?
            .decode_u8(n, Some(budget))?;
        let sev_texts = page
            .column(WHOLE_SECTION_GROUP, 7)?
            .decode_u32(n, Some(budget))?;
        let events = page
            .column(WHOLE_SECTION_GROUP, 8)?
            .decode_u32(n, Some(budget))?;
        let bodies = page
            .column(WHOLE_SECTION_GROUP, 9)?
            .decode_u32(n, Some(budget))?;
        let services = page
            .column(WHOLE_SECTION_GROUP, 10)?
            .decode_u32(n, Some(budget))?;
        let envs = page
            .column(WHOLE_SECTION_GROUP, 11)?
            .decode_u32(n, Some(budget))?;
        let versions = page
            .column(WHOLE_SECTION_GROUP, 12)?
            .decode_u32(n, Some(budget))?;
        let processes = page
            .column(WHOLE_SECTION_GROUP, 13)?
            .decode_u32(n, Some(budget))?;
        let containers = page
            .column(WHOLE_SECTION_GROUP, 14)?
            .decode_u32(n, Some(budget))?;
        let namespaces = page
            .column(WHOLE_SECTION_GROUP, 15)?
            .decode_u32(n, Some(budget))?;
        let scopes = page
            .column(WHOLE_SECTION_GROUP, 16)?
            .decode_u32(n, Some(budget))?;

        let ts_vals = decode_i64_deltas(&ts_deltas);
        budget.take(n.saturating_mul(size_of::<LogRecord>()))?;
        for i in 0..n {
            let mut trace_id = [0_u8; 16];
            trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
            let ts = ts_vals[i];
            let obs = ts.saturating_add(zigzag_decode(obs_deltas[i]));
            records.push(LogRecord {
                ts_ns: ts,
                observed_ts_ns: obs,
                trace_id,
                span_id: span_ids[i],
                pid: pids[i],
                tid: tids[i],
                severity: severities[i],
                severity_text: strs.get(sev_texts[i])?.to_owned(),
                event: strs.get(events[i])?.to_owned(),
                body: strs.get(bodies[i])?.to_owned(),
                service: strs.get(services[i])?.to_owned(),
                env: strs.get(envs[i])?.to_owned(),
                version: strs.get(versions[i])?.to_owned(),
                process: strs.get(processes[i])?.to_owned(),
                container: strs.get(containers[i])?.to_owned(),
                namespace: strs.get(namespaces[i])?.to_owned(),
                scope: strs.get(scopes[i])?.to_owned(),
                resource: BTreeMap::new(),
                attrs: BTreeMap::new(),
            });
        }
    }

    let ar = open_section(attrs_sec.bytes, SectionKind::LogAttrs, budget)?;
    let an = ar.rows as usize;
    if an > 0 {
        let page = ar.read_single_page()?;
        let idxs = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(an, Some(budget))?;
        let is_res = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u8(an, Some(budget))?;
        let keys = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u32(an, Some(budget))?;
        let vals = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u32(an, Some(budget))?;
        for i in 0..an {
            let rec_i = usize::try_from(idxs[i])
                .map_err(|_| ObjectError::Layout("log attr index overflow".into()))?;
            let rec = records
                .get_mut(rec_i)
                .ok_or_else(|| ObjectError::Layout("log attr index out of bounds".into()))?;
            let k = strs.get(keys[i])?.to_owned();
            let v = strs.get(vals[i])?.to_owned();
            if is_res[i] != 0 {
                rec.resource.insert(k, v);
            } else {
                rec.attrs.insert(k, v);
            }
        }
    }

    Ok(LogsChunk { meta, records })
}

// ---------------------------------------------------------------------------
// Traces columnar codec (sections 50..=55)
// ---------------------------------------------------------------------------

pub fn encode_traces_sections(
    chunk: &TracesChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let n = chunk.spans.len();

    let mut ts_ns = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    let mut trace_ids = Vec::with_capacity(n * 16);
    let mut span_ids = Vec::with_capacity(n);
    let mut parent_ids = Vec::with_capacity(n);
    let mut pids = Vec::with_capacity(n);
    let mut tids = Vec::with_capacity(n);
    let mut names = Vec::with_capacity(n);
    let mut kinds = Vec::with_capacity(n);
    let mut statuses = Vec::with_capacity(n);
    let mut status_msgs = Vec::with_capacity(n);
    let mut services = Vec::with_capacity(n);
    let mut envs = Vec::with_capacity(n);
    let mut versions = Vec::with_capacity(n);
    let mut processes = Vec::with_capacity(n);
    let mut containers = Vec::with_capacity(n);
    let mut namespaces = Vec::with_capacity(n);
    let mut scopes = Vec::with_capacity(n);

    // SpanAttrs scope: 0 = span attrs, 1 = span resource, 2 = event attrs, 3 = link attrs
    let mut attr_owner = Vec::new();
    let mut attr_scope = Vec::new();
    let mut attr_keys = Vec::new();
    let mut attr_vals = Vec::new();

    let mut ev_span_idx = Vec::new();
    let mut ev_ts = Vec::new();
    let mut ev_names = Vec::new();

    let mut link_parent_idx = Vec::new();
    let mut link_trace_ids = Vec::new();
    let mut link_target_span = Vec::new();

    for (idx, sp) in chunk.spans.iter().enumerate() {
        ts_ns.push(sp.ts_ns);
        durations.push(sp.duration_ns);
        trace_ids.extend_from_slice(&sp.trace_id);
        span_ids.push(sp.span_id);
        parent_ids.push(sp.parent_span_id);
        pids.push(u64::from(sp.pid));
        tids.push(u64::from(sp.tid));
        names.push(u64::from(strs.intern(&sp.name)));
        kinds.push(u64::from(sp.kind));
        statuses.push(u64::from(sp.status));
        status_msgs.push(u64::from(strs.intern(&sp.status_message)));
        services.push(u64::from(strs.intern(&sp.service)));
        envs.push(u64::from(strs.intern(&sp.env)));
        versions.push(u64::from(strs.intern(&sp.version)));
        processes.push(u64::from(strs.intern(&sp.process)));
        containers.push(u64::from(strs.intern(&sp.container)));
        namespaces.push(u64::from(strs.intern(&sp.namespace)));
        scopes.push(u64::from(strs.intern(&sp.scope)));

        for (k, v) in &sp.resource {
            attr_owner.push(idx as u64);
            attr_scope.push(1_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for (k, v) in &sp.attrs {
            attr_owner.push(idx as u64);
            attr_scope.push(0_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for ev in &sp.events {
            let ev_idx = ev_span_idx.len() as u64;
            ev_span_idx.push(idx as u64);
            ev_ts.push(ev.ts_ns);
            ev_names.push(u64::from(strs.intern(&ev.name)));
            for (k, v) in &ev.attrs {
                attr_owner.push(ev_idx);
                attr_scope.push(2_u64);
                attr_keys.push(u64::from(strs.intern(k)));
                attr_vals.push(u64::from(strs.intern(v)));
            }
        }
        for lk in &sp.links {
            let lk_idx = link_parent_idx.len() as u64;
            link_parent_idx.push(idx as u64);
            link_trace_ids.extend_from_slice(&lk.trace_id);
            link_target_span.push(lk.span_id);
            for (k, v) in &lk.attrs {
                attr_owner.push(lk_idx);
                attr_scope.push(3_u64);
                attr_keys.push(u64::from(strs.intern(k)));
                attr_vals.push(u64::from(strs.intern(v)));
            }
        }
    }

    let mut sections = Vec::with_capacity(6);
    sections.push(strs.encode_section(SectionKind::SpanStrings, key, zstd_level)?);

    let base_ts = ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Spans,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(n)?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &durations, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &parent_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &names, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &kinds, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &statuses, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &status_msgs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 17, &scopes, false)?;
    sections.push(w.finish(key)?);

    let mut aw = SectionWriter::new(
        SectionKind::SpanAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(attr_owner.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &attr_owner, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &attr_scope, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &attr_vals, false)?;
    sections.push(aw.finish(key)?);

    let ev_ts_deltas = encode_i64_deltas(&ev_ts);
    let mut ew = SectionWriter::new(
        SectionKind::SpanEvents,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(ev_span_idx.len())?,
        ev_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ev_span_idx, false)?;
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 1, &ev_ts_deltas, true)?;
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 2, &ev_names, false)?;
    sections.push(ew.finish(key)?);

    let mut lw = SectionWriter::new(
        SectionKind::SpanLinks,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(link_parent_idx.len())?,
        0,
        zstd_level,
    );
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &link_parent_idx, false)?;
    lw.add_column(
        WHOLE_SECTION_GROUP,
        1,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &link_trace_ids,
    )?;
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &link_target_span, false)?;
    sections.push(lw.finish(key)?);

    sections.push(encode_meta_section(
        SectionKind::SpanChunkMeta,
        &chunk.meta,
        key,
        zstd_level,
    )?);
    Ok(sections)
}

pub fn decode_traces_sections(sections: &[RawSection<'_>]) -> Result<TracesChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_traces_sections_budgeted(sections, &budget)
}

pub fn decode_traces_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<TracesChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::SpanStrings)?;
    let spans_sec = find_section(sections, SectionKind::Spans)?;
    let attrs_sec = find_section(sections, SectionKind::SpanAttrs)?;
    let events_sec = find_section(sections, SectionKind::SpanEvents)?;
    let links_sec = find_section(sections, SectionKind::SpanLinks)?;
    let meta_sec = find_section(sections, SectionKind::SpanChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::SpanStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::SpanChunkMeta, budget)?;

    let reader = open_section(spans_sec.bytes, SectionKind::Spans, budget)?;
    let n = reader.rows as usize;
    let mut spans = Vec::with_capacity(n);
    if n > 0 {
        let page = reader.read_single_page()?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(n, Some(budget))?;
        let durations = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u64(n, Some(budget))?;
        let trace_bytes = page.column(WHOLE_SECTION_GROUP, 2)?.data;
        if trace_bytes.len() != n.saturating_mul(16) {
            return Err(ObjectError::Layout("span trace_id length mismatch".into()));
        }
        let span_ids = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u64(n, Some(budget))?;
        let parent_ids = page
            .column(WHOLE_SECTION_GROUP, 4)?
            .decode_u64(n, Some(budget))?;
        let pids = page
            .column(WHOLE_SECTION_GROUP, 5)?
            .decode_u32(n, Some(budget))?;
        let tids = page
            .column(WHOLE_SECTION_GROUP, 6)?
            .decode_u32(n, Some(budget))?;
        let names = page
            .column(WHOLE_SECTION_GROUP, 7)?
            .decode_u32(n, Some(budget))?;
        let kinds = page
            .column(WHOLE_SECTION_GROUP, 8)?
            .decode_u8(n, Some(budget))?;
        let statuses = page
            .column(WHOLE_SECTION_GROUP, 9)?
            .decode_u8(n, Some(budget))?;
        let status_msgs = page
            .column(WHOLE_SECTION_GROUP, 10)?
            .decode_u32(n, Some(budget))?;
        let services = page
            .column(WHOLE_SECTION_GROUP, 11)?
            .decode_u32(n, Some(budget))?;
        let envs = page
            .column(WHOLE_SECTION_GROUP, 12)?
            .decode_u32(n, Some(budget))?;
        let versions = page
            .column(WHOLE_SECTION_GROUP, 13)?
            .decode_u32(n, Some(budget))?;
        let processes = page
            .column(WHOLE_SECTION_GROUP, 14)?
            .decode_u32(n, Some(budget))?;
        let containers = page
            .column(WHOLE_SECTION_GROUP, 15)?
            .decode_u32(n, Some(budget))?;
        let namespaces = page
            .column(WHOLE_SECTION_GROUP, 16)?
            .decode_u32(n, Some(budget))?;
        let scopes = page
            .column(WHOLE_SECTION_GROUP, 17)?
            .decode_u32(n, Some(budget))?;

        let ts_vals = decode_i64_deltas(&ts_deltas);
        budget.take(n.saturating_mul(size_of::<SpanRecord>()))?;
        for i in 0..n {
            let mut trace_id = [0_u8; 16];
            trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
            spans.push(SpanRecord {
                ts_ns: ts_vals[i],
                duration_ns: durations[i],
                trace_id,
                span_id: span_ids[i],
                parent_span_id: parent_ids[i],
                pid: pids[i],
                tid: tids[i],
                name: strs.get(names[i])?.to_owned(),
                kind: kinds[i],
                status: statuses[i],
                status_message: strs.get(status_msgs[i])?.to_owned(),
                service: strs.get(services[i])?.to_owned(),
                env: strs.get(envs[i])?.to_owned(),
                version: strs.get(versions[i])?.to_owned(),
                process: strs.get(processes[i])?.to_owned(),
                container: strs.get(containers[i])?.to_owned(),
                namespace: strs.get(namespaces[i])?.to_owned(),
                scope: strs.get(scopes[i])?.to_owned(),
                resource: BTreeMap::new(),
                attrs: BTreeMap::new(),
                events: Vec::new(),
                links: Vec::new(),
            });
        }
    }

    // Decode events and keep flat (span_idx, event_local_idx) index for attaching event attrs.
    let mut ev_loc: Vec<(usize, usize)> = Vec::new();
    let er = open_section(events_sec.bytes, SectionKind::SpanEvents, budget)?;
    let en = er.rows as usize;
    if en > 0 {
        let page = er.read_single_page()?;
        let s_idxs = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(en, Some(budget))?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u64(en, Some(budget))?;
        let names = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u32(en, Some(budget))?;
        let ts_vals = decode_i64_deltas(&ts_deltas);
        ev_loc.reserve(en);
        for i in 0..en {
            let si = usize::try_from(s_idxs[i])
                .map_err(|_| ObjectError::Layout("event span idx overflow".into()))?;
            let sp = spans
                .get_mut(si)
                .ok_or_else(|| ObjectError::Layout("event span idx out of bounds".into()))?;
            let local_i = sp.events.len();
            sp.events.push(SpanEventRecord {
                ts_ns: ts_vals[i],
                name: strs.get(names[i])?.to_owned(),
                attrs: BTreeMap::new(),
            });
            ev_loc.push((si, local_i));
        }
    }

    // Decode links and keep flat (span_idx, link_local_idx) index for attaching link attrs.
    let mut lk_loc: Vec<(usize, usize)> = Vec::new();
    let lr = open_section(links_sec.bytes, SectionKind::SpanLinks, budget)?;
    let ln = lr.rows as usize;
    if ln > 0 {
        let page = lr.read_single_page()?;
        let parent_indices = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(ln, Some(budget))?;
        let trace_bytes = page.column(WHOLE_SECTION_GROUP, 1)?.data;
        if trace_bytes.len() != ln.saturating_mul(16) {
            return Err(ObjectError::Layout("link trace_id length mismatch".into()));
        }
        let target_spans = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u64(ln, Some(budget))?;
        lk_loc.reserve(ln);
        for i in 0..ln {
            let si = usize::try_from(parent_indices[i])
                .map_err(|_| ObjectError::Layout("link span idx overflow".into()))?;
            let sp = spans
                .get_mut(si)
                .ok_or_else(|| ObjectError::Layout("link span idx out of bounds".into()))?;
            let mut trace_id = [0_u8; 16];
            trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
            let local_i = sp.links.len();
            sp.links.push(SpanLinkRecord {
                trace_id,
                span_id: target_spans[i],
                attrs: BTreeMap::new(),
            });
            lk_loc.push((si, local_i));
        }
    }

    let ar = open_section(attrs_sec.bytes, SectionKind::SpanAttrs, budget)?;
    let an = ar.rows as usize;
    if an > 0 {
        let page = ar.read_single_page()?;
        let owners = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(an, Some(budget))?;
        let scopes = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u8(an, Some(budget))?;
        let keys = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u32(an, Some(budget))?;
        let vals = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u32(an, Some(budget))?;
        for i in 0..an {
            let owner = usize::try_from(owners[i])
                .map_err(|_| ObjectError::Layout("span attr owner overflow".into()))?;
            let k = strs.get(keys[i])?.to_owned();
            let v = strs.get(vals[i])?.to_owned();
            match scopes[i] {
                0 => {
                    let sp = spans
                        .get_mut(owner)
                        .ok_or_else(|| ObjectError::Layout("span attr idx out of bounds".into()))?;
                    sp.attrs.insert(k, v);
                }
                1 => {
                    let sp = spans
                        .get_mut(owner)
                        .ok_or_else(|| ObjectError::Layout("span res idx out of bounds".into()))?;
                    sp.resource.insert(k, v);
                }
                2 => {
                    let &(si, ei) = ev_loc.get(owner).ok_or_else(|| {
                        ObjectError::Layout("event attr idx out of bounds".into())
                    })?;
                    spans[si].events[ei].attrs.insert(k, v);
                }
                3 => {
                    let &(si, li) = lk_loc
                        .get(owner)
                        .ok_or_else(|| ObjectError::Layout("link attr idx out of bounds".into()))?;
                    spans[si].links[li].attrs.insert(k, v);
                }
                other => {
                    return Err(ObjectError::UnknownValue {
                        what: "span attr scope",
                        value: u64::from(other),
                    });
                }
            }
        }
    }

    Ok(TracesChunk { meta, spans })
}

// ---------------------------------------------------------------------------
// Metrics columnar codec (sections 60..=64)
// ---------------------------------------------------------------------------

pub fn encode_metrics_sections(
    chunk: &MetricsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let sn = chunk.series.len();

    let mut s_ids = Vec::with_capacity(sn);
    let mut s_metrics = Vec::with_capacity(sn);
    let mut s_services = Vec::with_capacity(sn);
    let mut s_envs = Vec::with_capacity(sn);
    let mut s_versions = Vec::with_capacity(sn);
    let mut s_processes = Vec::with_capacity(sn);
    let mut s_containers = Vec::with_capacity(sn);
    let mut s_namespaces = Vec::with_capacity(sn);
    let mut s_kinds = Vec::with_capacity(sn);
    let mut s_units = Vec::with_capacity(sn);
    let mut s_temps = Vec::with_capacity(sn);
    let mut s_monos = Vec::with_capacity(sn);
    let mut s_bounds_blobs = Vec::new();
    let mut s_res_blobs = Vec::new();
    let mut s_attrs_blobs = Vec::new();

    for s in &chunk.series {
        s_ids.push(s.series);
        s_metrics.push(u64::from(strs.intern(&s.metric)));
        s_services.push(u64::from(strs.intern(&s.service)));
        s_envs.push(u64::from(strs.intern(&s.env)));
        s_versions.push(u64::from(strs.intern(&s.version)));
        s_processes.push(u64::from(strs.intern(&s.process)));
        s_containers.push(u64::from(strs.intern(&s.container)));
        s_namespaces.push(u64::from(strs.intern(&s.namespace)));
        s_kinds.push(u64::from(strs.intern(&s.kind)));
        s_units.push(u64::from(strs.intern(&s.unit)));
        s_temps.push(u64::from(s.temporality));
        s_monos.push(u64::from(s.monotonic));
        write_f64_slice(&s.bounds, &mut s_bounds_blobs);
        write_kv_map(&s.resource, &mut strs, &mut s_res_blobs);
        write_kv_map(&s.attrs, &mut strs, &mut s_attrs_blobs);
    }

    let pn = chunk.points.len();
    let mut p_series = Vec::with_capacity(pn);
    let mut p_metrics = Vec::with_capacity(pn);
    let mut p_ts = Vec::with_capacity(pn);
    let mut p_vals = Vec::with_capacity(pn * 8);
    let mut p_incs = Vec::with_capacity(pn * 8);
    for p in &chunk.points {
        p_series.push(p.series);
        p_metrics.push(u64::from(strs.intern(&p.metric)));
        p_ts.push(p.ts_ms);
        p_vals.extend_from_slice(&p.value.to_le_bytes());
        p_incs.extend_from_slice(&p.increase.to_le_bytes());
    }

    let hn = chunk.histograms.len();
    let mut h_series = Vec::with_capacity(hn);
    let mut h_metrics = Vec::with_capacity(hn);
    let mut h_ts = Vec::with_capacity(hn);
    let mut h_counts = Vec::with_capacity(hn);
    let mut h_sums = Vec::with_capacity(hn * 8);
    let mut h_scales = Vec::with_capacity(hn);
    let mut h_zeros = Vec::with_capacity(hn);
    let mut h_pos_off = Vec::with_capacity(hn);
    let mut h_neg_off = Vec::with_capacity(hn);
    let mut h_bounds_blob = Vec::new();
    let mut h_pos_blob = Vec::new();
    let mut h_neg_blob = Vec::new();
    for h in &chunk.histograms {
        h_series.push(h.series);
        h_metrics.push(u64::from(strs.intern(&h.metric)));
        h_ts.push(h.ts_ms);
        h_counts.push(h.count_increase);
        h_sums.extend_from_slice(&h.sum_increase.to_le_bytes());
        h_scales.push(u64::from(h.scale.to_le_bytes()[0]));
        h_zeros.push(h.zero_count_increase);
        h_pos_off.push(zigzag_encode(i64::from(h.positive_offset)));
        h_neg_off.push(zigzag_encode(i64::from(h.negative_offset)));
        write_f64_slice(&h.bounds, &mut h_bounds_blob);
        write_u64_slice(&h.counts_increase, &mut h_pos_blob);
        write_u64_slice(&h.negative_counts_increase, &mut h_neg_blob);
    }

    let mut sections = Vec::with_capacity(5);
    sections.push(strs.encode_section(SectionKind::MetricStrings, key, zstd_level)?);

    let mut sw = SectionWriter::new(
        SectionKind::MetricSeries,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(sn)?,
        0,
        zstd_level,
    );
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &s_ids, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &s_metrics, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &s_services, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &s_envs, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 4, &s_versions, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 5, &s_processes, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 6, &s_containers, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 7, &s_namespaces, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 8, &s_kinds, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 9, &s_units, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 10, &s_temps, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 11, &s_monos, false)?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        12,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_bounds_blobs,
    )?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        13,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_res_blobs,
    )?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        14,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_attrs_blobs,
    )?;
    sections.push(sw.finish(key)?);

    let p_ts_deltas = encode_i64_deltas(&p_ts);
    let mut pw = SectionWriter::new(
        SectionKind::MetricPoints,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(pn)?,
        p_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &p_series, false)?;
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &p_metrics, false)?;
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &p_ts_deltas, true)?;
    pw.add_column(
        WHOLE_SECTION_GROUP,
        3,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &p_vals,
    )?;
    pw.add_column(
        WHOLE_SECTION_GROUP,
        4,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &p_incs,
    )?;
    sections.push(pw.finish(key)?);

    let h_ts_deltas = encode_i64_deltas(&h_ts);
    let mut hw = SectionWriter::new(
        SectionKind::MetricHistograms,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(hn)?,
        h_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &h_series, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &h_metrics, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &h_ts_deltas, true)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &h_counts, false)?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        4,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_sums,
    )?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 5, &h_scales, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 6, &h_zeros, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 7, &h_pos_off, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 8, &h_neg_off, false)?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        9,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_bounds_blob,
    )?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        10,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_pos_blob,
    )?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        11,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_neg_blob,
    )?;
    sections.push(hw.finish(key)?);

    sections.push(encode_meta_section(
        SectionKind::MetricChunkMeta,
        &chunk.meta,
        key,
        zstd_level,
    )?);
    Ok(sections)
}

pub fn decode_metrics_sections(sections: &[RawSection<'_>]) -> Result<MetricsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_metrics_sections_budgeted(sections, &budget)
}

pub fn decode_metrics_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<MetricsChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::MetricStrings)?;
    let series_sec = find_section(sections, SectionKind::MetricSeries)?;
    let points_sec = find_section(sections, SectionKind::MetricPoints)?;
    let hists_sec = find_section(sections, SectionKind::MetricHistograms)?;
    let meta_sec = find_section(sections, SectionKind::MetricChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::MetricStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::MetricChunkMeta, budget)?;

    let sr = open_section(series_sec.bytes, SectionKind::MetricSeries, budget)?;
    let sn = sr.rows as usize;
    let mut series = Vec::with_capacity(sn);
    if sn > 0 {
        let page = sr.read_single_page()?;
        let ids = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(sn, Some(budget))?;
        let metrics = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u32(sn, Some(budget))?;
        let services = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u32(sn, Some(budget))?;
        let envs = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u32(sn, Some(budget))?;
        let versions = page
            .column(WHOLE_SECTION_GROUP, 4)?
            .decode_u32(sn, Some(budget))?;
        let processes = page
            .column(WHOLE_SECTION_GROUP, 5)?
            .decode_u32(sn, Some(budget))?;
        let containers = page
            .column(WHOLE_SECTION_GROUP, 6)?
            .decode_u32(sn, Some(budget))?;
        let namespaces = page
            .column(WHOLE_SECTION_GROUP, 7)?
            .decode_u32(sn, Some(budget))?;
        let kinds = page
            .column(WHOLE_SECTION_GROUP, 8)?
            .decode_u32(sn, Some(budget))?;
        let units = page
            .column(WHOLE_SECTION_GROUP, 9)?
            .decode_u32(sn, Some(budget))?;
        let temps = page
            .column(WHOLE_SECTION_GROUP, 10)?
            .decode_u8(sn, Some(budget))?;
        let monos = page
            .column(WHOLE_SECTION_GROUP, 11)?
            .decode_u8(sn, Some(budget))?;
        let mut bounds_cur = page.column(WHOLE_SECTION_GROUP, 12)?.data;
        let mut res_cur = page.column(WHOLE_SECTION_GROUP, 13)?.data;
        let mut attrs_cur = page.column(WHOLE_SECTION_GROUP, 14)?.data;

        budget.take(sn.saturating_mul(size_of::<MetricSeriesRecord>()))?;
        for i in 0..sn {
            series.push(MetricSeriesRecord {
                series: ids[i],
                metric: strs.get(metrics[i])?.to_owned(),
                service: strs.get(services[i])?.to_owned(),
                env: strs.get(envs[i])?.to_owned(),
                version: strs.get(versions[i])?.to_owned(),
                process: strs.get(processes[i])?.to_owned(),
                container: strs.get(containers[i])?.to_owned(),
                namespace: strs.get(namespaces[i])?.to_owned(),
                kind: strs.get(kinds[i])?.to_owned(),
                unit: strs.get(units[i])?.to_owned(),
                temporality: temps[i],
                monotonic: monos[i] != 0,
                bounds: read_f64_slice(&mut bounds_cur, budget)?,
                resource: read_kv_map(&mut res_cur, &strs, budget)?,
                attrs: read_kv_map(&mut attrs_cur, &strs, budget)?,
            });
        }
    }

    let pr = open_section(points_sec.bytes, SectionKind::MetricPoints, budget)?;
    let pn = pr.rows as usize;
    let mut points = Vec::with_capacity(pn);
    if pn > 0 {
        let page = pr.read_single_page()?;
        let p_series = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(pn, Some(budget))?;
        let p_metrics = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u32(pn, Some(budget))?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u64(pn, Some(budget))?;
        let val_bytes = page.column(WHOLE_SECTION_GROUP, 3)?.data;
        let inc_bytes = page.column(WHOLE_SECTION_GROUP, 4)?.data;
        if val_bytes.len() != pn.saturating_mul(8) || inc_bytes.len() != pn.saturating_mul(8) {
            return Err(ObjectError::Layout(
                "metric point f64 column length mismatch".into(),
            ));
        }
        let ts_vals = decode_i64_deltas(&ts_deltas);
        budget.take(pn.saturating_mul(size_of::<MetricPointRecord>()))?;
        for i in 0..pn {
            let mut vb = [0_u8; 8];
            vb.copy_from_slice(&val_bytes[i * 8..(i + 1) * 8]);
            let mut ib = [0_u8; 8];
            ib.copy_from_slice(&inc_bytes[i * 8..(i + 1) * 8]);
            points.push(MetricPointRecord {
                series: p_series[i],
                metric: strs.get(p_metrics[i])?.to_owned(),
                ts_ms: ts_vals[i],
                value: f64::from_le_bytes(vb),
                increase: f64::from_le_bytes(ib),
            });
        }
    }

    let hr = open_section(hists_sec.bytes, SectionKind::MetricHistograms, budget)?;
    let hn = hr.rows as usize;
    let mut histograms = Vec::with_capacity(hn);
    if hn > 0 {
        let page = hr.read_single_page()?;
        let h_series = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(hn, Some(budget))?;
        let h_metrics = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u32(hn, Some(budget))?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u64(hn, Some(budget))?;
        let counts = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u64(hn, Some(budget))?;
        let sum_bytes = page.column(WHOLE_SECTION_GROUP, 4)?.data;
        if sum_bytes.len() != hn.saturating_mul(8) {
            return Err(ObjectError::Layout(
                "histogram sum column length mismatch".into(),
            ));
        }
        let scales = page
            .column(WHOLE_SECTION_GROUP, 5)?
            .decode_u8(hn, Some(budget))?;
        let zeros = page
            .column(WHOLE_SECTION_GROUP, 6)?
            .decode_u64(hn, Some(budget))?;
        let pos_offs = page
            .column(WHOLE_SECTION_GROUP, 7)?
            .decode_u64(hn, Some(budget))?;
        let neg_offs = page
            .column(WHOLE_SECTION_GROUP, 8)?
            .decode_u64(hn, Some(budget))?;
        let mut bounds_cur = page.column(WHOLE_SECTION_GROUP, 9)?.data;
        let mut pos_cur = page.column(WHOLE_SECTION_GROUP, 10)?.data;
        let mut neg_cur = page.column(WHOLE_SECTION_GROUP, 11)?.data;

        let ts_vals = decode_i64_deltas(&ts_deltas);
        budget.take(hn.saturating_mul(size_of::<MetricHistogramRecord>()))?;
        for i in 0..hn {
            let mut sb = [0_u8; 8];
            sb.copy_from_slice(&sum_bytes[i * 8..(i + 1) * 8]);
            let po = i32::try_from(zigzag_decode(pos_offs[i]))
                .map_err(|_| ObjectError::Layout("histogram positive_offset out of i32".into()))?;
            let no = i32::try_from(zigzag_decode(neg_offs[i]))
                .map_err(|_| ObjectError::Layout("histogram negative_offset out of i32".into()))?;
            histograms.push(MetricHistogramRecord {
                series: h_series[i],
                metric: strs.get(h_metrics[i])?.to_owned(),
                ts_ms: ts_vals[i],
                count_increase: counts[i],
                sum_increase: f64::from_le_bytes(sb),
                scale: i8::from_le_bytes([scales[i]]),
                bounds: read_f64_slice(&mut bounds_cur, budget)?,
                counts_increase: read_u64_slice(&mut pos_cur, budget)?,
                zero_count_increase: zeros[i],
                positive_offset: po,
                negative_offset: no,
                negative_counts_increase: read_u64_slice(&mut neg_cur, budget)?,
            });
        }
    }

    Ok(MetricsChunk {
        meta,
        series,
        points,
        histograms,
    })
}

// ---------------------------------------------------------------------------
// Multi-signal USCOPEOB v2 post assembly
// ---------------------------------------------------------------------------

/// One signal part to pack into a multi-signal `USCOPEOB v2` post.
#[derive(Debug, Clone)]
pub struct MultipartPart {
    pub signal: Signal,
    pub starts_at: i64,
    pub ends_at: i64,
    pub sections: Vec<EncodedSection>,
}

/// Assembles 1..=4 signal parts (Profile, Logs, Traces, Metrics) belonging to one
/// `(org_id, project_id)` into a single checksummed `USCOPEOB v2` post object.
pub fn encode_multipart_post(
    org_id: u64,
    project_id: u64,
    writer: u64,
    created_at: i64,
    parts: &[MultipartPart],
) -> Result<Vec<u8>, ObjectError> {
    if parts.is_empty() {
        return Err(ObjectError::Layout(
            "multipart post requires at least one part".into(),
        ));
    }
    let mut obj = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, created_at, writer);
    for p in parts {
        obj.add_part_ref(&PartSpecRef {
            org_id,
            project_id,
            starts_at: p.starts_at,
            ends_at: p.ends_at,
            signal: p.signal,
            part: PartKind::Chunks,
            sections: &p.sections,
        })?;
    }
    obj.finish().map(|(bytes, _)| bytes)
}

/// Fuzz entry point for decoding untrusted telemetry section bytes.
#[cfg(feature = "fuzzing")]
pub fn fuzz_telemetry_sections(data: &[u8]) {
    let Ok(reader) = super::ObjectReader::open(data) else {
        return;
    };
    let budget = DecodeBudget::new(4 << 20);
    for (idx, part) in reader.parts().iter().enumerate() {
        let Ok(raw_secs) = reader.part_sections(idx, None) else {
            continue;
        };
        match part.signal {
            Signal::Logs => {
                let _ = decode_logs_sections_budgeted(&raw_secs, &budget);
            }
            Signal::Traces => {
                let _ = decode_traces_sections_budgeted(&raw_secs, &budget);
            }
            Signal::Metrics => {
                let _ = decode_metrics_sections_budgeted(&raw_secs, &budget);
            }
            Signal::Profile => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Low-level blob helpers
// ---------------------------------------------------------------------------

fn count_u32(len: usize) -> Result<u32, ObjectError> {
    if len > MAX_TOTAL_ROWS {
        return Err(ObjectError::Limit("telemetry row count exceeds limit"));
    }
    u32::try_from(len).map_err(|_| ObjectError::Limit("telemetry row count exceeds u32"))
}

fn open_section<'a, 'b>(
    bytes: &'a [u8],
    kind: SectionKind,
    budget: &'b DecodeBudget,
) -> Result<SectionReader<'a, 'b>, ObjectError> {
    let reader = SectionReader::open_budgeted(bytes, kind, budget)?;
    if reader.version != TABLE_VERSION {
        return Err(ObjectError::UnknownValue {
            what: "telemetry section version",
            value: u64::from(reader.version),
        });
    }
    Ok(reader)
}

fn find_section<'a>(
    sections: &'a [RawSection<'a>],
    kind: SectionKind,
) -> Result<&'a RawSection<'a>, ObjectError> {
    sections
        .iter()
        .find(|s| s.kind == kind)
        .ok_or_else(|| ObjectError::Layout(format!("missing telemetry section {kind:?}")))
}

fn encode_i64_deltas(vals: &[i64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(vals.len());
    let mut prev = 0_i64;
    for &v in vals {
        out.push(zigzag_encode(v.wrapping_sub(prev)));
        prev = v;
    }
    out
}

fn decode_i64_deltas(encoded: &[u64]) -> Vec<i64> {
    let mut out = Vec::with_capacity(encoded.len());
    let mut prev = 0_i64;
    for &zz in encoded {
        let val = prev.wrapping_add(zigzag_decode(zz));
        out.push(val);
        prev = val;
    }
    out
}

fn write_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v & 0x7f) as u8) | 0x80);
        v >>= 7;
    }
    out.push((v & 0x7f) as u8);
}

fn read_varint(cur: &mut &[u8]) -> Result<u64, ObjectError> {
    let mut shift = 0_u32;
    let mut acc = 0_u64;
    while let Some((&b, rest)) = cur.split_first() {
        *cur = rest;
        if shift >= 64 {
            return Err(ObjectError::Layout("varint overflow".into()));
        }
        acc |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(acc);
        }
        shift += 7;
    }
    Err(ObjectError::Truncated)
}

fn write_f64_slice(vals: &[f64], out: &mut Vec<u8>) {
    write_varint(vals.len() as u64, out);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn read_f64_slice(cur: &mut &[u8], budget: &DecodeBudget) -> Result<Vec<f64>, ObjectError> {
    let len = usize::try_from(read_varint(cur)?)
        .map_err(|_| ObjectError::Limit("f64 slice len overflow"))?;
    let byte_len = len
        .checked_mul(8)
        .ok_or(ObjectError::Limit("f64 slice bytes overflow"))?;
    if cur.len() < byte_len {
        return Err(ObjectError::Truncated);
    }
    budget.take(byte_len)?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let (head, rest) = cur.split_at(8);
        *cur = rest;
        let mut buf = [0_u8; 8];
        buf.copy_from_slice(head);
        out.push(f64::from_le_bytes(buf));
    }
    Ok(out)
}

fn write_u64_slice(vals: &[u64], out: &mut Vec<u8>) {
    write_varint(vals.len() as u64, out);
    for &v in vals {
        write_varint(v, out);
    }
}

fn read_u64_slice(cur: &mut &[u8], budget: &DecodeBudget) -> Result<Vec<u64>, ObjectError> {
    let len = usize::try_from(read_varint(cur)?)
        .map_err(|_| ObjectError::Limit("u64 slice len overflow"))?;
    budget.take(len.saturating_mul(8))?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push(read_varint(cur)?);
    }
    Ok(out)
}

fn write_kv_map<'a>(
    map: &'a BTreeMap<String, String>,
    strs: &mut StringTableBuilder<'a>,
    out: &mut Vec<u8>,
) {
    write_varint(map.len() as u64, out);
    for (k, v) in map {
        write_varint(u64::from(strs.intern(k)), out);
        write_varint(u64::from(strs.intern(v)), out);
    }
}

fn read_kv_map(
    cur: &mut &[u8],
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<BTreeMap<String, String>, ObjectError> {
    let len = usize::try_from(read_varint(cur)?)
        .map_err(|_| ObjectError::Limit("kv map len overflow"))?;
    budget.take(len.saturating_mul(32))?;
    let mut map = BTreeMap::new();
    for _ in 0..len {
        let kid = u32::try_from(read_varint(cur)?)
            .map_err(|_| ObjectError::Layout("kv key id overflow".into()))?;
        let vid = u32::try_from(read_varint(cur)?)
            .map_err(|_| ObjectError::Layout("kv val id overflow".into()))?;
        map.insert(strs.get(kid)?.to_owned(), strs.get(vid)?.to_owned());
    }
    Ok(map)
}

/// Default compression level helper for telemetry sections.
#[must_use]
pub const fn default_telemetry_zstd_level() -> i32 {
    DEFAULT_ZSTD_LEVEL
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::ObjectReader;

    #[test]
    fn logs_traces_metrics_round_trip_in_multipart_post() {
        let mut logs = LogsChunk {
            meta: TelemetryMeta {
                agent: 7,
                number: 1,
                start_ns: 1_000,
                end_ns: 2_000,
                policy: 3,
                rules: "default".into(),
                sanitizer_counts: vec![SanitizerCountRow {
                    rule: "tokens".into(),
                    field: 10,
                    fired: 2,
                }],
            },
            records: vec![LogRecord {
                ts_ns: 1_500,
                observed_ts_ns: 1_510,
                trace_id: [0xAB; 16],
                span_id: 42,
                pid: 100,
                tid: 101,
                severity: 17,
                severity_text: "ERROR".into(),
                event: "oom_kill".into(),
                body: "connection refused".into(),
                service: "checkout".into(),
                env: "prod".into(),
                version: "v2".into(),
                process: "checkout".into(),
                container: "checkout".into(),
                namespace: "shop".into(),
                scope: "app".into(),
                resource: BTreeMap::from([("k8s.pod.name".into(), "checkout-0".into())]),
                attrs: BTreeMap::from([("user.id".into(), "8812".into())]),
            }],
        };
        let trunc = logs.enforce_limits();
        assert_eq!(trunc.total(), 0);

        let traces = TracesChunk {
            meta: TelemetryMeta {
                agent: 7,
                number: 1,
                start_ns: 1_000,
                end_ns: 2_000,
                policy: 3,
                rules: "default".into(),
                sanitizer_counts: Vec::new(),
            },
            spans: vec![SpanRecord {
                ts_ns: 1_200,
                duration_ns: 50_000_000,
                trace_id: [0xAB; 16],
                span_id: 42,
                parent_span_id: 1,
                pid: 100,
                tid: 101,
                name: "POST /orders".into(),
                kind: 2,
                status: 1,
                status_message: String::new(),
                service: "checkout".into(),
                env: "prod".into(),
                version: "v2".into(),
                process: "checkout".into(),
                container: "checkout".into(),
                namespace: "shop".into(),
                scope: "http".into(),
                resource: BTreeMap::from([("k8s.pod.name".into(), "checkout-0".into())]),
                attrs: BTreeMap::from([("http.status_code".into(), "200".into())]),
                events: vec![SpanEventRecord {
                    ts_ns: 1_250,
                    name: "db.query".into(),
                    attrs: BTreeMap::from([("rows".into(), "5".into())]),
                }],
                links: vec![SpanLinkRecord {
                    trace_id: [0xCD; 16],
                    span_id: 99,
                    attrs: BTreeMap::from([("link.kind".into(), "retry".into())]),
                }],
            }],
        };

        let s_hash = compute_series_hash(
            "http_requests_total",
            "api",
            "prod",
            "v1",
            7,
            101,
            "counter",
            &[],
            &BTreeMap::new(),
            &BTreeMap::from([("code".into(), "200".into())]),
        );
        assert!(s_hash > 0);

        let metrics = MetricsChunk {
            meta: TelemetryMeta {
                agent: 7,
                number: 1,
                start_ns: 1_000,
                end_ns: 2_000,
                policy: 3,
                rules: "default".into(),
                sanitizer_counts: Vec::new(),
            },
            series: vec![MetricSeriesRecord {
                series: s_hash,
                metric: "http_requests_total".into(),
                service: "api".into(),
                env: "prod".into(),
                version: "v1".into(),
                process: "api".into(),
                container: "api".into(),
                namespace: "shop".into(),
                kind: "counter".into(),
                unit: "1".into(),
                temporality: 2,
                monotonic: true,
                bounds: Vec::new(),
                resource: BTreeMap::new(),
                attrs: BTreeMap::from([("code".into(), "200".into())]),
            }],
            points: vec![MetricPointRecord {
                series: s_hash,
                metric: "http_requests_total".into(),
                ts_ms: 1_796_990_000_000,
                value: 120.0,
                increase: 15.0,
            }],
            histograms: vec![MetricHistogramRecord {
                series: s_hash,
                metric: "http.server.request.duration".into(),
                ts_ms: 1_796_990_000_000,
                count_increase: 10,
                sum_increase: 2.5,
                scale: i8::MIN,
                bounds: vec![0.1, 0.5, 1.0],
                counts_increase: vec![5, 3, 2, 0],
                zero_count_increase: 0,
                positive_offset: 0,
                negative_offset: 0,
                negative_counts_increase: Vec::new(),
            }],
        };

        let log_secs = encode_logs_sections(&logs, 1, DEFAULT_ZSTD_LEVEL).unwrap();
        let trace_secs = encode_traces_sections(&traces, 1, DEFAULT_ZSTD_LEVEL).unwrap();
        let metric_secs = encode_metrics_sections(&metrics, 1, DEFAULT_ZSTD_LEVEL).unwrap();

        let post = encode_multipart_post(
            1,
            2,
            7,
            2_000,
            &[
                MultipartPart {
                    signal: Signal::Logs,
                    starts_at: 1_000,
                    ends_at: 2_000,
                    sections: log_secs,
                },
                MultipartPart {
                    signal: Signal::Traces,
                    starts_at: 1_000,
                    ends_at: 2_000,
                    sections: trace_secs,
                },
                MultipartPart {
                    signal: Signal::Metrics,
                    starts_at: 1_000,
                    ends_at: 2_000,
                    sections: metric_secs,
                },
            ],
        )
        .unwrap();

        let reader = ObjectReader::open(&post).unwrap();
        assert_eq!(reader.parts().len(), 3);
        assert_eq!(reader.parts()[0].signal, Signal::Logs);
        assert_eq!(reader.parts()[1].signal, Signal::Traces);
        assert_eq!(reader.parts()[2].signal, Signal::Metrics);

        let dec_logs = decode_logs_sections(&reader.part_sections(0, None).unwrap()).unwrap();
        let dec_traces = decode_traces_sections(&reader.part_sections(1, None).unwrap()).unwrap();
        let dec_metrics = decode_metrics_sections(&reader.part_sections(2, None).unwrap()).unwrap();
        assert_eq!(dec_logs, logs);
        assert_eq!(dec_traces, traces);
        assert_eq!(dec_metrics, metrics);
    }

    #[test]
    fn hard_limits_truncate_body_and_attrs() {
        let mut attrs = BTreeMap::new();
        for i in 0..150 {
            attrs.insert(format!("k{i:03}"), "x".repeat(MAX_ATTR_VALUE_BYTES + 10));
        }
        let mut chunk = LogsChunk {
            meta: TelemetryMeta::default(),
            records: vec![LogRecord {
                body: "a".repeat(MAX_LOG_BODY_BYTES + 100),
                attrs,
                ..LogRecord::default()
            }],
        };
        let trunc = chunk.enforce_limits();
        assert_eq!(trunc.log_bodies, 1);
        assert_eq!(trunc.attr_entries, 22);
        assert_eq!(trunc.attr_values, 128);
        assert_eq!(chunk.records[0].body.len(), MAX_LOG_BODY_BYTES);
        assert_eq!(chunk.records[0].attrs.len(), MAX_ATTRS_PER_RECORD);
        assert!(
            chunk.records[0]
                .attrs
                .values()
                .all(|v| v.len() == MAX_ATTR_VALUE_BYTES)
        );
    }
}
