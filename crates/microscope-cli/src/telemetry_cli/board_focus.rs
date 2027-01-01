//! Cross-panel focus state matching `web/src/dashboards/focus.ts`.
//!
//! Translates clicks on histogram/time-bucket bars, trace spans, log rows, and
//! flamegraph frames into half-open `i128` nanosecond intervals (`[from_ns, to_ns)`)
//! and AST-narrowed SQL / profile scopes across sibling panels.

use anyhow::{Result, bail};
use microscope_visual::selection::TimeIntervalNs;

use super::ExecutedQuery;

/// Span focus window plus optional owning service name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanFocus {
    pub interval: TimeIntervalNs,
    pub service: Option<String>,
}

/// Cross-panel focus filter matching `web/src/dashboards/focus.ts::Focus`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardFocus {
    pub fn_name: Option<String>,
    pub trace: Option<String>,
    pub bucket: Option<TimeIntervalNs>,
    pub span: Option<SpanFocus>,
}

impl BoardFocus {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.fn_name.is_none()
            && self.trace.is_none()
            && self.bucket.is_none()
            && self.span.is_none()
    }

    /// Short plain-text summary for the bottom terminal status strip.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(trace) = &self.trace {
            let short = trace.get(..8).unwrap_or(trace);
            parts.push(format!("trace:{short}"));
        }
        if let Some(span) = &self.span {
            let ms = span.interval.to_ns.saturating_sub(span.interval.from_ns) / 1_000_000;
            if let Some(svc) = &span.service {
                parts.push(format!("span:{svc} ({ms}ms)"));
            } else {
                parts.push(format!("span:{ms}ms"));
            }
        } else if let Some(bucket) = self.bucket {
            let secs = bucket.to_ns.saturating_sub(bucket.from_ns) / 1_000_000_000;
            parts.push(format!("bucket:{secs}s"));
        }
        if let Some(fn_name) = &self.fn_name {
            parts.push(format!("fn:{fn_name}"));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}

/// Validates a non-zero 32-hex-digit OpenTelemetry `trace_id`.
#[must_use]
pub fn is_valid_trace_id(value: &str) -> bool {
    value.len() == 32
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && value.bytes().any(|b| b != b'0')
}

fn cell_string(query: &ExecutedQuery, row: &[serde_json::Value], col_name: &str) -> Option<String> {
    let idx = query.columns.iter().position(|c| c.name == col_name)?;
    let val = row.get(idx)?;
    match val {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn cell_i128(val: &serde_json::Value) -> Option<i128> {
    match val {
        serde_json::Value::Number(n) => n.as_i64().map(i128::from),
        serde_json::Value::String(s) => s.trim().parse::<i128>().ok(),
        _ => None,
    }
}

fn parse_time_bucket_ns(sql: &str) -> Option<i128> {
    let lower = sql.to_ascii_lowercase();
    let idx = lower.find("time_bucket")?;
    let rest = lower.get(idx + "time_bucket".len()..)?;
    let open = rest.find('(')?;
    let inside = rest.get(open + 1..)?;
    let close = inside.find(')')?;
    let args = inside.get(..close)?;
    let (_, interval_raw) = args.split_once(',')?;
    let trimmed = interval_raw.trim().trim_matches('\'').trim();
    let mut parts = trimmed.split_whitespace();
    let count: i128 = parts.next()?.parse().ok()?;
    let unit = parts.next()?;
    if count <= 0 {
        return None;
    }
    let unit_ns: i128 = match unit {
        "millisecond" | "milliseconds" | "ms" => 1_000_000,
        "second" | "seconds" => 1_000_000_000,
        "minute" | "minutes" => 60_000_000_000,
        "hour" | "hours" => 3_600_000_000_000,
        _ => return None,
    };
    count.checked_mul(unit_ns)
}

/// Computes the next [`BoardFocus`] after clicking row `row_idx` of a SQL panel.
#[must_use]
pub fn pick_from_row(
    current: &BoardFocus,
    query: &ExecutedQuery,
    row_idx: usize,
    sql: &str,
) -> BoardFocus {
    let Some(row) = query.rows.get(row_idx) else {
        return current.clone();
    };
    let trace_raw = cell_string(query, row, "trace_id").unwrap_or_default();
    let valid_trace = is_valid_trace_id(&trace_raw).then(|| trace_raw.to_ascii_lowercase());

    let ts_col = query.columns.iter().position(|c| c.ty == "timestamp");
    if let Some(ts_ns) = ts_col.and_then(|i| row.get(i)).and_then(cell_i128) {
        let dur_col = query.columns.iter().position(|c| c.name == "duration");
        if let Some(dur_ns) = dur_col.and_then(|i| row.get(i)).and_then(cell_i128)
            && dur_ns > 0
            && let Some(interval) = TimeIntervalNs::new(ts_ns, ts_ns.saturating_add(dur_ns))
        {
            let svc = cell_string(query, row, "service").filter(|s| !s.is_empty());
            let mut next = current.clone();
            if let Some(t) = valid_trace {
                next.trace = Some(t);
            }
            next.span = Some(SpanFocus {
                interval,
                service: svc,
            });
            return next;
        }
        if let Some(bucket_ns) = parse_time_bucket_ns(sql)
            && let Some(interval) = TimeIntervalNs::new(ts_ns, ts_ns.saturating_add(bucket_ns))
        {
            return BoardFocus {
                bucket: Some(interval),
                ..BoardFocus::default()
            };
        }
    }

    valid_trace.map_or_else(
        || current.clone(),
        |trace| BoardFocus {
            trace: Some(trace),
            bucket: current.bucket,
            ..BoardFocus::default()
        },
    )
}

/// Instant client-side narrowing of cached SQL rows matching `focus.ts::narrow`.
#[must_use]
pub fn narrow_executed_query(query: &ExecutedQuery, focus: &BoardFocus) -> ExecutedQuery {
    if focus.trace.is_none() && focus.bucket.is_none() {
        return query.clone();
    }
    let Some(trace_col) = query.columns.iter().position(|c| c.name == "trace_id") else {
        return query.clone();
    };
    let time_col = query.columns.iter().position(|c| c.ty == "timestamp");
    let rows = query
        .rows
        .iter()
        .filter(|row| {
            if let Some(want_trace) = &focus.trace {
                let actual = row
                    .get(trace_col)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if !actual.eq_ignore_ascii_case(want_trace) {
                    return false;
                }
            }
            if let (Some(bucket), Some(tcol)) = (focus.bucket, time_col) {
                let Some(ts) = row.get(tcol).and_then(cell_i128) else {
                    return false;
                };
                if !bucket.contains(ts) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    ExecutedQuery {
        engine: query.engine.clone(),
        table: query.table.clone(),
        columns: query.columns.clone(),
        rows,
        window: query.window.clone(),
        truncated: query.truncated,
    }
}

fn intersect_i64(a: (i64, i64), b: (i64, i64)) -> Option<(i64, i64)> {
    let from = a.0.max(b.0);
    let to = a.1.min(b.1);
    (from <= to).then_some((from, to))
}

/// Applies `service` and [`BoardFocus`] to a SQL panel query using `microscope_sql` AST narrowing.
pub fn apply_sql_focus(
    raw_sql: &str,
    focus: &BoardFocus,
    service: Option<&str>,
    base_window: (i64, i64),
) -> Result<(String, (i64, i64))> {
    let mut query = microscope_sql::parse(raw_sql).map_err(|e| anyhow::anyhow!("{e}"))?;
    let svc = service.map(str::trim).filter(|s| !s.is_empty());
    let applies_trace = matches!(query.from.as_str(), "logs" | "spans");
    let trace_filter = if applies_trace {
        focus.trace.as_deref()
    } else {
        None
    };
    if svc.is_some() || trace_filter.is_some() {
        query.narrow(svc, None, trace_filter, None, None);
    }
    let narrowed_sql = microscope_sql::format_query(&query);

    let has_time_bucket = raw_sql.to_ascii_lowercase().contains("time_bucket");
    let effective_window = if let Some(bucket) = focus.bucket
        && !has_time_bucket
    {
        // SQL windows include both ends; subtract 1 ns from half-open `to_ns`.
        let from = i64::try_from(bucket.from_ns).unwrap_or(base_window.0);
        let to = i64::try_from(bucket.to_ns.saturating_sub(1)).unwrap_or(base_window.1);
        let Some(hit) = intersect_i64(base_window, (from, to)) else {
            bail!("Selected bucket is outside the current time window.");
        };
        hit
    } else {
        base_window
    };

    Ok((narrowed_sql, effective_window))
}

/// Applies [`BoardFocus`] to a profile panel's `(service, interval, fn_name)`.
pub fn apply_profile_focus(
    base_service: Option<&str>,
    base_interval: TimeIntervalNs,
    focus: &BoardFocus,
) -> Result<(Option<String>, TimeIntervalNs, Option<String>)> {
    let mut service = base_service
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(span) = &focus.span
        && let Some(span_svc) = span.service.as_deref().filter(|s| !s.is_empty())
    {
        if let Some(cur_svc) = service.as_deref()
            && cur_svc != span_svc
        {
            bail!("The selected span is outside the current service.");
        }
        service = Some(span_svc.to_owned());
    }
    let mut interval = base_interval;
    for candidate in [focus.bucket, focus.span.as_ref().map(|s| s.interval)]
        .into_iter()
        .flatten()
    {
        let from = interval.from_ns.max(candidate.from_ns);
        let to = interval.to_ns.min(candidate.to_ns);
        let Some(next) = TimeIntervalNs::new(from, to) else {
            bail!("Selected focus interval does not overlap the current window.");
        };
        interval = next;
    }
    Ok((service, interval, focus.fn_name.clone()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::telemetry_cli::uds_server::ColumnJson;

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "table-driven parity test covering pick, narrow, sql, profile, and disjoint focus bounds"
    )]
    fn focus_pick_narrow_and_sql_profile_scope_parity_table() {
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        assert!(is_valid_trace_id(trace));
        assert!(!is_valid_trace_id("00000000000000000000000000000000"));
        assert!(!is_valid_trace_id("short"));

        // 1. Picking from time_bucket SQL sets half-open [ts, ts + 60s)
        let bucket_sql = "SELECT time_bucket(ts, '1 minute') AS t, count(*) AS value FROM spans GROUP BY t ORDER BY t";
        let bucket_q = ExecutedQuery {
            engine: "duckdb".to_owned(),
            table: "spans".to_owned(),
            columns: vec![
                ColumnJson {
                    name: "t".to_owned(),
                    ty: "timestamp".to_owned(),
                },
                ColumnJson {
                    name: "value".to_owned(),
                    ty: "int".to_owned(),
                },
            ],
            rows: vec![vec![json!(1_000_000_000_000_i64), json!(12)]],
            window: None,
            truncated: false,
        };
        let f1 = pick_from_row(&BoardFocus::default(), &bucket_q, 0, bucket_sql);
        assert_eq!(
            f1.bucket,
            TimeIntervalNs::new(1_000_000_000_000, 1_060_000_000_000)
        );

        // 2. Picking a span sets trace + span interval + service
        let span_q = ExecutedQuery {
            engine: "duckdb".to_owned(),
            table: "spans".to_owned(),
            columns: vec![
                ColumnJson {
                    name: "ts".to_owned(),
                    ty: "timestamp".to_owned(),
                },
                ColumnJson {
                    name: "duration".to_owned(),
                    ty: "duration".to_owned(),
                },
                ColumnJson {
                    name: "trace_id".to_owned(),
                    ty: "string".to_owned(),
                },
                ColumnJson {
                    name: "service".to_owned(),
                    ty: "string".to_owned(),
                },
            ],
            rows: vec![
                vec![
                    json!(1_010_000_000_000_i64),
                    json!(250_000_000_i64),
                    json!(trace),
                    json!("checkout"),
                ],
                vec![
                    json!(1_090_000_000_000_i64),
                    json!(50_000_000_i64),
                    json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                    json!("payments"),
                ],
            ],
            window: None,
            truncated: false,
        };
        let f2 = pick_from_row(
            &f1,
            &span_q,
            0,
            "SELECT ts, duration, trace_id, service FROM spans",
        );
        assert_eq!(f2.trace.as_deref(), Some(trace));
        assert_eq!(
            f2.span.as_ref().and_then(|s| s.service.as_deref()),
            Some("checkout")
        );

        // 3. Client-side narrow keeps only matching trace + half-open bucket rows
        let narrowed = narrow_executed_query(&span_q, &f2);
        assert_eq!(narrowed.rows.len(), 1);

        // 4. apply_sql_focus injects trace_id on logs/spans and clamps non-bucket window to to_ns - 1
        let (sql_out, win_out) = apply_sql_focus(
            "SELECT ts, body, trace_id FROM logs ORDER BY ts DESC LIMIT 50",
            &f2,
            Some("checkout"),
            (0, 2_000_000_000_000),
        )
        .expect("apply_sql_focus");
        assert!(sql_out.contains(trace));
        assert_eq!(win_out, (1_000_000_000_000, 1_059_999_999_999));

        // 5. apply_profile_focus rejects cross-service mismatch and intersects bucket + span
        let base_iv = TimeIntervalNs::new(0, 2_000_000_000_000).expect("iv");
        assert!(apply_profile_focus(Some("payments"), base_iv, &f2).is_err());
        let (svc, iv, _) = apply_profile_focus(None, base_iv, &f2).expect("profile scope");
        assert_eq!(svc.as_deref(), Some("checkout"));
        assert_eq!(
            iv,
            TimeIntervalNs::new(1_010_000_000_000, 1_010_250_000_000).expect("iv")
        );

        // 6. Disjoint intervals return Err instead of silently shifting/dropping focus
        let disjoint = BoardFocus {
            bucket: TimeIntervalNs::new(9_000_000_000_000, 9_060_000_000_000),
            ..BoardFocus::default()
        };
        assert!(
            apply_sql_focus(
                "SELECT ts, body FROM logs",
                &disjoint,
                None,
                (0, 2_000_000_000_000),
            )
            .is_err()
        );
        assert!(apply_profile_focus(None, base_iv, &disjoint).is_err());
    }
}
