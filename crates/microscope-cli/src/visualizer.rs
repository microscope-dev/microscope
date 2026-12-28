//! `microscope visualizer new | build | watch`: author workflow for zero-import
//! WebAssembly visualizers (`microscope_visual_v1`).

mod watch;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use microscope_visual::VisualEngine;

pub use watch::run_watch;

const EMBEDDED_C_SDK: &str = include_str!("../../../sdk/c/microscope_visualizer.h");
const EMBEDDED_ZIG_SDK: &str = include_str!("../../../sdk/zig/microscope_visualizer.zig");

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

struct TempBuildDir {
    path: PathBuf,
}

impl TempBuildDir {
    fn create(prefix: &str) -> Result<Self> {
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let mut rnd = [0_u8; 12];
            getrandom::fill(&mut rnd)
                .map_err(|e| anyhow!("generate random temp directory name: {e}"))?;
            let mut hex = String::with_capacity(24);
            for b in rnd {
                let _ = write!(hex, "{b:02x}");
            }
            let candidate = base.join(format!("microscope-{prefix}-{hex}"));
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("create private temp directory {}", candidate.display())
                    });
                }
            }
        }
        bail!("failed to create a unique private temp directory after 32 attempts")
    }

    fn write_exclusive(&self, file_name: &str, contents: &str) -> Result<PathBuf> {
        let path = self.path.join(file_name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(contents.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempBuildDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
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

fn scaffold_c(args: &NewArgs, stem: &str) -> Result<()> {
    let file = args.dir.join(format!("{stem}.c"));
    if file.exists() {
        bail!("{} already exists", file.display());
    }
    let source = format!(
        r#"#include "microscope_visualizer.h"

MICROSCOPE_VISUALIZERS("{name}")

__attribute__((export_name("draw")))
uint64_t draw(uint32_t which) {{
    if (which != 0) return mv_error("unknown visualizer");

    mv_message msg;
    mv_parse_message(&msg);

    mv_drawing d = mv_drawing_new();
    double threshold = mv_slider(&d, &msg.ctx, "Threshold", 0.0, 100.0, 50.0);

    const char *path_prefix = "values";
    mv_val values = mv_val_get(msg.input, "values");
    if (!mv_val_is_valid(values)) {{
        values = mv_val_get(msg.input, "rows");
        path_prefix = "rows";
    }}

    uint32_t len = mv_val_is_valid(values) ? mv_val_len(values) : 0u;
    double width = msg.ctx.width > 120.0 ? msg.ctx.width : 120.0;
    double height = 160.0;

    mv_buf cap;
    mv_buf_init(&cap);
    mv_buf_fmt_u64(&cap, len);
    mv_buf_cstr(&cap, " values");
    mv_begin_drawing_n(&d, width, height, (const char *)cap.data, cap.len);

    uint32_t denom = len > 0u ? len : 1u;
    double step = (width - 24.0) / (double)denom;
    double bar_w = step - 4.0;
    if (bar_w < 2.0) bar_w = 2.0;

    mv_buf tip;
    mv_buf_init(&tip);
    mv_buf shows;
    mv_buf_init(&shows);

    mv_list_iter it = mv_list_iter_init(values);
    mv_val item;
    uint32_t i = 0;
    while (mv_list_iter_next(&it, &item)) {{
        double v = 0.0;
        if (!mv_val_as_f64(item, &v)) v = 0.0;
        v = mv_clamp(v, 0.0, 100.0);
        double h = (v / 100.0) * (height - 40.0);
        double x = 12.0 + (double)i * step;
        uint32_t fill = (v >= threshold) ? msg.ctx.theme.bad : msg.ctx.theme.accent;

        mv_buf_clear(&tip);
        mv_buf_cstr(&tip, "item ");
        mv_buf_fmt_u64(&tip, i);
        mv_buf_cstr(&tip, ": ");
        mv_buf_fmt_f64(&tip, v, 1u);

        mv_buf_clear(&shows);
        mv_buf_cstr(&shows, path_prefix);
        mv_buf_u8(&shows, '[');
        mv_buf_fmt_u64(&shows, i);
        mv_buf_u8(&shows, ']');

        mv_look look = mv_look_fill(fill);
        look = mv_look_with_tooltip_n(look, (const char *)tip.data, tip.len);
        look = mv_look_with_shows_n(look, (const char *)shows.data, shows.len);
        mv_rect(&d, x, height - 20.0 - h, bar_w, h, 2.0, look);
        i++;
    }}

    mv_buf title;
    mv_buf_init(&title);
    mv_buf_cstr(&title, "{name} (threshold ");
    mv_buf_fmt_f64(&title, threshold, 0u);
    mv_buf_u8(&title, ')');
    mv_text_opts opts = mv_text_opts_default();
    opts.size = 12.0;
    opts.anchor = MV_ANCHOR_LEFT;
    mv_text_n(&d, 12.0, 16.0, (const char *)title.data, title.len, opts, mv_look_fill(msg.ctx.theme.ink));

    return mv_finish(&d);
}}
"#,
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
        r#"const std = @import("std");
const mv = @import("microscope_visualizer");

pub const panic = mv.panic;

comptime {{
    _ = mv.reserve;
    _ = mv.last_panic;
    asm (mv.namesSection("{name}"));
}}

export fn draw(which: u32) u64 {{
    if (which != 0) return mv.err("unknown visualizer");

    const msg = mv.Message.parse();
    var d = mv.Drawing.init();
    const threshold = d.slider(&msg.ctx, "Threshold", 0.0, 100.0, 50.0);

    var path_prefix: []const u8 = "values";
    const maybe_values = msg.input.get("values") orelse blk: {{
        path_prefix = "rows";
        break :blk msg.input.get("rows");
    }};

    const len: usize = if (maybe_values) |vals| vals.len() else 0;
    const width: f64 = @max(msg.ctx.width, 120.0);
    const height: f64 = 160.0;

    var cap_buf: [64]u8 = undefined;
    const caption = std.fmt.bufPrint(&cap_buf, "{{d}} values", .{{len}}) catch "{name}";
    d.beginDrawing(width, height, caption);

    const denom: f64 = @floatFromInt(@max(len, 1));
    const step = (width - 24.0) / denom;
    const bar_w = @max(step - 4.0, 2.0);

    if (maybe_values) |vals| {{
        var it = vals.listIter();
        var i: usize = 0;
        while (it.next()) |item| : (i += 1) {{
            const raw = item.asF64() orelse 0.0;
            const v = std.math.clamp(raw, 0.0, 100.0);
            const h = (v / 100.0) * (height - 40.0);
            const x = 12.0 + @as(f64, @floatFromInt(i)) * step;
            const fill = if (v >= threshold) msg.ctx.theme.bad else msg.ctx.theme.accent;

            var tip_buf: [64]u8 = undefined;
            const tip = std.fmt.bufPrint(&tip_buf, "item {{d}}: {{d:.1}}", .{{ i, v }}) catch "item";
            var shows_buf: [64]u8 = undefined;
            const shows = std.fmt.bufPrint(&shows_buf, "{{s}}[{{d}}]", .{{ path_prefix, i }}) catch "values[0]";

            d.rect(x, height - 20.0 - h, bar_w, h, 2.0, .{{
                .fill = fill,
                .tooltip = tip,
                .meaning = .{{ .shows = shows }},
            }});
        }}
    }}

    var title_buf: [128]u8 = undefined;
    const title = std.fmt.bufPrint(&title_buf, "{name} (threshold {{d:.0}})", .{{threshold}}) catch "{name}";
    d.text(12.0, 16.0, title, .{{ .size = 12.0, .anchor = .left }}, mv.Look.fromFill(msg.ctx.theme.ink));

    return d.finish();
}}
"#,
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

fn build_c_with_clang(file: &Path, include_dir: &Path, out_wasm: &Path) -> Result<Vec<u8>> {
    let obj_path = include_dir.join("out.o");
    let compile = Command::new("clang")
        .args([
            "--target=wasm32",
            "-ffreestanding",
            "-Os",
            "-c",
            &format!("-I{}", include_dir.display()),
            file.to_str().unwrap_or(""),
            "-o",
            obj_path.to_str().unwrap_or(""),
        ])
        .output();
    let compile = match compile {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "neither `zig` nor `clang` was found in PATH; install Zig or Clang + lld to build C visualizers"
            );
        }
        Err(err) => return Err(err).context("invoke clang"),
    };
    if !compile.status.success() {
        bail!(
            "clang failed:\n{}",
            String::from_utf8_lossy(&compile.stderr).trim()
        );
    }

    match Command::new("wasm-ld")
        .args([
            "--no-entry",
            "--export-dynamic",
            "-z",
            "stack-size=65536",
            obj_path.to_str().unwrap_or(""),
            "-o",
            out_wasm.to_str().unwrap_or(""),
        ])
        .output()
    {
        Ok(linked) => {
            if !linked.status.success() {
                bail!(
                    "wasm-ld failed:\n{}",
                    String::from_utf8_lossy(&linked.stderr).trim()
                );
            }
            return fs::read(out_wasm)
                .with_context(|| format!("read compiled artifact {}", out_wasm.display()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Fall back to clang's integrated linker driver when `wasm-ld` is not directly on PATH.
        }
        Err(err) => return Err(err).context("invoke wasm-ld"),
    }

    let linked = Command::new("clang")
        .args([
            "--target=wasm32",
            "-ffreestanding",
            "-Os",
            "-nostdlib",
            "-Wl,--no-entry",
            "-Wl,--export-dynamic",
            "-Wl,-z,stack-size=65536",
            obj_path.to_str().unwrap_or(""),
            "-o",
            out_wasm.to_str().unwrap_or(""),
        ])
        .output()
        .context("invoke clang linker for wasm32")?;
    if !linked.status.success() {
        bail!(
            "clang link failed:\n{}",
            String::from_utf8_lossy(&linked.stderr).trim()
        );
    }
    fs::read(out_wasm).with_context(|| format!("read compiled artifact {}", out_wasm.display()))
}

fn build_c(file: &Path) -> Result<Vec<u8>> {
    let tmp = TempBuildDir::create("vis-c")?;
    let _header = tmp.write_exclusive("microscope_visualizer.h", EMBEDDED_C_SDK)?;
    let out_wasm = tmp.path().join("out.wasm");

    match Command::new("zig")
        .args([
            "cc",
            "--target=wasm32-freestanding",
            "-Os",
            "-nostdlib",
            "-Wl,--no-entry",
            "-Wl,--export-dynamic",
            "-Wl,-z,stack-size=65536",
            &format!("-I{}", tmp.path().display()),
            file.to_str().unwrap_or(""),
            "-o",
            out_wasm.to_str().unwrap_or(""),
        ])
        .output()
    {
        Ok(output) => {
            if !output.status.success() {
                bail!(
                    "zig cc failed:\n{}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            fs::read(&out_wasm)
                .with_context(|| format!("read compiled artifact {}", out_wasm.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            build_c_with_clang(file, tmp.path(), &out_wasm)
        }
        Err(err) => Err(err).context("invoke zig cc"),
    }
}

fn build_zig(file: &Path) -> Result<Vec<u8>> {
    let tmp = TempBuildDir::create("vis-zig")?;
    let sdk_zig = tmp.write_exclusive("microscope_visualizer.zig", EMBEDDED_ZIG_SDK)?;
    let out_wasm = tmp.path().join("out.wasm");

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
            &format!("-femit-bin={}", out_wasm.display()),
        ])
        .output()
        .context("invoke zig build-exe")?;
    if !output.status.success() {
        bail!(
            "zig build-exe failed:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    fs::read(&out_wasm).with_context(|| format!("read compiled artifact {}", out_wasm.display()))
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
