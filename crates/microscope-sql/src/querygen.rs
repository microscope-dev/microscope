//! Deterministic typed Microscope SQL query generator for differential testing
//! across the reference interpreter, `DuckDB`, and `ClickHouse`.

use crate::TableName;

/// Simple splitmix64/xorshift64 deterministic PRNG (zero external deps).
#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "modulo upper is strictly less than upper and fits in usize"
    )]
    const fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() % (upper as u64)) as usize
    }

    const fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.range(items.len())]
    }

    const fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

/// A generated typed Microscope SQL query plus metadata for differential checking.
#[derive(Clone, Debug)]
pub struct GeneratedQuery {
    pub index: usize,
    pub table: TableName,
    pub sql: String,
    /// True if this query uses `quantile(...)` on `spans` or `histograms`, where
    /// summary-table log2 interpolation may differ slightly from exact raw values.
    pub has_quantile: bool,
}

const SERVICES: &[&str] = &["checkout", "payments", "api", "postgres"];
const ENVS: &[&str] = &["prod", "staging"];
const VERSIONS: &[&str] = &["v1", "v2"];
const HOSTS: &[&str] = &["h1", "h2", "db1"];
const NAMESPACES: &[&str] = &["shop", "data"];
const SEVERITIES: &[&str] = &["trace", "debug", "info", "warn", "error", "fatal"];
const SPAN_KINDS: &[&str] = &["server", "client", "internal"];
const SPAN_STATUSES: &[&str] = &["unset", "ok", "error"];
const SPAN_NAMES: &[&str] = &["POST /orders", "GET /cart", "charge", "SELECT orders"];
const EVENTS: &[&str] = &["", "oom_kill", "container_restart"];
const BUCKETS: &[&str] = &["1 minute", "5 minutes", "1 hour"];
const COUNTER_METRICS: &[&str] = &["http_requests_total", "container.cpu.throttled_time"];
const GAUGE_METRICS: &[&str] = &[
    "container.memory.usage",
    "container.memory.limit",
    "pg_stat_activity_count",
];
const HIST_METRICS: &[&str] = &["http.server.request.duration"];
const SEARCH_TERMS: &[&str] = &[
    "connection refused",
    "refused",
    "timeout",
    "order",
    "checkout",
    "missingword",
];
const QUANTILES: &[&str] = &["0.5", "0.9", "0.95", "0.99"];

/// Generate `count` deterministic, well-typed Microscope SQL queries covering all 6 tables.
///
/// Every generated query has a deterministic total ordering in `ORDER BY` so that
/// reference interpreter, `DuckDB`, and `ClickHouse` produce identical row order.
#[must_use]
pub fn generate_queries(seed: u64, count: usize) -> Vec<GeneratedQuery> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let q = match rng.range(10) {
            0..=2 => gen_logs_query(&mut rng, index),
            3..=5 => gen_spans_query(&mut rng, index),
            6..=7 => gen_metrics_query(&mut rng, index),
            8 => gen_histograms_query(&mut rng, index),
            _ => {
                if rng.chance(1, 2) {
                    gen_series_query(&mut rng, index)
                } else {
                    gen_attributes_query(&mut rng, index)
                }
            }
        };
        out.push(q);
    }
    out
}

fn maybe_where(preds: &[String]) -> String {
    if preds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", preds.join(" AND "))
    }
}

fn gen_logs_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let mut preds = Vec::new();
    if rng.chance(1, 2) {
        preds.push(format!("service = '{}'", rng.choose(SERVICES)));
    }
    if rng.chance(1, 3) {
        let op = *rng.choose(&["=", ">=", ">", "<=", "!="]);
        preds.push(format!("severity {op} '{}'", rng.choose(SEVERITIES)));
    }
    if rng.chance(1, 4) {
        preds.push(format!("env = '{}'", rng.choose(ENVS)));
    }
    if rng.chance(1, 4) {
        preds.push(format!(
            "version IN ('{}', '{}')",
            rng.choose(VERSIONS),
            "v2"
        ));
    }
    if rng.chance(1, 5) {
        preds.push(format!("event = '{}'", rng.choose(EVENTS)));
    }
    if rng.chance(1, 5) {
        preds.push(format!("search(body, '{}')", rng.choose(SEARCH_TERMS)));
    }
    if rng.chance(1, 5) {
        preds.push("attrs['user.id'] IS NOT NULL".to_owned());
    }
    if rng.chance(1, 5) {
        preds.push(format!(
            "lower(service) LIKE '%{}%'",
            &rng.choose(SERVICES)[..2]
        ));
    }
    if rng.chance(1, 3) {
        let win = *rng.choose(&["15 minutes", "1 hour", "6 hours", "1 day"]);
        preds.push(format!("ts > now() - INTERVAL '{win}'"));
    }

    let where_sql = maybe_where(&preds);
    let sql = match rng.range(5) {
        0 => {
            // Raw row query with total ordering
            let lim = 1 + rng.range(20);
            format!(
                "SELECT ts, service, severity, upper(env) AS env_up, length(body) AS body_len, \
                 coalesce(attrs['user.id'], 'anon') AS uid, body \
                 FROM logs{where_sql} ORDER BY ts DESC, service ASC, body ASC LIMIT {lim}"
            )
        }
        1 => {
            // Summary-eligible grouped count
            let grp = *rng.choose(&["service", "version", "severity", "namespace", "event"]);
            format!(
                "SELECT {grp}, count(*) AS n FROM logs{where_sql} \
                 GROUP BY {grp} ORDER BY n DESC, {grp} ASC LIMIT 10"
            )
        }
        2 => {
            // Time-bucketed grouped count (summary-eligible when no raw-only preds)
            let bucket = rng.choose(BUCKETS);
            format!(
                "SELECT time_bucket(ts, '{bucket}') AS t, service, count(*) AS hits \
                 FROM logs{where_sql} GROUP BY t, service ORDER BY t ASC, service ASC"
            )
        }
        3 => {
            // Filtered aggregates + CASE + safe division
            format!(
                "SELECT service, count(*) AS total, \
                 count(*) FILTER (WHERE severity >= 'error') AS errs, \
                 100.0 * count(*) FILTER (WHERE severity >= 'error') / count(*) AS err_pct \
                 FROM logs{where_sql} GROUP BY service HAVING count(*) >= 1 \
                 ORDER BY err_pct DESC, service ASC"
            )
        }
        _ => {
            // Map key + host + max(ts)
            format!(
                "SELECT host, coalesce(attrs['reason'], 'none') AS reason, \
                 count(*) AS n, max(ts) AS last_ts \
                 FROM logs{where_sql} GROUP BY host, reason ORDER BY n DESC, host ASC, reason ASC"
            )
        }
    };

    GeneratedQuery {
        index,
        table: TableName::Logs,
        sql,
        has_quantile: false,
    }
}

fn gen_spans_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let mut preds = Vec::new();
    if rng.chance(1, 2) {
        preds.push(format!("service = '{}'", rng.choose(SERVICES)));
    }
    if rng.chance(1, 2) {
        preds.push(format!("kind = '{}'", rng.choose(SPAN_KINDS)));
    }
    if rng.chance(1, 3) {
        preds.push(format!("status = '{}'", rng.choose(SPAN_STATUSES)));
    }
    if rng.chance(1, 4) {
        preds.push(format!("name = '{}'", rng.choose(SPAN_NAMES)));
    }
    if rng.chance(1, 4) {
        let ms = *rng.choose(&["10 ms", "100 ms", "500 ms"]);
        preds.push(format!("duration > INTERVAL '{ms}'"));
    }
    if rng.chance(1, 3) {
        let win = *rng.choose(&["1 hour", "6 hours", "1 day"]);
        preds.push(format!("ts > now() - INTERVAL '{win}'"));
    }

    let where_sql = maybe_where(&preds);
    let mut has_quantile = false;
    let sql = match rng.range(5) {
        0 => {
            let lim = 1 + rng.range(15);
            format!(
                "SELECT ts, trace_id, span_id, service, name, kind, status, duration, \
                 attrs, events, resource \
                 FROM spans{where_sql} ORDER BY duration DESC, ts ASC, span_id ASC LIMIT {lim}"
            )
        }
        1 => {
            has_quantile = true;
            let q1 = rng.choose(QUANTILES);
            let q2 = rng.choose(QUANTILES);
            format!(
                "SELECT service, name, count(*) AS calls, \
                 quantile({q1}, duration) AS q_a, quantile({q2}, duration) AS q_b \
                 FROM spans{where_sql} GROUP BY service, name \
                 ORDER BY calls DESC, service ASC, name ASC"
            )
        }
        2 => {
            format!(
                "SELECT name, count(*) AS calls, \
                 count(*) FILTER (WHERE status = 'error') AS errs, \
                 avg(duration) AS avg_dur, \
                 100.0 * count(*) FILTER (WHERE status = 'error') / count(*) AS err_pct \
                 FROM spans{where_sql} GROUP BY name ORDER BY calls DESC, name ASC"
            )
        }
        3 => {
            let bucket = rng.choose(BUCKETS);
            format!(
                "SELECT time_bucket(ts, '{bucket}') AS t, version, count(*) AS n, \
                 sum(duration) AS total_dur \
                 FROM spans{where_sql} GROUP BY t, version ORDER BY t ASC, version ASC"
            )
        }
        _ => {
            format!(
                "SELECT coalesce(attrs['server.address'], 'local') AS peer, \
                 count(*) AS n, min(duration) AS min_d, max(duration) AS max_d \
                 FROM spans{where_sql} GROUP BY peer ORDER BY n DESC, peer ASC"
            )
        }
    };

    GeneratedQuery {
        index,
        table: TableName::Spans,
        sql,
        has_quantile,
    }
}

fn gen_metrics_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let sql = match rng.range(5) {
        0 => {
            // Counter rate with time_bucket
            let metric = rng.choose(COUNTER_METRICS);
            let bucket = rng.choose(BUCKETS);
            format!(
                "SELECT time_bucket(ts, '{bucket}') AS t, \
                 coalesce(labels['code'], 'none') AS code, \
                 rate(value) AS r, increase(value) AS inc \
                 FROM metrics WHERE name = '{metric}' AND kind = 'counter' \
                 AND ts > now() - INTERVAL '1 hour' \
                 GROUP BY t, code ORDER BY t ASC, code ASC"
            )
        }
        1 => {
            // Counter unbucketed rate/increase
            let metric = rng.choose(COUNTER_METRICS);
            format!(
                "SELECT pod, rate(value) AS r, increase(value) AS inc \
                 FROM metrics WHERE name = '{metric}' AND kind = 'counter' \
                 AND ts > now() - INTERVAL '1 hour' \
                 GROUP BY pod ORDER BY pod ASC"
            )
        }
        2 => {
            // Gauge last/avg/min/max
            let metric = rng.choose(GAUGE_METRICS);
            let extra = if rng.chance(1, 2) {
                format!(" AND host = '{}'", rng.choose(HOSTS))
            } else {
                String::new()
            };
            format!(
                "SELECT host, count(*) AS pts, last(value) AS cur, \
                 avg(value) AS avg_v, min(value) AS min_v, max(value) AS max_v \
                 FROM metrics WHERE name = '{metric}'{extra} \
                 AND ts > now() - INTERVAL '1 hour' \
                 GROUP BY host ORDER BY host ASC"
            )
        }
        3 => {
            // Two-metric filtered ratio without JOIN
            let ns = rng.choose(NAMESPACES);
            format!(
                "SELECT pod, \
                 max(value) FILTER (WHERE name = 'container.memory.usage') \
                 / max(value) FILTER (WHERE name = 'container.memory.limit') AS ratio \
                 FROM metrics WHERE namespace = '{ns}' AND ts > now() - INTERVAL '1 hour' \
                 GROUP BY pod ORDER BY pod ASC"
            )
        }
        _ => {
            // Raw metric points with scalar math
            let metric = rng.choose(GAUGE_METRICS);
            format!(
                "SELECT ts, host, round(value, 2) AS rv, abs(value) AS av \
                 FROM metrics WHERE name = '{metric}' AND ts > now() - INTERVAL '1 hour' \
                 ORDER BY ts ASC, host ASC LIMIT 20"
            )
        }
    };

    GeneratedQuery {
        index,
        table: TableName::Metrics,
        sql,
        has_quantile: false,
    }
}

fn gen_histograms_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let metric = rng.choose(HIST_METRICS);
    let q = rng.choose(QUANTILES);
    let sql = match rng.range(3) {
        0 => {
            let bucket = rng.choose(BUCKETS);
            format!(
                "SELECT time_bucket(ts, '{bucket}') AS t, quantile({q}, value) AS qv, \
                 sum(count) AS total_c, sum(sum) AS total_s \
                 FROM histograms WHERE name = '{metric}' AND ts > now() - INTERVAL '7 days' \
                 GROUP BY t ORDER BY t ASC"
            )
        }
        1 => {
            format!(
                "SELECT service, quantile(0.5, value) AS p50, quantile({q}, value) AS px \
                 FROM histograms WHERE name = '{metric}' AND ts > now() - INTERVAL '7 days' \
                 GROUP BY service ORDER BY service ASC"
            )
        }
        _ => {
            format!(
                "SELECT service, sum(count) AS cnt, sum(sum) / sum(count) AS mean_v \
                 FROM histograms WHERE name = '{metric}' AND ts > now() - INTERVAL '7 days' \
                 GROUP BY service ORDER BY service ASC"
            )
        }
    };
    GeneratedQuery {
        index,
        table: TableName::Histograms,
        sql,
        has_quantile: true,
    }
}

fn gen_series_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let mut preds = Vec::new();
    if rng.chance(1, 2) {
        preds.push(format!("service = '{}'", rng.choose(SERVICES)));
    }
    if rng.chance(1, 3) {
        let kind = *rng.choose(&["counter", "gauge", "histogram"]);
        preds.push(format!("kind = '{kind}'"));
    }
    let where_sql = maybe_where(&preds);
    let sql = if rng.chance(1, 2) {
        format!(
            "SELECT name, kind, unit, count(*) AS series_count \
             FROM series{where_sql} GROUP BY name, kind, unit \
             ORDER BY name ASC, kind ASC, unit ASC"
        )
    } else {
        format!(
            "SELECT DISTINCT service, name, kind FROM series{where_sql} \
             ORDER BY service ASC, name ASC, kind ASC LIMIT 20"
        )
    };
    GeneratedQuery {
        index,
        table: TableName::Series,
        sql,
        has_quantile: false,
    }
}

fn gen_attributes_query(rng: &mut Rng, index: usize) -> GeneratedQuery {
    let mut preds = Vec::new();
    if rng.chance(1, 2) {
        let sig = *rng.choose(&["logs", "spans", "metrics", "histograms"]);
        preds.push(format!("signal = '{sig}'"));
    }
    if rng.chance(1, 2) {
        preds.push(format!("service = '{}'", rng.choose(SERVICES)));
    }
    let where_sql = maybe_where(&preds);
    let sql = if rng.chance(1, 2) {
        format!(
            "SELECT signal, service, scope, key, count, examples \
             FROM attributes{where_sql} ORDER BY count DESC, signal ASC, service ASC, scope ASC, key ASC"
        )
    } else {
        format!(
            "SELECT signal, count(*) AS keys, sum(count) AS total \
             FROM attributes{where_sql} GROUP BY signal ORDER BY signal ASC"
        )
    };
    GeneratedQuery {
        index,
        table: TableName::Attributes,
        sql,
        has_quantile: false,
    }
}
