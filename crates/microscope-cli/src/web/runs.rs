//! Read-only access to the run selected when the server started.

use std::{net::Shutdown, sync::Arc};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
    routing::{get, post},
};
use microscope_agent::telemetry::normalizer::unix_now_ns;
use microscope_sql::{format_query, parse};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{App, Target, file, json_response, text};
use crate::telemetry_cli::{
    FollowStreamEvent, QueryTarget, commands, consume_ndjson_stream, execute_query, explain_query,
    local_follow, target_for_run_dir, uds_server::ChannelBody,
};

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/run", get(read))
        .route("/api/run/schema", get(read))
        .route("/api/run/query", post(read))
        .route("/api/run/explain", post(read))
        .route("/api/run/follow", post(read))
        .route("/api/captures/0", get(read))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    sql: String,
    from_ns: Option<String>,
    to_ns: Option<String>,
    service: Option<String>,
    environment: Option<String>,
    trace_id: Option<String>,
}

impl Request {
    fn window(&self) -> Result<(i64, i64)> {
        let from = self
            .from_ns
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()?
            .unwrap_or_default();
        let to = self
            .to_ns
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()?
            .unwrap_or_else(unix_now_ns);
        anyhow::ensure!(from <= to, "to_ns must be >= from_ns");
        Ok((from, to))
    }

    fn sql(self, from: i64, to: i64) -> Result<String> {
        if self.service.is_none()
            && self.environment.is_none()
            && self.trace_id.is_none()
            && self.from_ns.is_none()
            && self.to_ns.is_none()
        {
            return Ok(self.sql);
        }
        // Build predicates before type checking and aggregation. The live recorder takes SQL text.
        let mut query = parse(&self.sql)?;
        query.narrow(
            self.service.as_deref(),
            self.environment.as_deref(),
            self.trace_id.as_deref(),
            self.from_ns.map(|_| from),
            self.to_ns.map(|_| to),
        );
        Ok(format_query(&query))
    }
}

#[derive(Default, Deserialize)]
struct Metadata {
    run_id: Option<String>,
    started_at_ns: Option<i64>,
    ended_at_ns: Option<i64>,
}

fn error(status: StatusCode, message: &str) -> Response {
    json_response(status, &json!({"error": message}))
}

async fn read(
    State(app): State<Arc<App>>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let origin = text(&headers, header::ORIGIN);
    if app.role(&headers).is_none()
        || ((method == Method::POST || headers.contains_key(header::ORIGIN))
            && !app.origins.allows(text(&headers, header::HOST), origin))
    {
        return error(
            StatusCode::FORBIDDEN,
            "open the link microscope web printed",
        );
    }
    let request = if method == Method::POST {
        let Ok(req) = serde_json::from_slice::<Request>(&body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "expected sql and optional from_ns, to_ns, service, environment, trace_id strings",
            );
        };
        Some(req)
    } else {
        None
    };

    match tokio::task::spawn_blocking(move || dispatch(&app, uri.path(), request)).await {
        Ok(Ok(mut response)) => {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }
        Ok(Err(e)) if e.is::<std::io::Error>() || e.is::<duckdb::Error>() => {
            error(StatusCode::SERVICE_UNAVAILABLE, "run read failed")
        }
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "run reader failed"),
    }
}

fn dispatch(app: &App, path: &str, request: Option<Request>) -> Result<Response> {
    let Target::Run {
        directory,
        dashboard,
    } = &app.target
    else {
        return Ok(error(StatusCode::NOT_FOUND, "no run selected"));
    };
    let capture = directory.join("profile.usprof");
    let has_capture = capture.symlink_metadata().is_ok_and(|m| m.is_file());
    if path == "/api/captures/0" {
        return Ok(if has_capture {
            file(std::fs::read(capture)?, "application/octet-stream")
        } else {
            error(StatusCode::NOT_FOUND, "no profile for this run")
        });
    }

    // Recheck liveness on every request, without ever falling back to the CLI's default server.
    let Ok(target) = target_for_run_dir(directory.clone()) else {
        return Ok(error(StatusCode::SERVICE_UNAVAILABLE, "run unavailable"));
    };
    let Some(request) = request else {
        if path == "/api/run/schema" {
            let mut attributes =
                execute_query(&target, &commands::attributes_sql(None), 0, unix_now_ns()).ok();
            if let Some(result) = &mut attributes {
                for row in &mut result.rows {
                    lossless(row);
                }
            }
            return Ok(json_response(
                StatusCode::OK,
                &json!(commands::schema_output(None, attributes.as_ref())),
            ));
        }
        let meta: Metadata = std::fs::read(directory.join("meta.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        return Ok(json_response(
            StatusCode::OK,
            &json!({
                "run_id": meta.run_id.or_else(|| directory.file_name()?.to_str().map(str::to_owned)),
                "active": matches!(target, QueryTarget::LocalUds { .. }),
                "started_at_ns": meta.started_at_ns.map(|n| n.to_string()),
                "ended_at_ns": meta.ended_at_ns.map(|n| n.to_string()),
                "capture": has_capture.then_some("/api/captures/0"),
                "dashboard": dashboard,
            }),
        ));
    };

    if path == "/api/run/follow" && request.to_ns.is_some() {
        return Ok(error(StatusCode::BAD_REQUEST, "follow has no end time"));
    }
    let (from, to) = request.window()?;
    let sql = request.sql(from, to)?;
    match path {
        "/api/run/query" => {
            let mut result = execute_query(&target, &sql, from, to)?;
            for row in &mut result.rows {
                lossless(row);
            }
            Ok(json_response(
                StatusCode::OK,
                &json!({"columns": result.columns, "rows": result.rows, "truncated": result.truncated}),
            ))
        }
        "/api/run/explain" => {
            let mut plan = json!(explain_query(&target, &sql, from, to)?);
            if let Some(Value::Object(window)) = plan.get_mut("window") {
                for n in window.values_mut() {
                    *n = Value::String(n.to_string());
                }
            }
            Ok(json_response(StatusCode::OK, &plan))
        }
        "/api/run/follow" => {
            let QueryTarget::LocalUds { sock_path, .. } = target else {
                return Ok(error(StatusCode::CONFLICT, "cannot follow a finished run"));
            };
            let (reader, cancel) = local_follow(&sock_path, &sql, from)?;
            let (tx, rx) = mpsc::channel(32);
            tokio::spawn(stream(reader, cancel, tx, app.shutdown.clone()));
            Ok((
                [(header::CONTENT_TYPE, "application/x-ndjson")],
                Body::new(ChannelBody { rx }),
            )
                .into_response())
        }
        _ => Ok(error(StatusCode::NOT_FOUND, "unknown operation")),
    }
}

// JSON.parse would round nanosecond timestamps and large counters.
fn lossless(row: &mut [Value]) {
    for cell in row {
        if cell.is_i64() || cell.is_u64() {
            *cell = Value::String(cell.to_string());
        }
    }
}

async fn stream(
    reader: impl std::io::BufRead + Send + 'static,
    cancel: std::os::unix::net::UnixStream,
    tx: mpsc::Sender<Bytes>,
    mut shutdown: watch::Receiver<()>,
) {
    let sender = tx.clone();
    let worker = tokio::task::spawn_blocking(move || {
        consume_ndjson_stream(reader, &mut |event| {
            let frame = match event {
                FollowStreamEvent::Meta(meta) => json!({"type":"meta", "columns":meta.columns}),
                FollowStreamEvent::Row(mut values) => {
                    lossless(&mut values);
                    json!({"type":"row", "values":values})
                }
            };
            Ok(sender
                .blocking_send(Bytes::from(format!("{frame}\n")))
                .is_ok())
        })
    });
    tokio::select! {
        result = worker => {
            if !matches!(result, Ok(Ok(()))) {
                let _ = tx.send(Bytes::from_static(b"{\"error\":\"follow failed\"}\n")).await;
            }
        }
        () = tx.closed() => {}
        _ = shutdown.changed() => {}
    }
    let _ = cancel.shutdown(Shutdown::Both);
}
