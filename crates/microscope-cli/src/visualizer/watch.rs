//! Live preview rendering, HTML escaping, and streaming SSE server for
//! `microscope visualizer watch`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use http_body::Frame;
use microscope_visual::{
    Anchor, Control, Drawing, HostValue, Payload, Shape, ShapeBody, VisualEngine, encode_value,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use super::{BuildArgs, WatchArgs, format_kb, run_build};

fn json_to_host(value: &Value) -> HostValue {
    match value {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(*b),
        Value::Number(n) => n.as_i64().map_or_else(
            || HostValue::Num(n.as_f64().unwrap_or(0.0)),
            |i| HostValue::Int(i128::from(i)),
        ),
        Value::String(s) => HostValue::Str(s.clone()),
        Value::Array(items) => HostValue::List(items.iter().map(json_to_host).collect()),
        Value::Object(map) => HostValue::Record(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_host(v)))
                .collect(),
        ),
    }
}

fn default_palette_json() -> Value {
    json!({
        "ink": "#1b2230",
        "ink2": "#3f4756",
        "ink3": "#565e6d",
        "paper": "#f6f7f9",
        "surface": "#ffffff",
        "line": "#d8dce3",
        "accent": "#2463c4",
        "changed": "#a85b00",
        "good": "#1f7a4d",
        "bad": "#c0322b",
        "series": ["#2463c4", "#d97b1c", "#3b8f4e", "#c9a21b", "#8a54c2", "#1c97a0", "#d977a8", "#6a5a3a"],
        "heat": ["#f2f5fb", "#d2dff3", "#a8c1e8", "#7a9fdb", "#2463c4", "#214f95", "#1e3966"]
    })
}

pub(super) struct DrawPreview {
    pub(super) summary: String,
    pub(super) svg: Option<String>,
    pub(super) controls: Vec<String>,
    pub(super) error: Option<String>,
}

fn format_control_badge(ctrl: &Control) -> String {
    match ctrl {
        Control::Slider {
            name,
            least,
            most,
            now,
        } => format!("{name}: {now} ({least}..{most})"),
        Control::Toggle { name, now } => format!("{name}: {}", if *now { "on" } else { "off" }),
        Control::Choice { name, options, now } => {
            let current = options.get(*now).map_or("", String::as_str);
            format!("{name}: {current}")
        }
    }
}

pub(super) fn draw_preview(
    bytes: &[u8],
    name: Option<&str>,
    input: &Value,
    width: u32,
    height: u32,
) -> Result<DrawPreview> {
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(bytes)
        .map_err(|e| anyhow!("compile failed: {e}"))?;
    let target = match name {
        Some(n) => n,
        None => compiled
            .names()
            .first()
            .map(String::as_str)
            .ok_or_else(|| anyhow!("module exports no visualizers"))?,
    };
    let which = compiled
        .index_of(target)
        .ok_or_else(|| anyhow!("visualizer `{target}` not found in module"))?;
    let request = json!({
        "input": input,
        "context": {
            "previous": null,
            "paths": {},
            "width": width,
            "height": height,
            "theme": "light",
            "palette": default_palette_json(),
            "zones": []
        },
        "state": {
            "controls": {},
            "selected": null
        }
    });
    let encoded = encode_value(&json_to_host(&request));
    let row_count = input.get("rows").and_then(Value::as_array).map(Vec::len);
    let answer = compiled
        .draw(which, &encoded, row_count)
        .map_err(|e| anyhow!("draw failed: {e}"))?;
    let controls: Vec<String> = answer.controls.iter().map(format_control_badge).collect();
    let control_count = controls.len();
    match answer.payload {
        Payload::Drawing(d) => {
            let cap = d.caption.as_deref().unwrap_or("(no caption)");
            let summary = format!(
                "{target}: {}x{}, {} marks, {control_count} controls, caption: {cap}",
                d.width,
                d.height,
                d.shapes.len()
            );
            let svg = render_drawing_svg(&d);
            Ok(DrawPreview {
                summary,
                svg: Some(svg),
                controls,
                error: None,
            })
        }
        Payload::Error(msg) => Ok(DrawPreview {
            summary: format!("{target}: error ({control_count} controls): {msg}"),
            svg: None,
            controls,
            error: Some(msg),
        }),
    }
}

#[cfg(test)]
pub(super) fn draw_summary(
    bytes: &[u8],
    name: Option<&str>,
    input: &Value,
    width: u32,
    height: u32,
) -> Result<String> {
    draw_preview(bytes, name, input, width, height).map(|p| p.summary)
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn write_shape_attrs(out: &mut String, shape: &Shape) {
    if let Some(fill) = shape.fill {
        let _ = write!(out, " fill=\"{}\"", fill.to_css());
    } else {
        out.push_str(" fill=\"none\"");
    }
    if let Some(stroke) = shape.stroke {
        let _ = write!(out, " stroke=\"{}\"", stroke.to_css());
    }
    if let Some(sw) = shape.stroke_width {
        let _ = write!(out, " stroke-width=\"{sw}\"");
    }
    if let Some(op) = shape.opacity {
        let _ = write!(out, " opacity=\"{op}\"");
    }
    if !shape.dash.is_empty() {
        out.push_str(" stroke-dasharray=\"");
        for (i, d) in shape.dash.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{d}");
        }
        out.push('"');
    }
}

fn write_points_attr(out: &mut String, pts: &[f64]) {
    out.push_str(" points=\"");
    for (i, pair) in pts.as_chunks::<2>().0.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{},{}", pair[0], pair[1]);
    }
    out.push('"');
}

#[expect(
    clippy::too_many_lines,
    reason = "renders all 9 ShapeBody variants to SVG"
)]
fn write_shape_svg(out: &mut String, shape: &Shape) {
    let title_elem = shape
        .title
        .as_deref()
        .map(|t| format!("<title>{}</title>", escape_html(t)))
        .unwrap_or_default();
    match &shape.body {
        ShapeBody::Rect {
            x,
            y,
            width,
            height,
            radius,
        } => {
            let _ = write!(
                out,
                "<rect x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\""
            );
            if let Some(r) = radius {
                let _ = write!(out, " rx=\"{r}\" ry=\"{r}\"");
            }
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</rect>");
        }
        ShapeBody::Circle { x, y, r } => {
            let _ = write!(out, "<circle cx=\"{x}\" cy=\"{y}\" r=\"{r}\"");
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</circle>");
        }
        ShapeBody::Line { x1, y1, x2, y2 } => {
            let _ = write!(out, "<line x1=\"{x1}\" y1=\"{y1}\" x2=\"{x2}\" y2=\"{y2}\"");
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</line>");
        }
        ShapeBody::Polyline { points } => {
            out.push_str("<polyline");
            write_points_attr(out, points);
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</polyline>");
        }
        ShapeBody::Polygon { points } => {
            out.push_str("<polygon");
            write_points_attr(out, points);
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</polygon>");
        }
        ShapeBody::Path { d } => {
            let _ = write!(out, "<path d=\"{}\"", escape_html(d));
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</path>");
        }
        ShapeBody::Text {
            x,
            y,
            text,
            size,
            weight,
            mono,
            anchor,
            middle_baseline,
        } => {
            let anchor_str = match anchor {
                Anchor::Start => "start",
                Anchor::Middle => "middle",
                Anchor::End => "end",
            };
            let baseline = if *middle_baseline {
                "central"
            } else {
                "alphabetic"
            };
            let _ = write!(
                out,
                "<text x=\"{x}\" y=\"{y}\" text-anchor=\"{anchor_str}\" dominant-baseline=\"{baseline}\""
            );
            if let Some(sz) = size {
                let _ = write!(out, " font-size=\"{sz}\"");
            }
            if let Some(w) = weight {
                let _ = write!(out, " font-weight=\"{w}\"");
            }
            if *mono {
                out.push_str(" font-family=\"ui-monospace,monospace\"");
            }
            write_shape_attrs(out, shape);
            let _ = write!(out, ">{title_elem}{}</text>", escape_html(text));
        }
        ShapeBody::Group { x, y, shapes } => {
            let _ = write!(out, "<g transform=\"translate({x},{y})\"");
            if let Some(op) = shape.opacity {
                let _ = write!(out, " opacity=\"{op}\"");
            }
            out.push('>');
            out.push_str(&title_elem);
            for child in shapes {
                write_shape_svg(out, child);
            }
            out.push_str("</g>");
        }
        ShapeBody::Image {
            x,
            y,
            width,
            height,
            columns,
            rows,
            pixels,
            ..
        } => {
            let total = usize::try_from(*columns)
                .ok()
                .and_then(|c| usize::try_from(*rows).ok().and_then(|r| c.checked_mul(r)))
                .unwrap_or(usize::MAX);
            if total <= 4096 && *columns > 0 && *rows > 0 {
                let cw = *width / f64::from(*columns);
                let ch = *height / f64::from(*rows);
                let _ = write!(out, "<g>{title_elem}");
                for r in 0..*rows {
                    for c in 0..*columns {
                        let idx = (r as usize * *columns as usize + c as usize) * 4;
                        if let Some([red, grn, blu, alpha]) = pixels
                            .get(idx..idx + 4)
                            .and_then(|s| <[u8; 4]>::try_from(s).ok())
                        {
                            let px = f64::from(c).mul_add(cw, *x);
                            let py = f64::from(r).mul_add(ch, *y);
                            let op = f64::from(alpha) / 255.0;
                            let _ = write!(
                                out,
                                "<rect x=\"{px}\" y=\"{py}\" width=\"{cw}\" height=\"{ch}\" \
                                 fill=\"#{red:02x}{grn:02x}{blu:02x}\" fill-opacity=\"{op:.3}\"/>"
                            );
                        }
                    }
                }
                out.push_str("</g>");
            } else {
                let _ = write!(
                    out,
                    "<rect x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" \
                     fill=\"#e5e7eb\" stroke=\"#9ca3af\">{title_elem}</rect>"
                );
            }
        }
    }
}

fn render_drawing_svg(drawing: &Drawing) -> String {
    let mut out = String::with_capacity(512);
    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" width=\"{}\" height=\"{}\">",
        drawing.width, drawing.height, drawing.width, drawing.height
    );
    if let Some(cap) = &drawing.caption {
        let _ = write!(out, "<desc>{}</desc>", escape_html(cap));
    }
    for shape in &drawing.shapes {
        write_shape_svg(&mut out, shape);
    }
    out.push_str("</svg>");
    out
}

fn watch_fingerprint(root: &Path) -> BTreeMap<PathBuf, (u64, Option<SystemTime>)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "rs" | "toml" | "c" | "h" | "zig" | "json") {
                out.insert(path, (meta.len(), meta.modified().ok()));
            }
        } else if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git" | "node_modules") {
                continue;
            }
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
    out
}

#[derive(Clone)]
pub(super) struct WatchSnapshot {
    pub(super) summary: String,
    pub(super) svg: Option<String>,
    pub(super) controls: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) version: u64,
}

impl WatchSnapshot {
    fn to_event_json(&self) -> String {
        json!({
            "summary": self.summary,
            "svg": self.svg,
            "controls": self.controls,
            "error": self.error,
            "version": self.version,
        })
        .to_string()
    }
}

#[derive(Clone)]
pub(super) struct WatchState {
    pub(super) snapshot: Arc<Mutex<WatchSnapshot>>,
    pub(super) wasm: Arc<Mutex<Vec<u8>>>,
    pub(super) tx: broadcast::Sender<String>,
}

struct SseStreamBody {
    rx: mpsc::Receiver<Bytes>,
}

impl http_body::Body for SseStreamBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(super) async fn watch_index(State(state): State<WatchState>) -> Response {
    let snap = state.snapshot.lock().map_or_else(
        |_| WatchSnapshot {
            summary: String::new(),
            svg: None,
            controls: Vec::new(),
            error: None,
            version: 0,
        },
        |s| s.clone(),
    );
    let safe_summary = escape_html(&snap.summary);
    let initial_stage = snap.svg.as_deref().map_or_else(
        || {
            let msg = snap.error.as_deref().unwrap_or("No preview available.");
            format!("<p class=\"err\">{}</p>", escape_html(msg))
        },
        ToOwned::to_owned,
    );
    let mut initial_controls = String::new();
    for c in &snap.controls {
        let _ = write!(
            initial_controls,
            "<span class=\"badge\">{}</span>",
            escape_html(c)
        );
    }
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>microscope visualizer watch</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:860px;margin:2rem auto;padding:0 1rem;color:#1b2230;background:#f6f7f9}}\
         pre{{background:#ffffff;border:1px solid #d8dce3;padding:0.75rem 1rem;border-radius:6px;white-space:pre-wrap}}\
         #stage{{background:#ffffff;border:1px solid #d8dce3;border-radius:6px;padding:1rem;margin:1rem 0;overflow:auto}}\
         #controls{{display:flex;gap:0.5rem;flex-wrap:wrap;margin:0.5rem 0}}\
         .badge{{background:#e8eef9;color:#1b2230;padding:0.2rem 0.6rem;border-radius:999px;font-size:0.85rem}}\
         .err{{color:#c0322b;font-weight:600}}</style>\
         <h1>microscope visualizer watch</h1>\
         <pre id=\"summary\">{safe_summary}</pre>\
         <div id=\"controls\">{initial_controls}</div>\
         <div id=\"stage\">{initial_stage}</div>\
         <script>\
         const sum = document.getElementById('summary');\
         const ctrls = document.getElementById('controls');\
         const stage = document.getElementById('stage');\
         const parser = new DOMParser();\
         const ev = new EventSource('/events');\
         ev.onmessage = (e) => {{\
           let d; try {{ d = JSON.parse(e.data); }} catch {{ sum.textContent = e.data; return; }}\
           sum.textContent = d.summary || '';\
           ctrls.replaceChildren(...(d.controls || []).map((c) => {{\
             const s = document.createElement('span'); s.className = 'badge'; s.textContent = c; return s;\
           }}));\
           if (d.svg) {{\
             const doc = parser.parseFromString(d.svg, 'image/svg+xml');\
             const root = doc.documentElement;\
             if (root && root.nodeName === 'svg') stage.replaceChildren(document.importNode(root, true));\
           }} else {{\
             const p = document.createElement('p'); p.className = 'err';\
             p.textContent = d.error || 'Build or draw failed'; stage.replaceChildren(p);\
           }}\
         }};\
         </script>"
    );
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; object-src 'none'; base-uri 'none'",
                ),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        html,
    )
        .into_response()
}

async fn watch_wasm(State(state): State<WatchState>) -> Response {
    let bytes = state.wasm.lock().map(|b| b.clone()).unwrap_or_default();
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/wasm"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response()
}

pub(super) async fn watch_events(State(state): State<WatchState>) -> Response {
    let (tx, rx) = mpsc::channel::<Bytes>(16);
    let mut bcast = state.tx.subscribe();
    let snapshot_ref = state.snapshot;

    tokio::spawn(async move {
        let initial = snapshot_ref
            .lock()
            .map_or_else(|_| "{}".to_owned(), |s| s.to_event_json());
        let first = Bytes::from(format!("data: {}\n\n", initial.replace('\n', " ")));
        if tx.send(first).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                recv = bcast.recv() => {
                    match recv {
                        Ok(payload) => {
                            let frame = Bytes::from(format!("data: {}\n\n", payload.replace('\n', " ")));
                            if tx.send(frame).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let latest = snapshot_ref
                                .lock()
                                .map_or_else(|_| "{}".to_owned(), |s| s.to_event_json());
                            let frame = Bytes::from(format!("data: {}\n\n", latest.replace('\n', " ")));
                            if tx.send(frame).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                () = tokio::time::sleep(Duration::from_secs(15)) => {
                    if tx.send(Bytes::from_static(b": keepalive\n\n")).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                HeaderValue::from_static("no"),
            ),
        ],
        Body::new(SseStreamBody { rx }),
    )
        .into_response()
}

fn load_input(path: Option<&Path>) -> Result<Value> {
    match path {
        Some(p) => {
            let text = fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
            serde_json::from_str(&text).with_context(|| format!("parse {}", p.display()))
        }
        None => Ok(json!({ "values": [12, 48, 30, 82, 61] })),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "coordinates initial build, HTTP server, and watch loop"
)]
pub async fn run_watch(args: &WatchArgs) -> Result<()> {
    let build_args = BuildArgs {
        path: args.path.clone(),
        out: args.out.clone(),
        check: false,
    };
    let input = load_input(args.input.as_deref())?;
    let built = run_build(&build_args)?;
    let preview = draw_preview(
        &built.bytes,
        args.name.as_deref(),
        &input,
        args.width,
        args.height,
    )?;
    let kb = format_kb(built.bytes.len());
    let first_report = format!(
        "built {} ({kb}) in {} ms — {}",
        built.out_path.display(),
        built.elapsed.as_millis(),
        preview.summary
    );
    println!("{first_report}");
    if args.once {
        return Ok(());
    }

    let (tx, _) = broadcast::channel::<String>(16);
    let mut version = 1_u64;
    let state = WatchState {
        snapshot: Arc::new(Mutex::new(WatchSnapshot {
            summary: first_report,
            svg: preview.svg,
            controls: preview.controls,
            error: preview.error,
            version,
        })),
        wasm: Arc::new(Mutex::new(built.bytes)),
        tx: tx.clone(),
    };
    let app = Router::new()
        .route("/", get(watch_index))
        .route(
            "/visualizer-frame",
            get(|| async { crate::web::frame::response() }),
        )
        .route("/visualizer.wasm", get(watch_wasm))
        .route("/events", get(watch_events))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", args.port))
        .await
        .context("bind preview server")?;
    let addr = listener.local_addr()?;
    println!("watching {} at http://{addr}", args.path.display());

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await;
    });

    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("install SIGINT handler")?;
    let mut last = watch_fingerprint(&args.path);
    loop {
        tokio::select! {
            _ = sigint.recv() => break,
            () = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
        let now = watch_fingerprint(&args.path);
        if now == last {
            continue;
        }
        last = now;
        version += 1;
        let next_snap = match run_build(&build_args) {
            Ok(rebuilt) => {
                let kb = format_kb(rebuilt.bytes.len());
                if let Ok(mut guard) = state.wasm.lock() {
                    guard.clone_from(&rebuilt.bytes);
                }
                match draw_preview(
                    &rebuilt.bytes,
                    args.name.as_deref(),
                    &input,
                    args.width,
                    args.height,
                ) {
                    Ok(p) => WatchSnapshot {
                        summary: format!(
                            "rebuilt {} ({kb}) in {} ms — {}",
                            rebuilt.out_path.display(),
                            rebuilt.elapsed.as_millis(),
                            p.summary
                        ),
                        svg: p.svg,
                        controls: p.controls,
                        error: p.error,
                        version,
                    },
                    Err(err) => WatchSnapshot {
                        summary: format!("draw error: {err}"),
                        svg: None,
                        controls: Vec::new(),
                        error: Some(err.to_string()),
                        version,
                    },
                }
            }
            Err(err) => WatchSnapshot {
                summary: format!("build error: {err}"),
                svg: None,
                controls: Vec::new(),
                error: Some(err.to_string()),
                version,
            },
        };
        println!("{}", next_snap.summary);
        let event_json = next_snap.to_event_json();
        if let Ok(mut guard) = state.snapshot.lock() {
            *guard = next_snap;
        }
        let _ = tx.send(event_json);
    }

    let _ = stop_tx.send(());
    let _ = server.await;
    Ok(())
}
