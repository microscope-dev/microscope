//! Formatting helpers for telemetry CLI query and explain output.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::ExitCode;

use anyhow::{Result, bail};
use serde::Serialize;

use super::uds_server::{ColumnJson, SCHEMA_VERSION, WindowJson};
use super::{EXIT_EMPTY, EXIT_OK, ExecutedQuery, ExplainOutput, OutputFormat, format_rfc3339_ns};

/// CLI NDJSON header line (`schemas/sql-meta.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliNdjsonHeader<'a> {
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub engine: &'a str,
    pub table: &'a str,
    pub columns: &'a [ColumnJson],
    pub window: Option<WindowRfc3339>,
    pub rows_read: usize,
    pub truncated: bool,
}

/// CLI NDJSON row line (`schemas/sql-row.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliNdjsonRow {
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub row: BTreeMap<String, serde_json::Value>,
}

/// CLI `--format json` envelope (`schemas/sql-json.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliJsonEnvelope<'a> {
    pub schema_version: u32,
    pub engine: &'a str,
    pub table: &'a str,
    pub columns: &'a [ColumnJson],
    pub window: Option<WindowRfc3339>,
    pub rows_read: usize,
    pub truncated: bool,
    pub rows: Vec<BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowRfc3339 {
    pub from: String,
    pub to: String,
    pub from_ns: i64,
    pub to_ns: i64,
}

impl From<&WindowJson> for WindowRfc3339 {
    fn from(w: &WindowJson) -> Self {
        Self {
            from: format_rfc3339_ns(w.from_ns),
            to: format_rfc3339_ns(w.to_ns),
            from_ns: w.from_ns,
            to_ns: w.to_ns,
        }
    }
}

/// Converts a positional row into a keyed JSON map using `columns`.
#[must_use]
pub fn row_to_object(
    columns: &[ColumnJson],
    values: &[serde_json::Value],
) -> BTreeMap<String, serde_json::Value> {
    let mut map = BTreeMap::new();
    for (idx, col) in columns.iter().enumerate() {
        let v = values.get(idx).cloned().unwrap_or(serde_json::Value::Null);
        map.insert(col.name.clone(), v);
    }
    map
}

/// Formats one cell for human-readable table or TSV output.
#[must_use]
pub fn format_cell(col_ty: &str, val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "-".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => {
            if col_ty == "timestamp"
                && let Some(ns) = n.as_i64()
            {
                return format_rfc3339_ns(ns);
            }
            if col_ty == "duration"
                && let Some(ns) = n.as_i64()
            {
                return format_duration_human(ns);
            }
            if let Some(f) = n.as_f64()
                && n.as_i64().is_none()
            {
                return format!("{f:.4}");
            }
            n.to_string()
        }
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        serde_json::Value::Object(_) => val.to_string(),
    }
}

#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable duration formatting accepts f64 precision"
)]
pub fn format_duration_human(ns: i64) -> String {
    let abs = ns.unsigned_abs();
    let sign = if ns < 0 { "-" } else { "" };
    if abs < 1_000 {
        format!("{sign}{abs}ns")
    } else if abs < 1_000_000 {
        format!("{sign}{:.1}us", (abs as f64) / 1_000.0)
    } else if abs < 1_000_000_000 {
        format!("{sign}{:.2}ms", (abs as f64) / 1_000_000.0)
    } else {
        format!("{sign}{:.3}s", (abs as f64) / 1_000_000_000.0)
    }
}

/// Prints an `ExecutedQuery` to `out` in `format`, emitting window/table metadata to `err`.
#[expect(
    clippy::too_many_lines,
    reason = "renders JSON, NDJSON, TSV, and aligned table formats with shared window/footer metadata"
)]
pub fn render_query_result<W: Write, E: Write>(
    result: &ExecutedQuery,
    format: OutputFormat,
    out: &mut W,
    err: &mut E,
) -> Result<()> {
    if let Some(w) = &result.window {
        let _ = writeln!(
            err,
            "table={} engine={} rows={} window={}..{}",
            result.table,
            result.engine,
            result.rows.len(),
            format_rfc3339_ns(w.from_ns),
            format_rfc3339_ns(w.to_ns),
        );
    } else {
        let _ = writeln!(
            err,
            "table={} engine={} rows={}",
            result.table,
            result.engine,
            result.rows.len(),
        );
    }
    if result.truncated {
        let _ = writeln!(
            err,
            "warning: result was truncated; narrow the window or add LIMIT"
        );
    }

    match format {
        OutputFormat::Ndjson => {
            let hdr = CliNdjsonHeader {
                schema_version: SCHEMA_VERSION,
                kind: "header",
                engine: &result.engine,
                table: &result.table,
                columns: &result.columns,
                window: result.window.as_ref().map(WindowRfc3339::from),
                rows_read: result.rows.len(),
                truncated: result.truncated,
            };
            serde_json::to_writer(&mut *out, &hdr)?;
            out.write_all(b"\n")?;
            for r in &result.rows {
                let row_obj = CliNdjsonRow {
                    schema_version: SCHEMA_VERSION,
                    kind: "row",
                    row: row_to_object(&result.columns, r),
                };
                serde_json::to_writer(&mut *out, &row_obj)?;
                out.write_all(b"\n")?;
            }
        }
        OutputFormat::Json => {
            let rows = result
                .rows
                .iter()
                .map(|r| row_to_object(&result.columns, r))
                .collect();
            let env = CliJsonEnvelope {
                schema_version: SCHEMA_VERSION,
                engine: &result.engine,
                table: &result.table,
                columns: &result.columns,
                window: result.window.as_ref().map(WindowRfc3339::from),
                rows_read: result.rows.len(),
                truncated: result.truncated,
                rows,
            };
            serde_json::to_writer_pretty(&mut *out, &env)?;
            out.write_all(b"\n")?;
        }
        OutputFormat::Tsv => {
            let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
            writeln!(out, "{}", names.join("\t"))?;
            for r in &result.rows {
                let cells: Vec<String> = result
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let v = r.get(i).unwrap_or(&serde_json::Value::Null);
                        format_cell(&c.ty, v).replace(['\t', '\n', '\r'], " ")
                    })
                    .collect();
                writeln!(out, "{}", cells.join("\t"))?;
            }
        }
        OutputFormat::Table => {
            let mut widths: Vec<usize> = result.columns.iter().map(|c| c.name.len()).collect();
            let mut rendered: Vec<Vec<String>> = Vec::with_capacity(result.rows.len());
            for r in &result.rows {
                let mut cells = Vec::with_capacity(result.columns.len());
                for (i, c) in result.columns.iter().enumerate() {
                    let v = r.get(i).unwrap_or(&serde_json::Value::Null);
                    let cell = format_cell(&c.ty, v).replace(['\n', '\r'], " ");
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(cell.chars().count().min(80));
                    }
                    cells.push(cell);
                }
                rendered.push(cells);
            }
            for (i, c) in result.columns.iter().enumerate() {
                if i > 0 {
                    write!(out, "  ")?;
                }
                let w = widths.get(i).copied().unwrap_or(c.name.len());
                write!(out, "{:<width$}", c.name, width = w)?;
            }
            writeln!(out)?;
            for cells in &rendered {
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        write!(out, "  ")?;
                    }
                    let w = widths.get(i).copied().unwrap_or(cell.len());
                    write!(out, "{cell:<w$}")?;
                }
                writeln!(out)?;
            }
        }
    }
    Ok(())
}

/// Prints an `ExplainOutput` in JSON/NDJSON or human-readable form.
pub fn render_explain<W: Write>(
    explain: &ExplainOutput,
    format: OutputFormat,
    out: &mut W,
) -> Result<()> {
    match format {
        OutputFormat::Json | OutputFormat::Ndjson => {
            serde_json::to_writer_pretty(&mut *out, explain)?;
            out.write_all(b"\n")?;
        }
        OutputFormat::Table | OutputFormat::Tsv => {
            writeln!(out, "sql: {}", explain.sql)?;
            writeln!(out, "engine: {}", explain.engine)?;
            writeln!(out, "table: {}", explain.table)?;
            if let Some(w) = &explain.window {
                writeln!(
                    out,
                    "window: {} .. {}",
                    format_rfc3339_ns(w.from_ns),
                    format_rfc3339_ns(w.to_ns)
                )?;
            }
            writeln!(out, "translated_sql: {}", explain.translated_sql)?;
            if !explain.params.is_empty() {
                writeln!(out, "params: [{}]", explain.params.join(", "))?;
            }
        }
    }
    Ok(())
}

/// Converts a query execution exit status into `ExitCode`.
#[must_use]
pub fn exit_code_for_rows(row_count: usize) -> ExitCode {
    if row_count == 0 {
        ExitCode::from(EXIT_EMPTY)
    } else {
        ExitCode::from(EXIT_OK)
    }
}

/// Escapes a string literal for embedding inside single quotes in Microscope SQL.
#[must_use]
pub fn sql_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// Validates that an extra `--fields` column name is a simple identifier or `map['key']`.
pub fn validate_field_expr(field: &str) -> Result<String> {
    let trimmed = field.trim();
    if trimmed.is_empty() {
        bail!("empty column name in --fields");
    }
    // Allow simple identifier (`service`, `pod`, `pid`) or `attrs['k']` / `labels['k']` / `resource['k']`.
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Ok(trimmed.to_owned());
    }
    for prefix in ["attrs[", "labels[", "resource["] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(']')
            && inner.len() >= 2
            && inner.starts_with('\'')
            && inner.ends_with('\'')
        {
            return Ok(trimmed.to_owned());
        }
    }
    bail!(
        "invalid --fields entry '{trimmed}': expected column identifier or attrs['key']/labels['key']/resource['key']"
    );
}

pub(crate) fn render_trace_profile_samples<W: Write>(
    samples: &[super::commands::TraceProfileSample],
    is_remote: bool,
    out: &mut W,
) -> Result<()> {
    if samples.is_empty() {
        return Ok(());
    }
    let total_samples: u64 = samples.iter().map(|s| s.samples).sum();
    let word = if total_samples == 1 {
        "sample"
    } else {
        "samples"
    };
    if is_remote && total_samples > 0 {
        let total_w: u64 = samples.iter().map(|s| s.weight).sum();
        let per_sample =
            format_duration_human(i64::try_from(total_w / total_samples).unwrap_or(i64::MAX));
        writeln!(
            out,
            "\nProfile samples (time overlap only, {total_samples} {word}, ~{per_sample}/sample):"
        )?;
    } else {
        writeln!(
            out,
            "\nProfile samples (time overlap only, {total_samples} {word}):"
        )?;
    }
    for s in samples {
        let unit = if s.samples == 1 { "sample" } else { "samples" };
        if is_remote && s.tid == 0 {
            let dur = format_duration_human(i64::try_from(s.weight).unwrap_or(i64::MAX));
            writeln!(
                out,
                "  {} {unit} (~{dur} est. CPU)  {}",
                s.samples, s.function
            )?;
        } else {
            writeln!(
                out,
                "  tid={}  {} {unit} (weight={})  {}",
                s.tid, s.samples, s.weight, s.function
            )?;
        }
    }
    Ok(())
}

pub(crate) fn extract_span_exceptions(
    events_val: Option<&serde_json::Value>,
) -> Vec<super::commands::TraceSpanException> {
    let Some(events) = events_val.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ev in events {
        let name = ev
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let attrs = ev.get("attrs").and_then(serde_json::Value::as_object);
        let exc_type = attrs
            .and_then(|a| a.get("exception.type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let exc_msg = attrs
            .and_then(|a| a.get("exception.message"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        if (name == "exception" || !exc_type.is_empty() || !exc_msg.is_empty())
            && (!exc_type.is_empty() || !exc_msg.is_empty())
        {
            out.push(super::commands::TraceSpanException {
                exception_type: exc_type.to_owned(),
                message: exc_msg.to_owned(),
            });
        }
    }
    out
}

pub(crate) fn render_trace_text<W: Write>(
    view: &super::commands::TraceViewOutput,
    is_remote: bool,
    out: &mut W,
) -> Result<()> {
    writeln!(
        out,
        "Trace {} ({} spans, {} logs, {} profile hotspots)",
        view.trace_id,
        view.span_count,
        view.log_count,
        view.profile_samples.len()
    )?;
    if !view.spans.is_empty() {
        writeln!(out, "\nSpans:")?;
        for sp in &view.spans {
            let indent = "  ".repeat(sp.depth.min(16));
            let err_tag = if sp.status == "error" { " [ERROR]" } else { "" };
            writeln!(
                out,
                "  {indent}{} {} ({}){}  [{}]",
                sp.service,
                sp.name,
                format_duration_human(sp.duration_ns),
                err_tag,
                sp.span_id
            )?;
            if !sp.exceptions.is_empty() {
                for exc in &sp.exceptions {
                    match (exc.exception_type.is_empty(), exc.message.is_empty()) {
                        (false, false) => {
                            writeln!(
                                out,
                                "    {indent}exception: {}: {}",
                                exc.exception_type, exc.message
                            )?;
                        }
                        (false, true) => {
                            writeln!(out, "    {indent}exception: {}", exc.exception_type)?;
                        }
                        (true, false) => {
                            writeln!(out, "    {indent}exception: {}", exc.message)?;
                        }
                        (true, true) => {}
                    }
                }
            } else if sp.status == "error" && !sp.status_message.trim().is_empty() {
                writeln!(out, "    {indent}error: {}", sp.status_message.trim())?;
            }
        }
    }
    if !view.logs.is_empty() {
        writeln!(out, "\nLogs:")?;
        for log in &view.logs {
            let ts = log
                .get("ts")
                .and_then(serde_json::Value::as_i64)
                .map_or_else(|| "-".to_owned(), format_rfc3339_ns);
            let svc = log
                .get("service")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let sev = log
                .get("severity")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let body = log
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            writeln!(out, "  {ts}  {svc}  {sev}  {body}")?;
        }
    }
    render_trace_profile_samples(&view.profile_samples, is_remote, out)?;
    Ok(())
}
