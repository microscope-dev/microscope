//! `microscope visualizer new | build | watch`: author workflow for zero-import
//! WebAssembly visualizers (`microscope_visual_v1`).

mod watch;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Subcommand};
use microscope_visual::VisualEngine;

pub use watch::run_watch;

#[derive(Clone, Args)]
pub struct VisualizerArgs {
    #[command(subcommand)]
    pub command: VisualizerCommand,
}

#[derive(Clone, Subcommand)]
pub enum VisualizerCommand {
    /// Scaffold a new Rust WebAssembly visualizer.
    New(NewArgs),

    /// Compile a visualizer to `.wasm` and verify it has zero imports.
    Build(BuildArgs),

    /// Rebuild on save, print a `wasmi` draw summary, and live-reload a browser preview.
    Watch(WatchArgs),
}

#[derive(Clone, Args)]
pub struct NewArgs {
    /// Visualizer name, such as `pool` or `team/routes`.
    pub name: String,

    /// Directory to write the visualizer into (defaults to `.microscope/views`).
    #[arg(long, default_value = ".microscope/views")]
    pub dir: PathBuf,

    /// Path to `sdk/rust-visualizer` for offline/in-repo Rust builds.
    #[arg(long)]
    pub sdk: Option<PathBuf>,
}

#[derive(Clone, Args)]
pub struct BuildArgs {
    /// Visualizer crate directory (with `Cargo.toml`) or a Rust source file inside it.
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
    /// Visualizer crate directory (with `Cargo.toml`) or a Rust source file inside it.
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

pub(super) fn format_kb(len: usize) -> String {
    let bytes = f64::from(u32::try_from(len).unwrap_or(u32::MAX));
    format!("{:.1} KB", bytes / 1024.0)
}

pub async fn run(args: &VisualizerArgs) -> Result<()> {
    match &args.command {
        VisualizerCommand::New(new_args) => run_new(new_args),
        VisualizerCommand::Build(build_args) => {
            let built = run_build(build_args)?;
            let kb = format_kb(built.bytes.len());
            let verb = if build_args.check {
                "verified"
            } else {
                "built"
            };
            println!(
                "{verb} {} ({kb}, exports: {}) in {} ms",
                built.out_path.display(),
                built.names.join(", "),
                built.elapsed.as_millis()
            );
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

#[expect(
    clippy::too_many_lines,
    reason = "embeds starter Cargo.toml and lib.rs templates"
)]
fn scaffold_rust(args: &NewArgs, stem: &str) -> Result<()> {
    let dir = args.dir.join(stem);
    let src = dir.join("src");
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    let sdk_path = match &args.sdk {
        Some(explicit) => {
            let canonical = fs::canonicalize(explicit)
                .with_context(|| format!("--sdk path {} does not exist", explicit.display()))?;
            if !canonical.join("Cargo.toml").is_file() {
                bail!(
                    "--sdk path {} does not contain a Cargo.toml",
                    canonical.display()
                );
            }
            Some(canonical)
        }
        None => find_workspace_sdk(&args.dir, "rust-visualizer").or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| find_workspace_sdk(&cwd, "rust-visualizer"))
        }),
    };
    let (dep_comment, dep_line) = sdk_path.as_ref().map_or_else(
        || {
            (
                "# Point `path` at a local `sdk/rust-visualizer` checkout (or pass `--sdk <path>` to `new`).\n",
                "microscope-visualizer = \"0.1\"".to_owned(),
            )
        },
        |path| {
            (
                "",
                format!(
                    "microscope-visualizer = {{ path = {:?} }}",
                    path.display().to_string()
                ),
            )
        },
    );
    fs::create_dir_all(&src)?;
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
{dep_comment}{dep_line}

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
    if sdk_path.is_none() {
        eprintln!(
            "note: no local `sdk/rust-visualizer` checkout was found; \
             re-run with `--sdk <path-to-sdk/rust-visualizer>` or update `{}` before building offline",
            dir.join("Cargo.toml").display()
        );
    }
    println!("next: microscope visualizer build {}", dir.display());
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
    scaffold_rust(args, &stem)
}

pub struct BuiltVisualizer {
    pub out_path: PathBuf,
    pub bytes: Vec<u8>,
    pub names: Vec<String>,
    pub elapsed: Duration,
}

fn detect_rust_dir(path: &Path) -> Result<PathBuf> {
    let canonical =
        fs::canonicalize(path).with_context(|| format!("cannot find {}", path.display()))?;
    if canonical.is_dir() {
        if canonical.join("Cargo.toml").is_file() {
            return Ok(canonical);
        }
        bail!(
            "{} has no Cargo.toml (pass a Rust visualizer crate directory)",
            canonical.display()
        );
    }
    match canonical.extension().and_then(|e| e.to_str()) {
        Some("toml") if canonical.file_name().is_some_and(|n| n == "Cargo.toml") => {
            Ok(canonical.parent().unwrap_or(&canonical).to_path_buf())
        }
        Some("rs") => {
            let mut cur = canonical.parent().map(Path::to_path_buf);
            while let Some(dir) = cur {
                if dir.join("Cargo.toml").is_file() {
                    return Ok(dir);
                }
                cur = dir.parent().map(Path::to_path_buf);
            }
            bail!(
                "no Cargo.toml found above {} (wrap Rust visualizers in a crate)",
                canonical.display()
            );
        }
        _ => bail!(
            "unsupported visualizer source {} (expected a Rust Cargo directory or .rs file)",
            canonical.display()
        ),
    }
}

fn default_out_path(dir: &Path) -> PathBuf {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("visualizer");
    dir.parent().unwrap_or(dir).join(format!("{name}.wasm"))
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

pub fn run_build(args: &BuildArgs) -> Result<BuiltVisualizer> {
    let started = Instant::now();
    let dir = detect_rust_dir(&args.path)?;
    let out_path = args.out.clone().unwrap_or_else(|| default_out_path(&dir));
    let bytes = build_rust(&dir)?;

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
