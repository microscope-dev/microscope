//! `microscope visualizer new | build | watch`: author workflow for zero-import
//! WebAssembly visualizers (`microscope_visual_v1`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use clap::{Args, Subcommand, ValueEnum};
use microscope_visual::{HostValue, Payload, VisualEngine, encode_value};
use serde_json::{Value, json};
use tokio::sync::broadcast;

#[derive(Clone, Args)]
pub struct VisualizerArgs {
    #[command(subcommand)]
    pub command: VisualizerCommand,
}

#[derive(Clone, Subcommand)]
pub enum VisualizerCommand {
    /// Scaffold a new WebAssembly visualizer in Rust, C, or Zig.
    New(NewArgs),

    /// Compile a visualizer to `.wasm` and verify it has zero imports.
    Build(BuildArgs),

    /// Rebuild on save, print a `wasmi` draw summary, and live-reload a browser preview.
    Watch(WatchArgs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Lang {
    Rust,
    C,
    Zig,
}

#[derive(Clone, Args)]
pub struct NewArgs {
    /// Visualizer name, such as `pool` or `team/routes`.
    pub name: String,

    /// Source language for the starter template.
    #[arg(long, value_enum, default_value_t = Lang::Rust)]
    pub lang: Lang,

    /// Directory to write the visualizer into (defaults to `.microscope/views`).
    #[arg(long, default_value = ".microscope/views")]
    pub dir: PathBuf,

    /// Path to `sdk/rust-visualizer` for offline/in-repo Rust builds.
    #[arg(long)]
    pub sdk: Option<PathBuf>,
}

#[derive(Clone, Args)]
pub struct BuildArgs {
    /// Visualizer directory (with `Cargo.toml`) or `.c`/`.zig` source file.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Destination `.wasm` path (defaults to `<name>.wasm` beside the source).
    #[arg(short, long)]
    pub out: Option<PathBuf>,

    /// Rebuild and verify the output matches the existing `.wasm` file byte-for-byte.
    #[arg(long)]
    pub check: bool,
}

#[derive(Clone, Args)]
pub struct WatchArgs {
    /// Visualizer directory (with `Cargo.toml`) or `.c`/`.zig` source file.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Destination `.wasm` path (defaults to `<name>.wasm` beside the source).
    #[arg(short, long)]
    pub out: Option<PathBuf>,

    /// Exported visualizer name to draw (defaults to the first exported name).
    #[arg(long)]
    pub name: Option<String>,

    /// Optional JSON file providing the `input` object for preview draws.
    #[arg(long)]
    pub input: Option<PathBuf>,

    /// Preview width in pixels.
    #[arg(long, default_value_t = 640)]
    pub width: u32,

    /// Preview height in pixels.
    #[arg(long, default_value_t = 240)]
    pub height: u32,

    /// Port for the live-reloading preview server (`0` chooses any open port).
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// Build, validate, draw once under `wasmi`, print the summary, and exit.
    #[arg(long)]
    pub once: bool,
}

fn format_kb(len: usize) -> String {
    let bytes = f64::from(u32::try_from(len).unwrap_or(u32::MAX));
    format!("{:.1} KB", bytes / 1024.0)
}

pub async fn run(args: &VisualizerArgs) -> Result<()> {
    match &args.command {
        VisualizerCommand::New(new_args) => run_new(new_args),
        VisualizerCommand::Build(build_args) => {
            let built = run_build(build_args)?;
            let kb = format_kb(built.bytes.len());
            if build_args.check {
                println!(
                    "verified {} ({kb}, exports: {}) in {} ms",
                    built.out_path.display(),
                    built.names.join(", "),
                    built.elapsed.as_millis()
                );
            } else {
                println!(
                    "built {} ({kb}, exports: {}) in {} ms",
                    built.out_path.display(),
                    built.names.join(", "),
                    built.elapsed.as_millis()
                );
            }
            Ok(())
        }
        VisualizerCommand::Watch(watch_args) => run_watch(watch_args).await,
    }
}

fn find_workspace_sdk(start: &Path, sub: &str) -> Option<PathBuf> {
    let mut cur = fs::canonicalize(start).ok()?;
    loop {
        let candidate = cur.join("sdk").join(sub);
        if candidate.exists() {
            return Some(candidate);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn sanitize_crate_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "visualizer".to_owned()
    } else {
        out
    }
}

fn scaffold_rust(args: &NewArgs, stem: &str) -> Result<()> {
    let dir = args.dir.join(stem);
    let src = dir.join("src");
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    fs::create_dir_all(&src)?;
    let sdk_path = args
        .sdk
        .clone()
        .or_else(|| find_workspace_sdk(&args.dir, "rust-visualizer"))
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| find_workspace_sdk(&cwd, "rust-visualizer"))
        });
    let dep_line = sdk_path.map_or_else(
        || "microscope-visualizer = \"0.1\"".to_owned(),
        |path| {
            format!(
                "microscope-visualizer = {{ path = {:?} }}",
                path.display().to_string()
            )
        },
    );
    let cargo_toml = format!(
        "\
[package]
name = \"{stem}\"
version = \"0.1.0\"
edition = \"2024\"
publish = false

[lib]
crate-type = [\"cdylib\"]

[dependencies]
{dep_line}

[profile.release]
opt-level = \"s\"
lto = \"fat\"
codegen-units = 1
panic = \"abort\"
strip = \"symbols\"
"
    );
    let lib_rs = format!(
        "\
use microscope_visualizer::{{Anchor, Context, Drawing, Input, Marks, Rect, Result, Text}};

fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {{
    let threshold = ctx.slider(\"Threshold\", 0.0..=100.0, 50.0);
    let values = input
        .list(\"values\")
        .or_else(|_| input.list(\"rows\"))
        .unwrap_or_default();

    let width = f64::from(ctx.width.max(120));
    let height = 160.0;
    let mut marks = Marks::new();
    let count = values.len().max(1);
    let step = (width - 24.0) / count as f64;

    for (i, item) in values.iter().enumerate() {{
        let v = item.raw().number().unwrap_or(0.0).clamp(0.0, 100.0);
        let h = (v / 100.0) * (height - 40.0);
        let x = 12.0 + i as f64 * step;
        let fill = if v >= threshold {{
            ctx.theme.bad
        }} else {{
            ctx.theme.accent
        }};
        marks.add(
            Rect::new(x..(x + (step - 4.0).max(2.0)), (height - 20.0 - h)..(height - 20.0))
                .fill(fill)
                .tooltip(format!(\"item {{i}}: {{v:.1}}\"))
                .shows(item),
        );
    }}

    marks.add(
        Text::new([12.0, 16.0], format!(\"{name} (threshold {{threshold:.0}})\"))
            .size(12.0)
            .anchor(Anchor::Left)
            .fill(ctx.theme.ink),
    );

    Ok(Drawing {{
        width: ctx.width.max(120),
        height: height as u32,
        marks,
        caption: Some(format!(\"{{}} values\", values.len())),
    }})
}}

microscope_visualizer::visualizers! {{
    \"{name}\" => draw,
}}
",
        name = args.name
    );
    fs::write(dir.join("Cargo.toml"), cargo_toml)?;
    fs::write(src.join("lib.rs"), lib_rs)?;
    println!("created Rust visualizer in {}", dir.display());
    println!("next: microscope visualizer build {}", dir.display());
    Ok(())
}

fn scaffold_c(args: &NewArgs, stem: &str) -> Result<()> {
    let file = args.dir.join(format!("{stem}.c"));
    if file.exists() {
        bail!("{} already exists", file.display());
    }
    let source = format!(
        "\
#include \"microscope_visualizer.h\"

MICROSCOPE_VISUALIZERS(\"{name}\")

__attribute__((export_name(\"draw\")))
uint64_t draw(uint32_t which) {{
    mv_writer w;
    if (which != 0) return mv_error(&w, \"unknown visualizer\");
    mv_begin_drawing(&w, 240.0, 80.0, \"{name}\", 2);
    mv_rect(&w, 12.0, 16.0, 120.0, 40.0, 4.0, mv_rgb(0x24, 0x63, 0xc4), \"{name}\", \"rows[0]\");
    mv_text(&w, 20.0, 40.0, \"{name}\", 12.0, mv_rgb(0xff, 0xff, 0xff));
    return mv_finish(&w);
}}
",
        name = args.name
    );
    fs::write(&file, source)?;
    println!("created C visualizer at {}", file.display());
    println!("next: microscope visualizer build {}", file.display());
    Ok(())
}

fn scaffold_zig(args: &NewArgs, stem: &str) -> Result<()> {
    let file = args.dir.join(format!("{stem}.zig"));
    if file.exists() {
        bail!("{} already exists", file.display());
    }
    let source = format!(
        "\
const mv = @import(\"microscope_visualizer\");

comptime {{
    _ = mv.reserve;
    asm (mv.namesSection(\"{name}\"));
}}

export fn draw(which: u32) u64 {{
    var w: mv.Writer = .{{}};
    if (which != 0) return w.err(\"unknown visualizer\");
    w.beginDrawing(240.0, 80.0, \"{name}\", 2);
    w.rect(12.0, 16.0, 120.0, 40.0, 4.0, mv.rgb(0x24, 0x63, 0xc4), \"{name}\", \"rows[0]\");
    w.text(20.0, 40.0, \"{name}\", 12.0, mv.rgb(0xff, 0xff, 0xff));
    return w.finish();
}}
",
        name = args.name
    );
    fs::write(&file, source)?;
    println!("created Zig visualizer at {}", file.display());
    println!("next: microscope visualizer build {}", file.display());
    Ok(())
}

pub fn run_new(args: &NewArgs) -> Result<()> {
    if !microscope_visual::is_visualizer_name(&args.name) {
        bail!(
            "invalid visualizer name `{}`: use 1..64 lowercase letters, digits, `-`, or `_` (with an optional `namespace/` prefix)",
            args.name
        );
    }
    fs::create_dir_all(&args.dir)
        .with_context(|| format!("cannot create {}", args.dir.display()))?;
    let stem = sanitize_crate_name(args.name.rsplit('/').next().unwrap_or(&args.name));

    match args.lang {
        Lang::Rust => scaffold_rust(args, &stem),
        Lang::C => scaffold_c(args, &stem),
        Lang::Zig => scaffold_zig(args, &stem),
    }
}

pub struct BuiltVisualizer {
    pub out_path: PathBuf,
    pub bytes: Vec<u8>,
    pub names: Vec<String>,
    pub elapsed: Duration,
}

enum SourceKind {
    RustDir(PathBuf),
    CFile(PathBuf),
    ZigFile(PathBuf),
}

fn detect_source(path: &Path) -> Result<SourceKind> {
    let canonical =
        fs::canonicalize(path).with_context(|| format!("cannot find {}", path.display()))?;
    if canonical.is_dir() {
        if canonical.join("Cargo.toml").is_file() {
            return Ok(SourceKind::RustDir(canonical));
        }
        bail!(
            "{} has no Cargo.toml (pass a Rust crate directory, or a .c/.zig file)",
            canonical.display()
        );
    }
    match canonical.extension().and_then(|e| e.to_str()) {
        Some("toml") if canonical.file_name().is_some_and(|n| n == "Cargo.toml") => Ok(
            SourceKind::RustDir(canonical.parent().unwrap_or(&canonical).to_path_buf()),
        ),
        Some("rs") => {
            let mut cur = canonical.parent().map(Path::to_path_buf);
            while let Some(dir) = cur {
                if dir.join("Cargo.toml").is_file() {
                    return Ok(SourceKind::RustDir(dir));
                }
                cur = dir.parent().map(Path::to_path_buf);
            }
            bail!(
                "no Cargo.toml found above {} (wrap Rust visualizers in a crate)",
                canonical.display()
            );
        }
        Some("c") => Ok(SourceKind::CFile(canonical)),
        Some("zig") => Ok(SourceKind::ZigFile(canonical)),
        _ => bail!(
            "unsupported visualizer source {} (expected a Cargo directory, .c, or .zig)",
            canonical.display()
        ),
    }
}

fn default_out_path(kind: &SourceKind) -> PathBuf {
    match kind {
        SourceKind::RustDir(dir) => {
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("visualizer");
            dir.parent().unwrap_or(dir).join(format!("{name}.wasm"))
        }
        SourceKind::CFile(file) | SourceKind::ZigFile(file) => file.with_extension("wasm"),
    }
}

fn cargo_package_name(manifest: &Path) -> Result<String> {
    let text =
        fs::read_to_string(manifest).with_context(|| format!("read {}", manifest.display()))?;
    let parsed: toml::Value =
        toml::from_str(&text).with_context(|| format!("parse {}", manifest.display()))?;
    let name = parsed
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| anyhow!("{}: missing [package].name", manifest.display()))?;
    Ok(name.replace('-', "_"))
}

fn build_rust(dir: &Path) -> Result<Vec<u8>> {
    let manifest = dir.join("Cargo.toml");
    let lib_stem = cargo_package_name(&manifest)?;
    let mut cmd = Command::new("cargo");
    cmd.args([
        "build",
        "--quiet",
        "--manifest-path",
        manifest.to_str().unwrap_or("Cargo.toml"),
        "--target",
        "wasm32-unknown-unknown",
        "--release",
    ])
    .env(
        "RUSTFLAGS",
        format!("--remap-path-prefix={}=/visualizer", dir.display()),
    )
    .env_remove("CARGO_TARGET_DIR");
    let output = cmd.output().context("invoke cargo for wasm32 build")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("cargo build failed:\n{}", stderr.trim());
    }
    let artifact = dir
        .join("target/wasm32-unknown-unknown/release")
        .join(format!("{lib_stem}.wasm"));
    fs::read(&artifact).with_context(|| format!("read compiled artifact {}", artifact.display()))
}

fn build_c(file: &Path) -> Result<Vec<u8>> {
    let sdk_c = find_workspace_sdk(file.parent().unwrap_or_else(|| Path::new(".")), "c")
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| find_workspace_sdk(&cwd, "c"))
        })
        .ok_or_else(|| anyhow!("cannot locate sdk/c/microscope_visualizer.h"))?;
    let tmp = std::env::temp_dir().join(format!("microscope-vis-c-{}.wasm", std::process::id()));
    let output = Command::new("zig")
        .args([
            "cc",
            "--target=wasm32-freestanding",
            "-Os",
            "-nostdlib",
            "-Wl,--no-entry",
            "-Wl,--export-dynamic",
            "-Wl,-z,stack-size=65536",
            &format!("-I{}", sdk_c.display()),
            file.to_str().unwrap_or(""),
            "-o",
            tmp.to_str().unwrap_or(""),
        ])
        .output()
        .context("invoke zig cc")?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        bail!(
            "zig cc failed:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let bytes = fs::read(&tmp)?;
    let _ = fs::remove_file(&tmp);
    Ok(bytes)
}

fn build_zig(file: &Path) -> Result<Vec<u8>> {
    let sdk_zig = find_workspace_sdk(file.parent().unwrap_or_else(|| Path::new(".")), "zig")
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| find_workspace_sdk(&cwd, "zig"))
        })
        .map(|d| d.join("microscope_visualizer.zig"))
        .ok_or_else(|| anyhow!("cannot locate sdk/zig/microscope_visualizer.zig"))?;
    let tmp = std::env::temp_dir().join(format!("microscope-vis-zig-{}.wasm", std::process::id()));
    let output = Command::new("zig")
        .args([
            "build-exe",
            "-target",
            "wasm32-freestanding",
            "-O",
            "ReleaseSmall",
            "-fno-entry",
            "-rdynamic",
            "--stack",
            "65536",
            "--dep",
            "microscope_visualizer",
            &format!("-Mroot={}", file.display()),
            &format!("-Mmicroscope_visualizer={}", sdk_zig.display()),
            &format!("-femit-bin={}", tmp.display()),
        ])
        .output()
        .context("invoke zig build-exe")?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        bail!(
            "zig build-exe failed:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let bytes = fs::read(&tmp)?;
    let _ = fs::remove_file(&tmp);
    Ok(bytes)
}

pub fn run_build(args: &BuildArgs) -> Result<BuiltVisualizer> {
    let started = Instant::now();
    let kind = detect_source(&args.path)?;
    let out_path = args.out.clone().unwrap_or_else(|| default_out_path(&kind));

    let bytes = match &kind {
        SourceKind::RustDir(dir) => build_rust(dir)?,
        SourceKind::CFile(file) => build_c(file)?,
        SourceKind::ZigFile(file) => build_zig(file)?,
    };

    // Always validate through `microscope_visual::VisualEngine` (zero imports, valid custom section).
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(&bytes)
        .map_err(|e| anyhow!("invalid visualizer module: {e}"))?;
    let names = compiled.names().to_vec();

    if args.check {
        let existing = fs::read(&out_path).with_context(|| {
            format!(
                "--check: existing {} not found; run `microscope visualizer build` first",
                out_path.display()
            )
        })?;
        if existing != bytes {
            bail!(
                "--check failed: rebuilt module ({} bytes) differs from {} ({} bytes)",
                bytes.len(),
                out_path.display(),
                existing.len()
            );
        }
    } else {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, &bytes).with_context(|| format!("write {}", out_path.display()))?;
    }

    Ok(BuiltVisualizer {
        out_path,
        bytes,
        names,
        elapsed: started.elapsed(),
    })
}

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

fn draw_summary(
    bytes: &[u8],
    name: Option<&str>,
    input: &Value,
    width: u32,
    height: u32,
) -> Result<String> {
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
    let controls = answer.controls.len();
    match answer.payload {
        Payload::Drawing(d) => {
            let cap = d.caption.as_deref().unwrap_or("(no caption)");
            Ok(format!(
                "{target}: {}x{}, {} marks, {controls} controls, caption: {cap}",
                d.width,
                d.height,
                d.shapes.len()
            ))
        }
        Payload::Error(msg) => Ok(format!("{target}: error ({controls} controls): {msg}")),
    }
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
struct WatchState {
    summary: Arc<Mutex<String>>,
    wasm: Arc<Mutex<Vec<u8>>>,
    tx: broadcast::Sender<String>,
}

async fn watch_index(State(state): State<WatchState>) -> Response {
    let summary = state.summary.lock().map(|s| s.clone()).unwrap_or_default();
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>microscope visualizer watch</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:760px;margin:2rem auto;padding:0 1rem}}\
         pre{{background:#f4f6f9;padding:1rem;border-radius:6px;white-space:pre-wrap}}</style>\
         <h1>microscope visualizer watch</h1>\
         <pre id=\"summary\">{summary}</pre>\
         <script>\
         const s = document.getElementById('summary');\
         const ev = new EventSource('/events');\
         ev.onmessage = (e) => {{ s.textContent = e.data; }};\
         </script>"
    );
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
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

async fn watch_events(State(state): State<WatchState>) -> Response {
    let mut rx = state.tx.subscribe();
    let msg = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| state.summary.lock().map(|s| s.clone()).unwrap_or_default());
    let body = format!("data: {}\n\n", msg.replace('\n', " "));
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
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

pub async fn run_watch(args: &WatchArgs) -> Result<()> {
    let build_args = BuildArgs {
        path: args.path.clone(),
        out: args.out.clone(),
        check: false,
    };
    let input = load_input(args.input.as_deref())?;
    let built = run_build(&build_args)?;
    let line = draw_summary(
        &built.bytes,
        args.name.as_deref(),
        &input,
        args.width,
        args.height,
    )?;
    let kb = format_kb(built.bytes.len());
    let first_report = format!(
        "built {} ({kb}) in {} ms — {line}",
        built.out_path.display(),
        built.elapsed.as_millis()
    );
    println!("{first_report}");
    if args.once {
        return Ok(());
    }

    let (tx, _) = broadcast::channel::<String>(16);
    let state = WatchState {
        summary: Arc::new(Mutex::new(first_report)),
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
        let report = match run_build(&build_args) {
            Ok(rebuilt) => {
                let kb = format_kb(rebuilt.bytes.len());
                if let Ok(mut guard) = state.wasm.lock() {
                    guard.clone_from(&rebuilt.bytes);
                }
                match draw_summary(
                    &rebuilt.bytes,
                    args.name.as_deref(),
                    &input,
                    args.width,
                    args.height,
                ) {
                    Ok(summary) => format!(
                        "rebuilt {} ({kb}) in {} ms — {summary}",
                        rebuilt.out_path.display(),
                        rebuilt.elapsed.as_millis()
                    ),
                    Err(err) => format!("draw error: {err}"),
                }
            }
            Err(err) => format!("build error: {err}"),
        };
        println!("{report}");
        if let Ok(mut guard) = state.summary.lock() {
            guard.clone_from(&report);
        }
        let _ = tx.send(report);
    }

    let _ = stop_tx.send(());
    let _ = server.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "microscope-vis-test-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("repo root")
            .to_path_buf()
    }

    #[test]
    fn new_build_check_and_warm_rebuild_roundtrip_rust() {
        let dir = scratch_dir("rust");
        let sdk = repo_root().join("sdk/rust-visualizer");
        run_new(&NewArgs {
            name: "demo-bars".to_owned(),
            lang: Lang::Rust,
            dir: dir.clone(),
            sdk: Some(sdk),
        })
        .expect("scaffold Rust visualizer");

        let crate_dir = dir.join("demo-bars");
        let out_wasm = dir.join("demo-bars.wasm");
        let first = run_build(&BuildArgs {
            path: crate_dir.clone(),
            out: Some(out_wasm.clone()),
            check: false,
        })
        .expect("first build");
        assert_eq!(first.names, vec!["demo-bars".to_owned()]);
        assert!(out_wasm.is_file());

        // --check verifies reproducible build matches committed bytes.
        run_build(&BuildArgs {
            path: crate_dir.clone(),
            out: Some(out_wasm.clone()),
            check: true,
        })
        .expect("reproducible check passes");

        // Warm draw under wasmi via draw_summary succeeds and reports marks + controls.
        let summary = draw_summary(
            &first.bytes,
            None,
            &json!({ "values": [10, 80, 40] }),
            640,
            240,
        )
        .expect("draw summary");
        assert!(summary.contains("demo-bars:"), "{summary}");
        assert!(summary.contains("1 controls"), "{summary}");
        assert!(summary.contains("3 values"), "{summary}");

        // Warm incremental rebuild after touching lib.rs completes quickly.
        let lib = crate_dir.join("src/lib.rs");
        let text = fs::read_to_string(&lib).expect("read lib.rs");
        fs::write(&lib, text.replace("values", "items")).expect("edit lib.rs");
        let warm = run_build(&BuildArgs {
            path: crate_dir,
            out: Some(out_wasm),
            check: false,
        })
        .expect("warm rebuild");
        assert!(
            warm.elapsed < Duration::from_secs(10),
            "warm rebuild took {:?}",
            warm.elapsed
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_and_build_work_for_c_and_zig() {
        let dir = scratch_dir("c-zig");
        for (lang, name, ext) in [(Lang::C, "c-demo", "c"), (Lang::Zig, "zig-demo", "zig")] {
            run_new(&NewArgs {
                name: name.to_owned(),
                lang,
                dir: dir.clone(),
                sdk: None,
            })
            .expect("scaffold");
            let src = dir.join(format!("{name}.{ext}"));
            let built = run_build(&BuildArgs {
                path: src,
                out: None,
                check: false,
            })
            .expect("build");
            assert_eq!(built.names, vec![name.to_owned()]);
            let summary = draw_summary(&built.bytes, None, &json!({}), 320, 120).expect("draw");
            assert!(summary.contains(name), "{summary}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
