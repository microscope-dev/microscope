//! Telemetry signal sanitization (logs, traces, metrics, and process exec args).
//!
//! Built-in defaults always scrub:
//! - Secret-looking flags on `process.exec_args`, `log.body`, `log.attr`, `span.attr`
//! - `Authorization`, `Cookie`, `Set-Cookie` (and `Proxy-Authorization`, `X-Api-Key`)
//!   headers and sensitive URL query parameters in `log.attr` and `span.attr`
//! - SQL literals in `span.attr` (`db.statement`, `db.query.text`) **ON by default**
//!   (while `Builtin::SqlLiterals` remains opt-in for profile `zone.text`/`marker.text`)
//! - Built-in token/password/card patterns across `log.body`, attrs, span names, and labels
//! - All org/project custom sanitizer rules configured on `Sanitizer`

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use microscope_capture::object::{
    EncodedSection, LogsChunk, MetricsChunk, ObjectError, RawSection, SanitizerCountRow, Signal,
    TracesChunk, decode_logs_sections, decode_metrics_sections, decode_traces_sections,
    encode_logs_sections, encode_metrics_sections, encode_traces_sections,
};

use super::{Builtin, FieldClass, HashKey, Outcome, Rule, Sanitizer, Tally};

const REDACTED: &str = "[redacted]";
const RULE_SENSITIVE_HEADER: &str = "sensitive HTTP header";
const RULE_SENSITIVE_QUERY_PARAM: &str = "sensitive URL query parameter";
const RULE_SPAN_SQL_LITERALS: &str = "SQL literals";

static SPAN_SQL_SANITIZER: LazyLock<Sanitizer> = LazyLock::new(|| {
    Sanitizer::new(
        &[],
        vec![Rule {
            name: RULE_SPAN_SQL_LITERALS.to_owned(),
            fields: super::Fields::of(&[FieldClass::SpanAttr]),
            matcher: super::Matcher::Builtin(Builtin::SqlLiterals),
            action: super::Action::Redact,
        }],
        HashKey::new(b"microscope-span-sql-literals"),
    )
});

const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
];

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "pwd",
    "auth",
    "signature",
    "sig",
    "session",
    "session_id",
];

fn ascii_eq_header_name(candidate: &str, expected_lower_hyphen: &str) -> bool {
    if candidate.len() != expected_lower_hyphen.len() {
        return false;
    }
    candidate
        .bytes()
        .zip(expected_lower_hyphen.bytes())
        .all(|(a, b)| {
            let norm = if a == b'_' {
                b'-'
            } else {
                a.to_ascii_lowercase()
            };
            norm == b
        })
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    s.get(..prefix_lower.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix_lower))
        .map(|_| &s[prefix_lower.len()..])
}

fn is_sensitive_header_key(key: &str) -> bool {
    if SENSITIVE_HEADER_NAMES
        .iter()
        .any(|h| key.eq_ignore_ascii_case(h))
    {
        return true;
    }
    for prefix in [
        "http.request.header.",
        "http.response.header.",
        "http.header.",
        "header.",
    ] {
        if let Some(rest) = strip_ascii_prefix(key, prefix)
            && SENSITIVE_HEADER_NAMES
                .iter()
                .any(|h| ascii_eq_header_name(rest, h))
        {
            return true;
        }
    }
    false
}

const fn is_sql_attr_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("db.statement") || key.eq_ignore_ascii_case("db.query.text")
}

/// Redacts sensitive query parameter values in URL-like strings while preserving
/// the path and parameter keys. Returns `Some(redacted)` only if a change was made.
fn scrub_sensitive_query_params(val: &str) -> Option<String> {
    let q_idx = val.find('?')?;
    let (before_q, after_q) = val.split_at(q_idx + 1);
    let (query, frag) = after_q
        .find('#')
        .map_or((after_q, ""), |f| (&after_q[..f], &after_q[f..]));
    let has_sensitive = query.split('&').any(|part| {
        part.split_once('=').is_some_and(|(k, v)| {
            !v.is_empty()
                && v != REDACTED
                && SENSITIVE_QUERY_KEYS
                    .iter()
                    .any(|sk| k.eq_ignore_ascii_case(sk))
        })
    });
    if !has_sensitive {
        return None;
    }
    let mut out = String::with_capacity(val.len());
    out.push_str(before_q);
    for (i, part) in query.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        if let Some((k, v)) = part.split_once('=')
            && !v.is_empty()
            && v != REDACTED
            && SENSITIVE_QUERY_KEYS
                .iter()
                .any(|sk| k.eq_ignore_ascii_case(sk))
        {
            out.push_str(k);
            out.push('=');
            out.push_str(REDACTED);
            continue;
        }
        out.push_str(part);
    }
    out.push_str(frag);
    Some(out)
}

fn add_extra_count(
    extra: &mut BTreeMap<(String, u16), u64>,
    rule: &str,
    class: FieldClass,
    delta: u64,
) {
    if delta == 0 {
        return;
    }
    *extra.entry((rule.to_owned(), class.number())).or_insert(0) += delta;
}

fn merge_counts(
    dst: &mut Vec<SanitizerCountRow>,
    sanitizer: &Sanitizer,
    tally: &Tally,
    extra: &BTreeMap<(String, u16), u64>,
) {
    let mut map: BTreeMap<(String, u16), u64> = BTreeMap::new();
    for row in dst.drain(..) {
        *map.entry((row.rule, row.field)).or_insert(0) += row.fired;
    }
    for (rule, class, fired) in sanitizer.fired_by_field(tally) {
        if fired > 0 {
            *map.entry((rule.to_owned(), class.number())).or_insert(0) += fired;
        }
    }
    for ((rule, field), &fired) in extra {
        if fired > 0 {
            *map.entry((rule.clone(), *field)).or_insert(0) += fired;
        }
    }
    *dst = map
        .into_iter()
        .map(|((rule, field), fired)| SanitizerCountRow { rule, field, fired })
        .collect();
}

/// Returns `true` if the entire parent record must be dropped (`Action::DropRecord`).
fn sanitize_string_field(
    val: &mut String,
    class: FieldClass,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
) -> bool {
    match sanitizer.bytes(class, val.as_bytes(), tally) {
        Outcome::Kept => false,
        Outcome::Replaced(bytes) => {
            *val = String::from_utf8_lossy(&bytes).into_owned();
            false
        }
        Outcome::DropField => {
            val.clear();
            false
        }
        Outcome::DropRecord => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttrSanitizeOutcome {
    Clean,
    Modified,
    DropRecord,
}

const MAX_CLEAN_RESOURCE_CACHE: usize = 64;

/// Sanitizes an attribute/label map in place.
fn sanitize_attr_map(
    map: &mut BTreeMap<String, String>,
    class: FieldClass,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
    extra: &mut BTreeMap<(String, u16), u64>,
) -> AttrSanitizeOutcome {
    let mut drop_keys = Vec::new();
    let mut modified = false;
    let check_http_and_sql = matches!(class, FieldClass::LogAttr | FieldClass::SpanAttr);
    let check_sql = class == FieldClass::SpanAttr;

    for (k, v) in map.iter_mut() {
        if check_http_and_sql && is_sensitive_header_key(k) {
            if !v.is_empty() && v != REDACTED {
                REDACTED.clone_into(v);
                add_extra_count(extra, RULE_SENSITIVE_HEADER, class, 1);
                modified = true;
            }
            continue;
        }
        if check_http_and_sql && let Some(scrubbed) = scrub_sensitive_query_params(v) {
            *v = scrubbed;
            add_extra_count(extra, RULE_SENSITIVE_QUERY_PARAM, class, 1);
            modified = true;
        }
        if check_sql && is_sql_attr_key(k) {
            let mut sql_tally = Tally::default();
            if let Outcome::Replaced(bytes) =
                SPAN_SQL_SANITIZER.bytes(FieldClass::SpanAttr, v.as_bytes(), &mut sql_tally)
            {
                *v = String::from_utf8_lossy(&bytes).into_owned();
                let fired: u64 = SPAN_SQL_SANITIZER.fired(&sql_tally).map(|(_, c)| c).sum();
                add_extra_count(extra, RULE_SPAN_SQL_LITERALS, FieldClass::SpanAttr, fired);
                modified = true;
            }
        }

        match sanitizer.bytes(class, v.as_bytes(), tally) {
            Outcome::Kept => {}
            Outcome::Replaced(bytes) => {
                *v = String::from_utf8_lossy(&bytes).into_owned();
                modified = true;
            }
            Outcome::DropField => {
                drop_keys.push(k.clone());
                modified = true;
            }
            Outcome::DropRecord => return AttrSanitizeOutcome::DropRecord,
        }
    }

    for k in drop_keys {
        map.remove(&k);
    }
    if modified {
        AttrSanitizeOutcome::Modified
    } else {
        AttrSanitizeOutcome::Clean
    }
}

/// Sanitizes a record's `resource` map, skipping repeated scans of identical
/// clean resource maps within the same chunk.
fn sanitize_resource_cached(
    resource: &mut BTreeMap<String, String>,
    class: FieldClass,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
    extra: &mut BTreeMap<(String, u16), u64>,
    clean_cache: &mut BTreeSet<BTreeMap<String, String>>,
) -> bool {
    if resource.is_empty() || clean_cache.contains(resource) {
        return false;
    }
    match sanitize_attr_map(resource, class, sanitizer, tally, extra) {
        AttrSanitizeOutcome::Clean => {
            if clean_cache.len() < MAX_CLEAN_RESOURCE_CACHE {
                clean_cache.insert(resource.clone());
            }
            false
        }
        AttrSanitizeOutcome::Modified => false,
        AttrSanitizeOutcome::DropRecord => true,
    }
}

/// Sanitizes a `LogsChunk` in place using `sanitizer` plus built-in HTTP/URL defaults,
/// accumulating redaction counts into `chunk.meta.sanitizer_counts`.
pub fn sanitize_logs_chunk(chunk: &mut LogsChunk, sanitizer: &Sanitizer) {
    let mut tally = Tally::default();
    let mut extra = BTreeMap::new();
    let mut clean_resources = BTreeSet::new();
    let mut kept = Vec::with_capacity(chunk.records.len());

    for mut rec in chunk.records.drain(..) {
        if sanitize_string_field(&mut rec.body, FieldClass::LogBody, sanitizer, &mut tally) {
            continue;
        }
        if sanitize_attr_map(
            &mut rec.attrs,
            FieldClass::LogAttr,
            sanitizer,
            &mut tally,
            &mut extra,
        ) == AttrSanitizeOutcome::DropRecord
        {
            continue;
        }
        if sanitize_resource_cached(
            &mut rec.resource,
            FieldClass::LogAttr,
            sanitizer,
            &mut tally,
            &mut extra,
            &mut clean_resources,
        ) {
            continue;
        }
        kept.push(rec);
    }
    chunk.records = kept;
    merge_counts(&mut chunk.meta.sanitizer_counts, sanitizer, &tally, &extra);
}

/// Sanitizes a `TracesChunk` in place using `sanitizer` plus built-in HTTP/URL/SQL defaults,
/// accumulating redaction counts into `chunk.meta.sanitizer_counts`.
pub fn sanitize_traces_chunk(chunk: &mut TracesChunk, sanitizer: &Sanitizer) {
    let mut tally = Tally::default();
    let mut extra = BTreeMap::new();
    let mut clean_resources = BTreeSet::new();
    let mut kept = Vec::with_capacity(chunk.spans.len());

    for mut sp in chunk.spans.drain(..) {
        if sanitize_string_field(&mut sp.name, FieldClass::SpanName, sanitizer, &mut tally) {
            continue;
        }
        if sanitize_string_field(
            &mut sp.status_message,
            FieldClass::SpanAttr,
            sanitizer,
            &mut tally,
        ) {
            continue;
        }
        if sanitize_attr_map(
            &mut sp.attrs,
            FieldClass::SpanAttr,
            sanitizer,
            &mut tally,
            &mut extra,
        ) == AttrSanitizeOutcome::DropRecord
        {
            continue;
        }
        if sanitize_resource_cached(
            &mut sp.resource,
            FieldClass::SpanAttr,
            sanitizer,
            &mut tally,
            &mut extra,
            &mut clean_resources,
        ) {
            continue;
        }
        let mut drop_span = false;
        for ev in &mut sp.events {
            if sanitize_attr_map(
                &mut ev.attrs,
                FieldClass::SpanAttr,
                sanitizer,
                &mut tally,
                &mut extra,
            ) == AttrSanitizeOutcome::DropRecord
            {
                drop_span = true;
                break;
            }
        }
        if drop_span {
            continue;
        }
        for lk in &mut sp.links {
            if sanitize_attr_map(
                &mut lk.attrs,
                FieldClass::SpanAttr,
                sanitizer,
                &mut tally,
                &mut extra,
            ) == AttrSanitizeOutcome::DropRecord
            {
                drop_span = true;
                break;
            }
        }
        if drop_span {
            continue;
        }
        kept.push(sp);
    }
    chunk.spans = kept;
    merge_counts(&mut chunk.meta.sanitizer_counts, sanitizer, &tally, &extra);
}

/// Sanitizes a `MetricsChunk` in place using `sanitizer`, accumulating redaction counts
/// into `chunk.meta.sanitizer_counts`.
pub fn sanitize_metrics_chunk(chunk: &mut MetricsChunk, sanitizer: &Sanitizer) {
    let mut tally = Tally::default();
    let mut extra = BTreeMap::new();
    let mut clean_resources = BTreeSet::new();
    let mut dropped_series = BTreeSet::new();
    let mut kept = Vec::with_capacity(chunk.series.len());

    for mut s in chunk.series.drain(..) {
        if sanitize_attr_map(
            &mut s.attrs,
            FieldClass::MetricLabel,
            sanitizer,
            &mut tally,
            &mut extra,
        ) == AttrSanitizeOutcome::DropRecord
            || sanitize_resource_cached(
                &mut s.resource,
                FieldClass::MetricLabel,
                sanitizer,
                &mut tally,
                &mut extra,
                &mut clean_resources,
            )
        {
            dropped_series.insert(s.series);
            continue;
        }
        kept.push(s);
    }
    chunk.series = kept;
    if !dropped_series.is_empty() {
        chunk.points.retain(|p| !dropped_series.contains(&p.series));
        chunk
            .histograms
            .retain(|h| !dropped_series.contains(&h.series));
    }
    merge_counts(&mut chunk.meta.sanitizer_counts, sanitizer, &tally, &extra);
}

/// Sanitizes process exec arguments (`process.exec_args`) from `lifecycle.bpf.c` / `/proc`.
#[must_use]
pub fn sanitize_process_exec_args(
    args: &str,
    sanitizer: &Sanitizer,
) -> (String, Vec<SanitizerCountRow>) {
    let mut tally = Tally::default();
    let mut out = args.to_owned();
    if sanitize_string_field(&mut out, FieldClass::ProcessExecArgs, sanitizer, &mut tally) {
        out.clear();
    }
    let mut counts = Vec::new();
    merge_counts(&mut counts, sanitizer, &tally, &BTreeMap::new());
    (out, counts)
}

/// Slow-path re-sanitization of a non-profile telemetry part on the server when the
/// agent's `policy` version lags the org/project sanitizer policy.
pub fn re_sanitize_telemetry_sections(
    signal: Signal,
    sections: &[RawSection<'_>],
    key: u64,
    sanitizer: &Sanitizer,
    policy_version: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    match signal {
        Signal::Logs => {
            let mut chunk = decode_logs_sections(sections)?;
            sanitize_logs_chunk(&mut chunk, sanitizer);
            chunk.meta.policy = policy_version;
            encode_logs_sections(&chunk, key, zstd_level)
        }
        Signal::Traces => {
            let mut chunk = decode_traces_sections(sections)?;
            sanitize_traces_chunk(&mut chunk, sanitizer);
            chunk.meta.policy = policy_version;
            encode_traces_sections(&chunk, key, zstd_level)
        }
        Signal::Metrics => {
            let mut chunk = decode_metrics_sections(sections)?;
            sanitize_metrics_chunk(&mut chunk, sanitizer);
            chunk.meta.policy = policy_version;
            encode_metrics_sections(&chunk, key, zstd_level)
        }
        Signal::Profile => Err(ObjectError::Layout(
            "re_sanitize_telemetry_sections called with Profile signal".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, PolicyBuiltins, PolicyRuleInput};
    use microscope_capture::object::{LogRecord, MetricSeriesRecord, SpanRecord, TelemetryMeta};

    #[test]
    fn default_telemetry_sanitizer_scrubs_sql_headers_query_params_tokens_and_exec_args() {
        let sanitizer = Sanitizer::from_policy(
            PolicyBuiltins::default(),
            &[],
            HashKey::new(b"microscope-span-sql-literals"),
        )
        .unwrap();

        // 1. Logs: bearer token in body, Authorization header, sensitive URL query param
        let mut logs = LogsChunk {
            meta: TelemetryMeta::default(),
            records: vec![LogRecord {
                body: "auth failed token=ghp_1234567890abcdef1234567890abcdef1234".into(),
                attrs: BTreeMap::from([
                    (
                        "http.request.header.authorization".into(),
                        "Bearer supersecret".into(),
                    ),
                    (
                        "url.full".into(),
                        "https://api.example.com/pay?api_key=sk_live_999&page=2".into(),
                    ),
                ]),
                ..LogRecord::default()
            }],
        };
        sanitize_logs_chunk(&mut logs, &sanitizer);
        assert!(!logs.records[0].body.contains("ghp_1234567890"));
        assert_eq!(
            logs.records[0].attrs["http.request.header.authorization"],
            "[redacted]"
        );
        assert_eq!(
            logs.records[0].attrs["url.full"],
            "https://api.example.com/pay?api_key=[redacted]&page=2"
        );
        assert!(!logs.meta.sanitizer_counts.is_empty());

        // 2. Spans: SQL literals ON by default for db.statement & db.query.text
        let mut traces = TracesChunk {
            meta: TelemetryMeta::default(),
            spans: vec![SpanRecord {
                name: "SELECT users".into(),
                attrs: BTreeMap::from([
                    (
                        "db.statement".into(),
                        "SELECT * FROM users WHERE email = 'alice@example.com' AND id = 42".into(),
                    ),
                    ("http.request.header.cookie".into(), "sid=secret".into()),
                ]),
                ..SpanRecord::default()
            }],
        };
        sanitize_traces_chunk(&mut traces, &sanitizer);
        assert!(!traces.spans[0].attrs["db.statement"].contains("alice@example.com"));
        assert_eq!(
            traces.spans[0].attrs["http.request.header.cookie"],
            "[redacted]"
        );

        // 3. Process exec args: secret flag redacted
        let (clean_args, arg_counts) = sanitize_process_exec_args(
            "app --db-password=supersecretvalue --port=8080",
            &sanitizer,
        );
        assert!(!clean_args.contains("supersecretvalue"));
        assert!(clean_args.contains("--port=8080"));
        assert!(!arg_counts.is_empty());

        // 4. Custom rule applies across metric.label
        let custom = Sanitizer::from_policy(
            PolicyBuiltins::default(),
            &[PolicyRuleInput {
                name: "drop-internal-label",
                fields: &["metric.label".to_owned()],
                pattern: "secret-tenant",
                action: "redact",
            }],
            HashKey::new(b"microscope-span-sql-literals"),
        )
        .unwrap();
        let mut metrics = MetricsChunk {
            meta: TelemetryMeta::default(),
            series: vec![MetricSeriesRecord {
                series: 1,
                metric: "req".into(),
                attrs: BTreeMap::from([("tenant".into(), "secret-tenant".into())]),
                ..MetricSeriesRecord::default()
            }],
            points: Vec::new(),
            histograms: Vec::new(),
        };
        sanitize_metrics_chunk(&mut metrics, &custom);
        assert_ne!(metrics.series[0].attrs["tenant"], "secret-tenant");
        let _ = Action::Redact;
    }

    #[test]
    fn sensitive_header_and_query_checks_are_ascii_case_insensitive_and_cache_clean_resources() {
        assert!(is_sensitive_header_key("Authorization"));
        assert!(is_sensitive_header_key("HTTP.REQUEST.HEADER.X_API_KEY"));
        assert!(is_sensitive_header_key("Header.Proxy_Authorization"));
        assert!(!is_sensitive_header_key("http.request.header.content_type"));

        assert_eq!(
            scrub_sensitive_query_params("https://example.com/path?foo=1&bar=2"),
            None
        );
        assert_eq!(
            scrub_sensitive_query_params("https://example.com/path?API_KEY=abc&page=1#frag")
                .as_deref(),
            Some("https://example.com/path?API_KEY=[redacted]&page=1#frag")
        );

        let sanitizer = Sanitizer::from_policy(
            PolicyBuiltins::default(),
            &[],
            HashKey::new(b"microscope-span-sql-literals"),
        )
        .unwrap();
        let clean_res = BTreeMap::from([("service.name".into(), "shop-api".into())]);
        let dirty_res = BTreeMap::from([(
            "http.request.header.authorization".into(),
            "Bearer secret-tok".into(),
        )]);
        let mut traces = TracesChunk {
            meta: TelemetryMeta::default(),
            spans: vec![
                SpanRecord {
                    name: "s1".into(),
                    resource: clean_res.clone(),
                    ..SpanRecord::default()
                },
                SpanRecord {
                    name: "s2".into(),
                    resource: clean_res,
                    ..SpanRecord::default()
                },
                SpanRecord {
                    name: "s3".into(),
                    resource: dirty_res.clone(),
                    ..SpanRecord::default()
                },
                SpanRecord {
                    name: "s4".into(),
                    resource: dirty_res,
                    ..SpanRecord::default()
                },
            ],
        };
        sanitize_traces_chunk(&mut traces, &sanitizer);
        assert_eq!(traces.spans.len(), 4);
        assert_eq!(
            traces.spans[2].resource["http.request.header.authorization"],
            "[redacted]"
        );
        assert_eq!(
            traces.spans[3].resource["http.request.header.authorization"],
            "[redacted]"
        );
        let hdr_count = traces
            .meta
            .sanitizer_counts
            .iter()
            .find(|r| r.rule == RULE_SENSITIVE_HEADER)
            .map_or(0, |r| r.fired);
        assert_eq!(hdr_count, 2);
    }
}
