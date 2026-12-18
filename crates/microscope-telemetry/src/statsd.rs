//! `StatsD` and `DogStatsD` line-protocol parser, 10-second aggregator, and
//! UDP / Unix-domain-socket (with kernel `SCM_CREDENTIALS`) listeners.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{BuildHasherDefault, Hasher},
    net::{IpAddr, SocketAddr},
    os::unix::net::UnixDatagram as StdUnixDatagram,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{io::IoSliceMut, os::fd::AsRawFd as _};

use nix::sys::socket::{setsockopt, sockopt::RcvBuf};
#[cfg(target_os = "linux")]
use nix::{
    cmsg_space,
    sys::socket::{
        ControlMessageOwned, MsgFlags, SockaddrStorage, UnixCredentials, recvmsg,
        sockopt::{PassCred, RxqOvfl},
    },
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
};

use super::normalizer::{
    MetricKindTag, RawHistogram, RawMetric, RawSenderContext, TelemetryEvent, TelemetryStats,
};

/// Default explicit histogram bounds (ms for timers, generic powers for histograms/distributions).
pub const DEFAULT_STATSD_BOUNDS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0,
    1000.0, 2500.0, 5000.0, 10000.0,
];

const MAX_PACKET_BYTES: usize = 65_536;
const MAX_TAGS_PER_METRIC: usize = 64;
const MAX_AGG_SERIES: usize = 50_000;

/// Pod metadata resolved from a UDP source IP on Kubernetes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodIdentity {
    pub namespace: String,
    pub pod: String,
    pub container: String,
    pub service: String,
    pub project: Option<String>,
}

/// Shared pod IP -> identity map updated by the node-scoped K8s pod watcher.
pub type PodIpMap = Arc<RwLock<BTreeMap<IpAddr, PodIdentity>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsdKind {
    Counter,
    Gauge,
    Timer,
    Histogram,
    Distribution,
    Set,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedStatsdMetric<'a> {
    pub name: &'a str,
    pub value: f64,
    pub signed_delta: bool,
    pub kind: StatsdKind,
    pub sample_rate: f64,
    pub tags: Vec<(&'a str, &'a str)>,
    pub raw_value: &'a str,
}

#[inline]
fn split_once_byte(s: &str, delim: u8) -> Option<(&str, &str)> {
    let idx = s.as_bytes().iter().position(|&b| b == delim)?;
    Some((&s[..idx], &s[idx + 1..]))
}

/// Parses one StatsD/DogStatsD line into a reusable tag slice buffer (zero heap
/// allocations when `tags_out` already has capacity).
fn parse_statsd_line_with_tags<'a>(
    line: &'a str,
    tags_out: &mut Vec<(&'a str, &'a str)>,
) -> Option<(&'a str, f64, bool, StatsdKind, f64, &'a str)> {
    tags_out.clear();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && matches!(bytes[start], b' ' | b'\r' | b'\n') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b' ' | b'\r' | b'\n') {
        end -= 1;
    }
    if start >= end {
        return None;
    }
    let line = &line[start..end];
    let (name, rest) = split_once_byte(line, b':')?;
    if name.is_empty() || name.len() > 512 {
        return None;
    }
    let (raw_value, after_val) = split_once_byte(rest, b'|')?;
    let (raw_type, mut tail) = match split_once_byte(after_val, b'|') {
        Some((t, r)) => (t, Some(r)),
        None => (after_val, None),
    };
    let kind = match raw_type {
        "c" => StatsdKind::Counter,
        "g" => StatsdKind::Gauge,
        "ms" => StatsdKind::Timer,
        "h" => StatsdKind::Histogram,
        "d" => StatsdKind::Distribution,
        "s" => StatsdKind::Set,
        _ => return None,
    };

    let (signed_delta, value) = if kind == StatsdKind::Set {
        (false, 0.0)
    } else {
        let first_b = *raw_value.as_bytes().first()?;
        let signed = first_b == b'+' || first_b == b'-';
        let v = raw_value.parse::<f64>().ok()?;
        if !v.is_finite() {
            return None;
        }
        (signed, v)
    };

    let mut sample_rate = 1.0_f64;
    while let Some(rem) = tail {
        let (field, next_tail) = match split_once_byte(rem, b'|') {
            Some((f, r)) => (f, Some(r)),
            None => (rem, None),
        };
        tail = next_tail;
        let fb = field.as_bytes();
        if fb.first() == Some(&b'@') {
            if let Ok(r) = field[1..].parse::<f64>()
                && r.is_finite()
                && r > 0.0
                && r <= 1.0
            {
                sample_rate = r;
            }
        } else if fb.first() == Some(&b'#') {
            let mut tag_rem = &field[1..];
            let mut count = 0usize;
            while count < MAX_TAGS_PER_METRIC {
                let (raw_tag, next) = match split_once_byte(tag_rem, b',') {
                    Some((t, r)) => (t, Some(r)),
                    None => (tag_rem, None),
                };
                let tag = raw_tag.trim_ascii();
                if !tag.is_empty() {
                    if let Some((k, v)) = split_once_byte(tag, b':') {
                        if !k.is_empty() {
                            tags_out.push((k, v));
                        }
                    } else {
                        tags_out.push((tag, "true"));
                    }
                    count += 1;
                }
                match next {
                    Some(n) => tag_rem = n,
                    None => break,
                }
            }
        }
    }
    Some((name, value, signed_delta, kind, sample_rate, raw_value))
}

/// Parses one StatsD/DogStatsD line (`name:value|type[|@rate][|#k:v,...]`).
#[must_use]
pub fn parse_statsd_line(line: &str) -> Option<ParsedStatsdMetric<'_>> {
    let mut tags = Vec::new();
    let (name, value, signed_delta, kind, sample_rate, raw_value) =
        parse_statsd_line_with_tags(line, &mut tags)?;
    Some(ParsedStatsdMetric {
        name,
        value,
        signed_delta,
        kind,
        sample_rate,
        tags,
        raw_value,
    })
}

/// Parses a newline-delimited StatsD/DogStatsD datagram into metrics.
#[must_use]
pub fn parse_statsd_packet(packet: &[u8]) -> Vec<ParsedStatsdMetric<'_>> {
    if packet.len() > MAX_PACKET_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(packet) else {
        return Vec::new();
    };
    text.lines().filter_map(parse_statsd_line).collect()
}

/// Pass-through hasher for already-hashed `u64` series fingerprints.
#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3) ^ u64::from(b);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<IdentityU64Hasher>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AggBucketKind {
    Counter = 1,
    Gauge = 2,
    Histogram = 3,
    Set = 4,
}

impl AggBucketKind {
    const fn from_statsd(kind: StatsdKind) -> Self {
        match kind {
            StatsdKind::Counter => Self::Counter,
            StatsdKind::Gauge => Self::Gauge,
            StatsdKind::Timer | StatsdKind::Histogram | StatsdKind::Distribution => Self::Histogram,
            StatsdKind::Set => Self::Set,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AggKey {
    bucket: AggBucketKind,
    name: String,
    /// Sorted, deduplicated `(key, value)` tag pairs.
    labels: Vec<(String, String)>,
    pid: Option<u32>,
    pod: Option<String>,
    namespace: Option<String>,
}

impl AggKey {
    fn matches_borrowed(
        &self,
        bucket: AggBucketKind,
        name: &str,
        sorted_tags: &[(&str, &str)],
        pid: Option<u32>,
        pod: Option<&str>,
        namespace: Option<&str>,
    ) -> bool {
        if self.bucket != bucket
            || self.pid != pid
            || self.name != name
            || self.pod.as_deref() != pod
            || self.namespace.as_deref() != namespace
            || self.labels.len() != sorted_tags.len()
        {
            return false;
        }
        self.labels
            .iter()
            .zip(sorted_tags.iter())
            .all(|((lk, lv), &(tk, tv))| lk == tk && lv == tv)
    }
}

fn canonicalize_tags<'a>(tags: &mut Vec<(&'a str, &'a str)>) {
    let n = tags.len();
    if n <= 1 {
        return;
    }
    // Stable, zero-allocation insertion sort (tags per metric is tiny, <= 64).
    for i in 1..n {
        let cur = tags[i];
        let mut j = i;
        while j > 0 && tags[j - 1].0 > cur.0 {
            tags[j] = tags[j - 1];
            j -= 1;
        }
        tags[j] = cur;
    }
    // Deduplicate equal keys, keeping the last value (matching BTreeMap::insert).
    let mut write = 0usize;
    for read in 0..n {
        let pair = tags[read];
        if write > 0 && tags[write - 1].0 == pair.0 {
            tags[write - 1].1 = pair.1;
        } else {
            tags[write] = pair;
            write += 1;
        }
    }
    tags.truncate(write);
}

#[inline]
const fn mix_u64(mut h: u64, v: u64) -> u64 {
    h ^= v;
    h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^ (h >> 30)
}

#[inline]
fn mix_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &c in chunks {
        h = mix_u64(h, u64::from_le_bytes(c));
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        h = mix_u64(h, tail ^ (rem.len() as u64));
    }
    mix_u64(h, bytes.len() as u64)
}

fn hash_agg_key(
    bucket: AggBucketKind,
    name: &str,
    sorted_tags: &[(&str, &str)],
    pid: Option<u32>,
    pod: Option<&str>,
    namespace: Option<&str>,
) -> u64 {
    let mut h = mix_u64(0x517c_c1b7_2722_0a95, bucket as u64);
    h = mix_bytes(h, name.as_bytes());
    if let Some(p) = pid {
        h = mix_u64(h, u64::from(p));
    }
    if let Some(p) = pod {
        h = mix_bytes(h, p.as_bytes());
    }
    if let Some(ns) = namespace {
        h = mix_bytes(h, ns.as_bytes());
    }
    for &(k, v) in sorted_tags {
        h = mix_bytes(h, k.as_bytes());
        h = mix_bytes(h, v.as_bytes());
    }
    h
}

#[derive(Clone, Debug)]
struct HistAcc {
    count: u64,
    sum: f64,
    counts: Vec<u64>,
}

impl HistAcc {
    fn new() -> Self {
        Self {
            count: 0,
            sum: 0.0,
            counts: vec![0; DEFAULT_STATSD_BOUNDS.len() + 1],
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn record(&mut self, value: f64, weight: u64) {
        let w = weight.max(1);
        self.count = self.count.saturating_add(w);
        self.sum = value.mul_add(w as f64, self.sum);
        let idx = DEFAULT_STATSD_BOUNDS
            .iter()
            .position(|&b| value <= b)
            .unwrap_or(DEFAULT_STATSD_BOUNDS.len());
        if let Some(slot) = self.counts.get_mut(idx) {
            *slot = slot.saturating_add(w);
        }
    }
}

#[derive(Clone, Debug)]
enum AggValue {
    Counter(f64),
    Gauge(f64),
    Histogram(HistAcc, &'static str),
    Set(BTreeSet<String>),
}

#[derive(Clone, Debug)]
struct AggEntry {
    key: AggKey,
    value: AggValue,
}

/// 10-second in-memory `StatsD` aggregator (counters summed, gauges last-value,
/// timers/histograms/distributions bucketed into explicit histograms).
///
/// Uses an indexed `Vec` plus a zero-allocation borrowed hash lookup so hot
/// packets matching existing series perform zero heap allocations, while
/// `flush()` iterates deterministically over the `Vec`.
#[derive(Debug, Default)]
pub struct StatsdAggregator {
    entries: Vec<AggEntry>,
    index: FastU64Map<Vec<usize>>,
    max_series: usize,
    dropped: u64,
}

impl StatsdAggregator {
    #[must_use]
    pub fn new(max_series: usize) -> Self {
        Self {
            max_series: max_series.max(1),
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn total_series(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Parses and ingests an entire newline-delimited `StatsD` datagram using a
    /// single reused tag scratch buffer (zero heap allocations for existing series).
    pub fn ingest_packet(&mut self, packet: &[u8], pid: Option<u32>, pod: Option<&PodIdentity>) {
        if packet.len() > MAX_PACKET_BYTES {
            return;
        }
        let Ok(text) = std::str::from_utf8(packet) else {
            return;
        };
        let mut tags_buf: Vec<(&str, &str)> = Vec::with_capacity(8);
        for line in text.lines() {
            if let Some((name, value, signed_delta, kind, sample_rate, raw_value)) =
                parse_statsd_line_with_tags(line, &mut tags_buf)
            {
                self.ingest_parts(
                    name,
                    value,
                    signed_delta,
                    kind,
                    sample_rate,
                    raw_value,
                    &mut tags_buf,
                    pid,
                    pod,
                );
            }
        }
    }

    /// Ingests one parsed `StatsD` metric into the current aggregation window.
    pub fn ingest(
        &mut self,
        m: &ParsedStatsdMetric<'_>,
        pid: Option<u32>,
        pod: Option<&PodIdentity>,
    ) {
        let mut tags_buf = m.tags.clone();
        self.ingest_parts(
            m.name,
            m.value,
            m.signed_delta,
            m.kind,
            m.sample_rate,
            m.raw_value,
            &mut tags_buf,
            pid,
            pod,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_parts<'a>(
        &mut self,
        name: &'a str,
        value: f64,
        signed_delta: bool,
        kind: StatsdKind,
        sample_rate: f64,
        raw_value: &'a str,
        tags_buf: &mut Vec<(&'a str, &'a str)>,
        pid: Option<u32>,
        pod: Option<&PodIdentity>,
    ) {
        canonicalize_tags(tags_buf);
        let bucket = AggBucketKind::from_statsd(kind);
        let pod_name = pod.map(|p| p.pod.as_str());
        let ns_name = pod.map(|p| p.namespace.as_str());
        let hash = hash_agg_key(bucket, name, tags_buf, pid, pod_name, ns_name);

        let existing_idx = self.index.get(&hash).and_then(|slots| {
            slots.iter().copied().find(|&idx| {
                self.entries[idx]
                    .key
                    .matches_borrowed(bucket, name, tags_buf, pid, pod_name, ns_name)
            })
        });

        let idx = if let Some(idx) = existing_idx {
            idx
        } else {
            if self.entries.len() >= self.max_series {
                self.dropped = self.dropped.saturating_add(1);
                return;
            }
            let key = AggKey {
                bucket,
                name: name.to_owned(),
                labels: tags_buf
                    .iter()
                    .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
                pid,
                pod: pod_name.map(str::to_owned),
                namespace: ns_name.map(str::to_owned),
            };
            let initial = match kind {
                StatsdKind::Counter => AggValue::Counter(0.0),
                StatsdKind::Gauge => AggValue::Gauge(0.0),
                StatsdKind::Timer => AggValue::Histogram(HistAcc::new(), "ms"),
                StatsdKind::Histogram | StatsdKind::Distribution => {
                    AggValue::Histogram(HistAcc::new(), "")
                }
                StatsdKind::Set => AggValue::Set(BTreeSet::new()),
            };
            let new_idx = self.entries.len();
            self.entries.push(AggEntry {
                key,
                value: initial,
            });
            self.index.entry(hash).or_default().push(new_idx);
            new_idx
        };

        match &mut self.entries[idx].value {
            AggValue::Counter(acc) => {
                *acc += value / sample_rate;
            }
            AggValue::Gauge(acc) => {
                if signed_delta {
                    *acc += value;
                } else {
                    *acc = value;
                }
            }
            AggValue::Histogram(acc, _) => {
                let weight = if sample_rate < 1.0 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    {
                        (1.0 / sample_rate).round().max(1.0) as u64
                    }
                } else {
                    1
                };
                acc.record(value, weight);
            }
            AggValue::Set(set) => {
                if set.len() < 4096 && !set.contains(raw_value) {
                    set.insert(raw_value.to_owned());
                }
            }
        }
    }

    /// Flushes all accumulated metrics into `TelemetryEvent`s at timestamp `ts_ns`.
    pub fn flush(&mut self, ts_ns: i64) -> Vec<TelemetryEvent> {
        let entries = std::mem::take(&mut self.entries);
        self.index.clear();
        let mut out = Vec::with_capacity(entries.len());

        for entry in entries {
            let (sender, labels) = split_sender_context(entry.key);
            match entry.value {
                AggValue::Counter(delta) => {
                    out.push(TelemetryEvent::Metric(RawMetric {
                        ts_ns,
                        start_ts_ns: 0,
                        name: sender.metric_name,
                        kind: MetricKindTag::Counter,
                        unit: String::new(),
                        is_delta: true,
                        monotonic: true,
                        value: delta,
                        labels,
                        sender: sender.ctx,
                    }));
                }
                AggValue::Gauge(value) => {
                    out.push(TelemetryEvent::Metric(RawMetric {
                        ts_ns,
                        start_ts_ns: 0,
                        name: sender.metric_name,
                        kind: MetricKindTag::Gauge,
                        unit: String::new(),
                        is_delta: false,
                        monotonic: false,
                        value,
                        labels,
                        sender: sender.ctx,
                    }));
                }
                AggValue::Histogram(acc, unit) => {
                    out.push(TelemetryEvent::Histogram(RawHistogram {
                        ts_ns,
                        start_ts_ns: 0,
                        name: sender.metric_name,
                        unit: unit.to_owned(),
                        is_delta: true,
                        count: acc.count,
                        sum: acc.sum,
                        scale: i8::MIN,
                        bounds: DEFAULT_STATSD_BOUNDS.to_vec(),
                        counts: acc.counts,
                        zero_count: 0,
                        positive_offset: 0,
                        negative_offset: 0,
                        negative_counts: Vec::new(),
                        labels,
                        sender: sender.ctx,
                    }));
                }
                AggValue::Set(distinct) => {
                    #[allow(clippy::cast_precision_loss)]
                    let distinct_len = distinct.len() as f64;
                    out.push(TelemetryEvent::Metric(RawMetric {
                        ts_ns,
                        start_ts_ns: 0,
                        name: sender.metric_name,
                        kind: MetricKindTag::Gauge,
                        unit: String::new(),
                        is_delta: false,
                        monotonic: false,
                        value: distinct_len,
                        labels,
                        sender: sender.ctx,
                    }));
                }
            }
        }
        out
    }
}

struct SplitSender {
    metric_name: String,
    ctx: RawSenderContext,
}

fn split_sender_context(key: AggKey) -> (SplitSender, BTreeMap<String, String>) {
    let mut service = String::new();
    let mut env = String::new();
    let mut version = String::new();
    let mut project: Option<String> = None;
    let mut labels = BTreeMap::new();
    for (k, v) in key.labels {
        match k.as_str() {
            "service" => service = v,
            "env" => env = v,
            "version" => version = v,
            "microscope.project" => project = Some(v),
            "project" if project.is_none() => project = Some(v),
            _ => {
                labels.insert(k, v);
            }
        }
    }
    let mut resource = BTreeMap::new();
    if let Some(pod) = key.pod {
        resource.insert("k8s.pod.name".to_owned(), pod);
    }
    let ctx = RawSenderContext {
        project,
        service,
        env,
        version,
        namespace: key.namespace.unwrap_or_default(),
        pid: key.pid,
        kernel_verified_pid: key.pid.is_some(),
        resource,
        ..RawSenderContext::default()
    };
    (
        SplitSender {
            metric_name: key.name,
            ctx,
        },
        labels,
    )
}

/// Runs the `StatsD` UDP listener on `bind_addr`, aggregating every `flush_interval`.
pub async fn run_udp_listener(
    bind_addr: SocketAddr,
    flush_interval: Duration,
    pod_ips: PodIpMap,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    mut stop: watch::Receiver<bool>,
) -> anyhow::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let socket = UdpSocket::bind(bind_addr).await?;
    // Linux doubles SO_RCVBUF. At 960 bytes per datagram, 6 MiB covers 131 ms at 50k/s.
    // macOS caps SO_RCVBUF below 3 MiB by default (kern.ipc.maxsockbuf), so treat as best-effort.
    #[cfg(target_os = "linux")]
    {
        setsockopt(&socket, RcvBuf, &(3 * 1024 * 1024))?;
        setsockopt(&socket, RxqOvfl, &1)?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = setsockopt(&socket, RcvBuf, &(3 * 1024 * 1024));
    }
    let local_addr = socket.local_addr()?;
    let task = tokio::spawn(async move {
        let mut dropped = 0_u32;
        let mut buf = vec![0_u8; MAX_PACKET_BYTES];
        let mut agg = StatsdAggregator::new(MAX_AGG_SERIES);
        let mut tick = tokio::time::interval(flush_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        break;
                    }
                }
                res = socket.async_io(tokio::io::Interest::READABLE, || recv_udp(&socket, &mut buf)) => {
                    let Ok((len, peer, overflow)) = res else {
                        stats.record_drop("statsd", "receive_error", 1);
                        continue;
                    };
                    if let Some(total) = overflow {
                        stats.record_drop("statsd", "socket_overflow", u64::from(total.wrapping_sub(dropped)));
                        dropped = total;
                    }
                    let pod = pod_ips.read().ok().and_then(|m| m.get(&peer).cloned());
                    agg.ingest_packet(&buf[..len], None, pod.as_ref());
                }
                _ = tick.tick() => {
                    flush_into_channel(&mut agg, &tx, &stats);
                }
            }
        }
        flush_into_channel(&mut agg, &tx, &stats);
    });
    Ok((local_addr, task))
}

#[cfg(target_os = "linux")]
fn recv_udp(socket: &UdpSocket, buf: &mut [u8]) -> std::io::Result<(usize, IpAddr, Option<u32>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let mut control = cmsg_space!(u32);
    let msg = recvmsg::<SockaddrStorage>(
        socket.as_raw_fd(),
        &mut iov,
        Some(&mut control),
        MsgFlags::empty(),
    )?;
    let peer = msg
        .address
        .and_then(|addr| {
            addr.as_sockaddr_in()
                .map(|a| IpAddr::V4(a.ip()))
                .or_else(|| addr.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip())))
        })
        .ok_or_else(|| std::io::Error::other("missing UDP peer"))?;
    let overflow = msg.cmsgs()?.find_map(|msg| match msg {
        ControlMessageOwned::RxqOvfl(n) => Some(n),
        _ => None,
    });
    Ok((msg.bytes, peer, overflow))
}

#[cfg(not(target_os = "linux"))]
fn recv_udp(socket: &UdpSocket, buf: &mut [u8]) -> std::io::Result<(usize, IpAddr, Option<u32>)> {
    let (len, peer) = socket.try_recv_from(buf)?;
    Ok((len, peer.ip(), None))
}

/// Reads a single datagram + kernel-verified `SCM_CREDENTIALS` PID (on Linux)
/// from a non-blocking Unix datagram socket.
#[cfg(target_os = "linux")]
pub fn recv_uds_with_cred(
    sock: &StdUnixDatagram,
    buf: &mut [u8],
) -> std::io::Result<(usize, Option<u32>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let mut cmsg_buf = cmsg_space!(UnixCredentials);
    let msg = recvmsg::<SockaddrStorage>(
        sock.as_raw_fd(),
        &mut iov,
        Some(&mut cmsg_buf),
        MsgFlags::empty(),
    )
    .map_err(std::io::Error::from)?;
    let mut pid = None;
    if let Ok(cmsgs) = msg.cmsgs() {
        for cmsg in cmsgs {
            if let ControlMessageOwned::ScmCredentials(cred) = cmsg {
                pid = u32::try_from(cred.pid()).ok();
            }
        }
    }
    Ok((msg.bytes, pid))
}

/// Reads a single datagram from a Unix datagram socket (no `SCM_CREDENTIALS` on non-Linux).
#[cfg(not(target_os = "linux"))]
pub fn recv_uds_with_cred(
    sock: &StdUnixDatagram,
    buf: &mut [u8],
) -> std::io::Result<(usize, Option<u32>)> {
    let bytes = sock.recv(buf)?;
    Ok((bytes, None))
}

/// Binds a Unix datagram socket (with `SO_PASSCRED` enabled on Linux) and
/// spawns a reader thread feeding the 10s `StatsD` aggregator.
pub fn spawn_uds_listener(
    path: &Path,
    flush_interval: Duration,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let sock = StdUnixDatagram::bind(path)?;
    #[cfg(target_os = "linux")]
    setsockopt(&sock, PassCred, &true)?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;

    let handle = std::thread::Builder::new()
        .name("microscope-statsd-uds".to_owned())
        .spawn(move || {
            let mut buf = vec![0_u8; MAX_PACKET_BYTES];
            let mut agg = StatsdAggregator::new(MAX_AGG_SERIES);
            let mut last_flush = std::time::Instant::now();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                match recv_uds_with_cred(&sock, &mut buf) {
                    Ok((len, pid)) => {
                        agg.ingest_packet(&buf[..len], pid, None);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                if last_flush.elapsed() >= flush_interval {
                    flush_into_channel(&mut agg, &tx, &stats);
                    last_flush = std::time::Instant::now();
                }
            }
            flush_into_channel(&mut agg, &tx, &stats);
        })?;
    Ok(handle)
}

fn flush_into_channel(
    agg: &mut StatsdAggregator,
    tx: &mpsc::Sender<TelemetryEvent>,
    stats: &TelemetryStats,
) {
    let now_ns = super::normalizer::unix_now_ns();
    for ev in agg.flush(now_ns) {
        if tx.try_send(ev).is_err() {
            stats.record_drop("statsd", "queue_full", 1);
        }
    }
}

/// Fuzz entry point for `StatsD` / `DogStatsD` packet parsing and aggregation.
pub fn fuzz_statsd_packet(data: &[u8]) {
    let mut agg = StatsdAggregator::new(256);
    for m in parse_statsd_packet(data) {
        agg.ingest(&m, Some(1234), None);
    }
    let _ = agg.flush(1_700_000_000_000_000_000);
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn parses_dogstatsd_counters_gauges_timers_and_tags() {
        let pkt = b"http.requests:3|c|@0.5|#service:api,env:prod,code:200\n\
                    mem.used:100|g\n\
                    mem.used:+25|g\n\
                    req.latency:42.5|ms|#service:api\n\
                    users.seen:alice|s\n\
                    users.seen:bob|s\n\
                    users.seen:alice|s\n";
        let metrics = parse_statsd_packet(pkt);
        assert_eq!(metrics.len(), 7);
        let mut agg = StatsdAggregator::new(100);
        for m in &metrics {
            agg.ingest(m, Some(999), None);
        }
        let events = agg.flush(1_000);
        assert_eq!(events.len(), 4);

        let counter = events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Metric(m) if m.name == "http.requests" => Some(m),
                _ => None,
            })
            .unwrap();
        assert_eq!(counter.value, 6.0);
        assert_eq!(counter.sender.service, "api");
        assert_eq!(counter.sender.env, "prod");
        assert_eq!(counter.sender.pid, Some(999));
        assert!(counter.sender.kernel_verified_pid);

        let gauge = events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Metric(m) if m.name == "mem.used" => Some(m),
                _ => None,
            })
            .unwrap();
        assert_eq!(gauge.value, 125.0);

        let hist = events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Histogram(h) if h.name == "req.latency" => Some(h),
                _ => None,
            })
            .unwrap();
        assert_eq!(hist.count, 1);
        assert_eq!(hist.sum, 42.5);
        assert_eq!(hist.unit, "ms");

        let set = events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Metric(m) if m.name == "users.seen" => Some(m),
                _ => None,
            })
            .unwrap();
        assert_eq!(set.value, 2.0);
    }

    #[test]
    fn uds_receives_kernel_verified_pid_via_scm_credentials() {
        let dir = crate::scratch::Scratch::new();
        let sock_path = dir.path().join("dogstatsd.sock");
        let srv = StdUnixDatagram::bind(&sock_path).unwrap();
        #[cfg(target_os = "linux")]
        setsockopt(&srv, PassCred, &true).unwrap();

        let cli = StdUnixDatagram::unbound().unwrap();
        cli.send_to(b"jobs.done:1|c|#service:worker", &sock_path)
            .unwrap();

        let mut buf = [0_u8; 1024];
        let (n, pid) = recv_uds_with_cred(&srv, &mut buf).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(pid, Some(std::process::id()));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(pid, None);
        let parsed = parse_statsd_packet(&buf[..n]);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "jobs.done");
    }
}
