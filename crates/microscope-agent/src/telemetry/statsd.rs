//! `StatsD` and `DogStatsD` line-protocol parser, 10-second aggregator, and
//! UDP / Unix-domain-socket (with kernel `SCM_CREDENTIALS`) listeners.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::IoSliceMut,
    net::{IpAddr, SocketAddr},
    os::fd::AsRawFd as _,
    os::unix::net::UnixDatagram as StdUnixDatagram,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use nix::{
    cmsg_space,
    sys::socket::{
        ControlMessageOwned, MsgFlags, SockaddrStorage, UnixCredentials, recvmsg, setsockopt,
        sockopt::PassCred,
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

/// Parses one StatsD/DogStatsD line (`name:value|type[|@rate][|#k:v,...]`).
#[must_use]
pub fn parse_statsd_line(line: &str) -> Option<ParsedStatsdMetric<'_>> {
    let line = line.trim_matches(|c| c == '\r' || c == '\n' || c == ' ');
    if line.is_empty() {
        return None;
    }
    let (name, rest) = line.split_once(':')?;
    if name.is_empty() || name.len() > 512 {
        return None;
    }
    let mut parts = rest.split('|');
    let raw_value = parts.next()?;
    let raw_type = parts.next()?;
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
        let signed = raw_value.starts_with('+') || raw_value.starts_with('-');
        let v = raw_value.parse::<f64>().ok()?;
        if !v.is_finite() {
            return None;
        }
        (signed, v)
    };

    let mut sample_rate = 1.0_f64;
    let mut tags = Vec::new();
    for field in parts {
        if let Some(rate_str) = field.strip_prefix('@') {
            if let Ok(r) = rate_str.parse::<f64>()
                && r.is_finite()
                && r > 0.0
                && r <= 1.0
            {
                sample_rate = r;
            }
        } else if let Some(tag_str) = field.strip_prefix('#') {
            for tag in tag_str.split(',').take(MAX_TAGS_PER_METRIC) {
                let tag = tag.trim();
                if tag.is_empty() {
                    continue;
                }
                if let Some((k, v)) = tag.split_once(':') {
                    if !k.is_empty() {
                        tags.push((k, v));
                    }
                } else {
                    tags.push((tag, "true"));
                }
            }
        }
    }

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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AggKey {
    name: String,
    labels: BTreeMap<String, String>,
    pid: Option<u32>,
    pod: Option<String>,
    namespace: Option<String>,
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

/// 10-second in-memory `StatsD` aggregator (counters summed, gauges last-value,
/// timers/histograms/distributions bucketed into explicit histograms).
#[derive(Debug, Default)]
pub struct StatsdAggregator {
    counters: BTreeMap<AggKey, f64>,
    gauges: BTreeMap<AggKey, f64>,
    histograms: BTreeMap<AggKey, (HistAcc, &'static str)>,
    sets: BTreeMap<AggKey, BTreeSet<String>>,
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
    pub fn total_series(&self) -> usize {
        self.counters.len() + self.gauges.len() + self.histograms.len() + self.sets.len()
    }

    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Ingests one parsed `StatsD` metric into the current aggregation window.
    pub fn ingest(
        &mut self,
        m: &ParsedStatsdMetric<'_>,
        pid: Option<u32>,
        pod: Option<&PodIdentity>,
    ) {
        let mut labels = BTreeMap::new();
        for &(k, v) in &m.tags {
            labels.insert(k.to_owned(), v.to_owned());
        }
        let key = AggKey {
            name: m.name.to_owned(),
            labels,
            pid,
            pod: pod.map(|p| p.pod.clone()),
            namespace: pod.map(|p| p.namespace.clone()),
        };

        let at_cap = self.total_series() >= self.max_series;
        match m.kind {
            StatsdKind::Counter => {
                if !self.counters.contains_key(&key) && at_cap {
                    self.dropped = self.dropped.saturating_add(1);
                    return;
                }
                let scaled = m.value / m.sample_rate;
                *self.counters.entry(key).or_insert(0.0) += scaled;
            }
            StatsdKind::Gauge => {
                if !self.gauges.contains_key(&key) && at_cap {
                    self.dropped = self.dropped.saturating_add(1);
                    return;
                }
                let entry = self.gauges.entry(key).or_insert(0.0);
                if m.signed_delta {
                    *entry += m.value;
                } else {
                    *entry = m.value;
                }
            }
            StatsdKind::Timer | StatsdKind::Histogram | StatsdKind::Distribution => {
                if !self.histograms.contains_key(&key) && at_cap {
                    self.dropped = self.dropped.saturating_add(1);
                    return;
                }
                let unit = if m.kind == StatsdKind::Timer {
                    "ms"
                } else {
                    ""
                };
                let weight = if m.sample_rate < 1.0 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    {
                        (1.0 / m.sample_rate).round().max(1.0) as u64
                    }
                } else {
                    1
                };
                self.histograms
                    .entry(key)
                    .or_insert_with(|| (HistAcc::new(), unit))
                    .0
                    .record(m.value, weight);
            }
            StatsdKind::Set => {
                if !self.sets.contains_key(&key) && at_cap {
                    self.dropped = self.dropped.saturating_add(1);
                    return;
                }
                let set = self.sets.entry(key).or_default();
                if set.len() < 4096 {
                    set.insert(m.raw_value.to_owned());
                }
            }
        }
    }

    /// Flushes all accumulated metrics into `TelemetryEvent`s at timestamp `ts_ns`.
    pub fn flush(&mut self, ts_ns: i64) -> Vec<TelemetryEvent> {
        let mut out = Vec::with_capacity(self.total_series());

        for (key, delta) in std::mem::take(&mut self.counters) {
            let (sender, labels) = split_sender_context(key);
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
        for (key, value) in std::mem::take(&mut self.gauges) {
            let (sender, labels) = split_sender_context(key);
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
        for (key, (acc, unit)) in std::mem::take(&mut self.histograms) {
            let (sender, labels) = split_sender_context(key);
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
        for (key, distinct) in std::mem::take(&mut self.sets) {
            let (sender, labels) = split_sender_context(key);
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
        out
    }
}

struct SplitSender {
    metric_name: String,
    ctx: RawSenderContext,
}

fn split_sender_context(mut key: AggKey) -> (SplitSender, BTreeMap<String, String>) {
    let service = key.labels.remove("service").unwrap_or_default();
    let env = key.labels.remove("env").unwrap_or_default();
    let version = key.labels.remove("version").unwrap_or_default();
    let project = key
        .labels
        .remove("microscope.project")
        .or_else(|| key.labels.remove("project"));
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
        key.labels,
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
) -> anyhow::Result<SocketAddr> {
    let socket = UdpSocket::bind(bind_addr).await?;
    let local_addr = socket.local_addr()?;
    tokio::spawn(async move {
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
                res = socket.recv_from(&mut buf) => {
                    if let Ok((len, peer)) = res {
                        let pod = pod_ips.read().ok().and_then(|m| m.get(&peer.ip()).cloned());
                        for m in parse_statsd_packet(&buf[..len]) {
                            agg.ingest(&m, None, pod.as_ref());
                        }
                    }
                }
                _ = tick.tick() => {
                    flush_into_channel(&mut agg, &tx, &stats);
                }
            }
        }
        flush_into_channel(&mut agg, &tx, &stats);
    });
    Ok(local_addr)
}

/// Reads a single datagram + kernel-verified `SCM_CREDENTIALS` PID from a
/// non-blocking Unix datagram socket using safe `nix::sys::socket::recvmsg`.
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

/// Binds a Unix datagram socket with `SO_PASSCRED` enabled (zero `unsafe`) and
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
                        for m in parse_statsd_packet(&buf[..len]) {
                            agg.ingest(&m, pid, None);
                        }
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
        setsockopt(&srv, PassCred, &true).unwrap();

        let cli = StdUnixDatagram::unbound().unwrap();
        cli.send_to(b"jobs.done:1|c|#service:worker", &sock_path)
            .unwrap();

        let mut buf = [0_u8; 1024];
        let (n, pid) = recv_uds_with_cred(&srv, &mut buf).unwrap();
        assert_eq!(pid, Some(std::process::id()));
        let parsed = parse_statsd_packet(&buf[..n]);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "jobs.done");
    }
}
