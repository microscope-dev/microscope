//! Columnar wire format (`USCOPEOB v2` sections `40..=64`) for logs, traces, and metrics.
//!
//! Includes deterministic SHA-256 series hashing, per-record truncation enforcement,
//! and multi-signal `USCOPEOB v2` post assembly.

use std::collections::BTreeMap;

use foldhash::HashMap;
use serde::{Deserialize, Serialize};

use super::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionReader, SectionWriter, WHOLE_SECTION_GROUP,
    zigzag_decode, zigzag_encode,
};
use super::tables::{SanitizerCountRow, TABLE_VERSION};
use super::{
    DEFAULT_ZSTD_LEVEL, EncodedSection, MAX_TOTAL_ROWS, ObjectError, ObjectKind, ObjectLevel,
    ObjectWriter, PartKind, PartSpecRef, RawSection, SectionKind, Signal, TimeUnit,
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
#[expect(
    clippy::too_many_arguments,
    reason = "public series hash API accepts all canonical identity fields directly"
)]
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
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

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

    #[expect(
        clippy::many_single_char_names,
        reason = "RFC 6234 SHA-256 working variables a..h"
    )]
    fn compress_block(h: &mut [u32; 8], chunk: &[u8; 64]) {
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
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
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

    fn finish(self) -> [u8; 32] {
        // Pure-Rust RFC 6234 SHA-256 for wasm32 builds without aws-lc-rs.
        let mut h: [u32; 8] = [
            0x6a09_e667,
            0xbb67_ae85,
            0x3c6e_f372,
            0xa54f_f53a,
            0x510e_527f,
            0x9b05_688c,
            0x1f83_d9ab,
            0x5be0_cd19,
        ];
        let mut msg = self.0;
        let bit_len = (msg.len() as u64).wrapping_mul(8);
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.as_chunks::<64>().0 {
            Self::compress_block(&mut h, chunk);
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

mod logs;
mod metrics;
#[cfg(test)]
mod tests;
mod traces;

pub use logs::{decode_logs_sections, decode_logs_sections_budgeted, encode_logs_sections};
pub use metrics::{
    decode_metrics_sections, decode_metrics_sections_budgeted, encode_metrics_sections,
};
pub use traces::{decode_traces_sections, decode_traces_sections_budgeted, encode_traces_sections};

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
