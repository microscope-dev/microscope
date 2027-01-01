//! Headless terminal UAT for REPL debugger visualizers (all 10 built-ins +
//! custom `.microscope/views/*.wasm` modules, SGR-Pixel hit-testing, marker
//! precedence, guest `Control` updates, `previous`-stop diffs, and stale-path
//! invalidation) over `nixpkgs#libghostty-vt` and a real POSIX PTY (zero sleeps).

#[path = "support/ghostty_vt.rs"]
mod ghostty_vt;
mod support;

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use ghostty_vt::{HeadlessTerm, KittyPlacement};
use support::{ScratchDir, manifest_dir, microscope_bin};

struct CompiledVisualizers {
    _dir: ScratchDir,
    life_wasm: PathBuf,
    cells_wasm: PathBuf,
    controls_wasm: PathBuf,
    trap_wasm: PathBuf,
}

const CONTROLS_DEMO_RS: &str = r#"
use microscope_visualizer::{Color, Context, Drawing, Input, Marks, Rect, Result};

fn draw(_input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let highlight = ctx.toggle("highlight", false);
    let scale = ctx.slider("scale", 1.0..=5.0, 2.0);
    let mode = ctx.choice("mode", ["grid", "bars"]);
    let fill = if highlight {
        Color::hex(0xd9480f)
    } else {
        Color::hex(0x1f77b4)
    };
    let bar_w = (40.0 * scale).min(300.0);
    let mut marks = Marks::new();
    marks.add(
        Rect::new(10.0..10.0 + bar_w, 10.0..110.0)
            .fill(fill)
            .tooltip(format!("mode={mode}")),
    );
    Ok(Drawing {
        width: 320,
        height: 160,
        marks,
        caption: Some(format!(
            "highlight={} scale={scale:.1} mode={mode}",
            if highlight { "on" } else { "off" }
        )),
    })
}

microscope_visualizer::visualizers! {
    "controls-demo" => draw,
}
"#;

const EXTRA_CHARTS_C: &str = r#"
#include <stdio.h>

struct stack_node {
    const char *name;
    double value;
    int parent;
};

struct extra_charts {
    double bars[4];
    const char *labels[4];
    struct stack_node nodes[4];
};

int main(void) {
    static struct extra_charts c = {
        { 40.0, 25.0, 20.0, 15.0 },
        { "search", "items", "login", "cart" },
        {
            { "main", 100.0, -1 },
            { "parse", 40.0, 0 },
            { "emit", 25.0, 0 },
            { "io", 35.0, 0 },
        },
    };
    printf("ready %.0f\n", c.bars[0]);
    return 0;
}
"#;

const EXTRA_CHARTS_VIEWS: &str = r#"
microscope-views 1

extend c extra_charts {
    visualize "bar-chart" {
        values = bars
        labels = labels
    }
    visualize "donut-chart" {
        values = bars
        labels = labels
    }
    visualize "flame-graph" {
        nodes = nodes
    }
}
"#;

fn compiled_visualizers() -> &'static CompiledVisualizers {
    static BUILT: OnceLock<CompiledVisualizers> = OnceLock::new();
    BUILT.get_or_init(|| {
        let dir = ScratchDir::new("repl-vis-wasm");
        let root = manifest_dir();
        let rlib = dir.path().join("libmicroscope_visualizer.rlib");

        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                "wasm32-unknown-unknown",
                "--crate-type",
                "rlib",
                "--crate-name",
                "microscope_visualizer",
                "-C",
                "opt-level=s",
                "-C",
                "panic=abort",
            ])
            .arg(root.join("sdk/rust-visualizer/src/lib.rs"))
            .arg("-o")
            .arg(&rlib)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .status()
            .expect("build microscope_visualizer rlib");
        assert!(
            status.success(),
            "failed to compile microscope_visualizer rlib"
        );

        let build_wasm = |src: &Path, out: &Path| {
            let st = Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--target",
                    "wasm32-unknown-unknown",
                    "--crate-type",
                    "cdylib",
                    "-C",
                    "opt-level=s",
                    "-C",
                    "panic=abort",
                    "-C",
                    "strip=symbols",
                    "--extern",
                ])
                .arg(format!("microscope_visualizer={}", rlib.display()))
                .arg(src)
                .arg("-o")
                .arg(out)
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .status()
                .expect("build visualizer wasm");
            assert!(
                st.success(),
                "failed to compile visualizer {}",
                src.display()
            );
        };

        let prebuilt = root.join("tests/fixtures/build");
        let life_wasm = dir.path().join("life.wasm");
        if prebuilt.join("life.wasm").is_file() {
            std::fs::copy(prebuilt.join("life.wasm"), &life_wasm).expect("copy life.wasm");
        } else {
            build_wasm(&root.join("tests/fixtures/c/life/life.rs"), &life_wasm);
        }

        let cells_wasm = dir.path().join("cells.wasm");
        if prebuilt.join("cells.wasm").is_file() {
            std::fs::copy(prebuilt.join("cells.wasm"), &cells_wasm).expect("copy cells.wasm");
        } else {
            build_wasm(&root.join("web/e2e/visualizers/cells.rs"), &cells_wasm);
        }

        let controls_src = dir.path().join("controls_demo.rs");
        std::fs::write(&controls_src, CONTROLS_DEMO_RS).expect("write controls_demo.rs");
        let controls_wasm = dir.path().join("controls-demo.wasm");
        build_wasm(&controls_src, &controls_wasm);

        let trap_wasm = dir.path().join("trap-demo.wasm");
        std::fs::write(&trap_wasm, trapping_wasm_module("trap-demo")).expect("write trap wasm");

        CompiledVisualizers {
            _dir: dir,
            life_wasm,
            cells_wasm,
            controls_wasm,
            trap_wasm,
        }
    })
}

fn compile_c_debug_target(src: &Path, out: &Path, extra_flags: &[&str]) {
    let mut cmd = Command::new("cc");
    cmd.args(["-std=c17", "-O0", "-g"])
        .arg(src)
        .arg("-o")
        .arg(out)
        .args(extra_flags);
    let status = cmd.status().expect("compile C debug target");
    assert!(status.success(), "cc failed on {}", src.display());

    if cfg!(target_os = "macos") {
        let sign = manifest_dir().join("scripts/sign.sh");
        let st = Command::new(&sign)
            .args(["--get-task-allow"])
            .arg(out)
            .stdout(Stdio::null())
            .status()
            .expect("sign C debug target on macOS");
        assert!(
            st.success(),
            "sign.sh --get-task-allow failed on {}",
            out.display()
        );
    }
}

fn assert_valid_rgba8_placement(p: &KittyPlacement, context: &str) {
    assert!(
        p.image_id >= 0x0100_0000,
        "{context}: image ID {:#x} must be high-byte owned",
        p.image_id
    );
    assert!(
        p.width > 0 && p.height > 0,
        "{context}: non-empty dimensions required, got {}x{}",
        p.width,
        p.height
    );
    assert_eq!(
        p.rgba.len(),
        (p.width as usize) * (p.height as usize) * 4,
        "{context}: RGBA8 byte length mismatch"
    );
    assert!(
        p.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255),
        "{context}: opaque alpha == 255 invariant failed"
    );
    let first_px = &p.rgba[0..4];
    let non_bg = p
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| &px[..] != first_px)
        .count();
    assert!(
        non_bg > 50,
        "{context}: expected rendered chart pixels, found only {non_bg} non-bg pixels"
    );
}

fn assert_contains_no_kitty_or_probe_escapes(bytes: &[u8], context: &str) {
    assert!(
        !bytes.windows(3).any(|w| w == b"\x1b_G"),
        "{context}: unexpectedly emitted Kitty APC bytes"
    );
    assert!(
        !bytes.windows(8).any(|w| w == b"\x1b[?1016$"),
        "{context}: unexpectedly emitted DECRQM probe"
    );
    assert!(
        !bytes.windows(3).any(|w| w == b"\x1b[c"),
        "{context}: unexpectedly emitted DA1 probe"
    );
}

fn write_hermetic_config(scratch: &Path) {
    let cfg_dir = scratch.join("microscope");
    std::fs::create_dir_all(&cfg_dir).expect("create XDG_CONFIG_HOME/microscope");
    std::fs::write(cfg_dir.join("config.toml"), "[breakpoints]\nsave = false\n")
        .expect("write hermetic config.toml");
}

fn at_idle_prompt(term: &HeadlessTerm) -> bool {
    term.screen_text()
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim() == "(microscope)")
}

fn wait_for_prompt(term: &mut HeadlessTerm, context: &str) {
    assert!(
        term.wait_until(at_idle_prompt, Duration::from_secs(15)),
        "timed out waiting for idle prompt ({context}); screen:\n{}",
        term.screen_text()
    );
}

fn placement_ids(term: &HeadlessTerm) -> BTreeSet<u32> {
    term.placements().iter().map(|p| p.image_id).collect()
}

fn new_placement_since(term: &HeadlessTerm, before: &BTreeSet<u32>) -> Option<KittyPlacement> {
    term.placements()
        .into_iter()
        .find(|p| !before.contains(&p.image_id))
}

fn quit_repl_cleanly(term: &mut HeadlessTerm, child: &mut std::process::Child) {
    term.write_input(b"quit\n").expect("write quit");
    let _ = term.wait_until(
        |t| {
            t.screen_text().contains("kill it and quit?")
                || child.try_wait().ok().flatten().is_some()
        },
        Duration::from_secs(3),
    );
    if term.screen_text().contains("kill it and quit?") {
        term.write_input(b"y\n").expect("confirm quit");
    }
    let status = term.wait_for_exit(child, Duration::from_secs(10));
    assert!(
        status.success(),
        "microscope REPL exited with {status}; screen:\n{}",
        term.screen_text()
    );
}

fn uleb(mut v: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = u8::try_from(v & 0x7f).expect("7-bit fits u8");
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
    out
}

fn wasm_section(id: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    out.extend(uleb(body.len()));
    out.extend_from_slice(body);
    out
}

fn trapping_wasm_module(name: &str) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    out.extend(wasm_section(
        1,
        &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e],
    ));
    out.extend(wasm_section(3, &[2, 0, 1]));
    out.extend(wasm_section(5, &[1, 0, 1]));
    let mut exports = vec![3];
    exports.push(6);
    exports.extend_from_slice(b"memory");
    exports.extend_from_slice(&[2, 0]);
    exports.push(7);
    exports.extend_from_slice(b"reserve");
    exports.extend_from_slice(&[0, 0]);
    exports.push(4);
    exports.extend_from_slice(b"draw");
    exports.extend_from_slice(&[0, 1]);
    out.extend(wasm_section(7, &exports));
    let reserve_body: &[u8] = &[0, 0x41, 0x80, 0x08, 0x0b];
    let draw_body: &[u8] = &[0, 0x00, 0x0b]; // unreachable trap
    let mut code = vec![2];
    code.extend(uleb(reserve_body.len()));
    code.extend_from_slice(reserve_body);
    code.extend(uleb(draw_body.len()));
    code.extend_from_slice(draw_body);
    out.extend(wasm_section(10, &code));
    let label = b"microscope.visualizers";
    let payload = format!("{name}\n");
    let mut custom = Vec::new();
    custom.extend(uleb(label.len()));
    custom.extend_from_slice(label);
    custom.extend_from_slice(payload.as_bytes());
    out.extend(wasm_section(0, &custom));
    out
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end PTY UAT covering all 10 built-in debugger visualizers across two live C targets"
)]
#[test]
fn repl_renders_all_ten_built_in_visualizers_and_metrics_heatmap() {
    let scratch = ScratchDir::new("repl-ten-builtins");
    write_hermetic_config(scratch.path());
    let root = manifest_dir();
    let bin = microscope_bin();
    let home_s = scratch.path().to_str().expect("utf8 scratch");

    // Part A: `metrics.c` stopped at `metrics.c:109` exercises 7 built-in visualizers
    // including the 8x24 `heatmap`.
    let metrics_bin = scratch.path().join("metrics");
    compile_c_debug_target(
        &root.join("tests/fixtures/c/metrics/metrics.c"),
        &metrics_bin,
        &["-lm"],
    );
    let metrics_views = root.join("tests/fixtures/c/metrics/metrics.views");

    let mut term = HeadlessTerm::new(96, 30, 9, 18, true);
    let saved_termios = term.slave_termios();
    let mut child = term
        .spawn(
            &bin,
            &[
                "debug",
                metrics_bin.to_str().expect("utf8 bin"),
                "--views",
                metrics_views.to_str().expect("utf8 views"),
            ],
            &[
                ("TERM", "xterm-ghostty"),
                ("HOME", home_s),
                ("XDG_CONFIG_HOME", home_s),
                ("XDG_STATE_HOME", home_s),
            ],
            false,
        )
        .expect("spawn microscope debug metrics");

    wait_for_prompt(&mut term, "initial metrics prompt");
    term.write_input(b"break metrics.c:109\n")
        .expect("set metrics breakpoint");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("breakpoint 1 set at") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "failed to set breakpoint at metrics.c:109; screen:\n{}",
        term.screen_text()
    );
    term.write_input(b"run\n").expect("run metrics");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("stopped at breakpoint 1") && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to stop at metrics.c:109; screen:\n{}",
        term.screen_text()
    );

    let metrics_cases: &[(&str, &str)] = &[
        ("line-plot", "n=600"),
        ("histogram", "n=5000"),
        ("box-plot", "4 groups"),
        ("scatter-plot", "n=700"),
        ("heatmap", "8 × 24 cells"),
        ("bitmap", "64 × 40 gray8"),
        ("bits", "1 × 64-bit"),
    ];

    for &(renderer, expected_caption) in metrics_cases {
        let before_ids = placement_ids(&term);
        let gen_before = term.kitty_generation();
        let cmd = format!("draw -r {renderer} m\n");
        term.write_input(cmd.as_bytes()).expect("write draw cmd");
        assert!(
            term.wait_until(
                |t| t.kitty_generation() > gen_before
                    && new_placement_since(t, &before_ids).is_some()
                    && t.screen_text().contains(expected_caption)
                    && at_idle_prompt(t),
                Duration::from_secs(15)
            ),
            "built-in `{renderer}` failed to render `{expected_caption}`; screen:\n{}",
            term.screen_text()
        );
        let added = new_placement_since(&term, &before_ids)
            .expect("newly placed image for built-in visualizer");
        assert_valid_rgba8_placement(&added, renderer);
        assert!(
            term.is_primary_screen(),
            "{renderer}: must stay on primary screen"
        );
    }

    // Verify cooked prompt still works cleanly after 7 consecutive inline Kitty renders.
    term.write_input(b"print m.tick\n").expect("print m.tick");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("m.tick = 1") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "prompt/print failed after inline renders; screen:\n{}",
        term.screen_text()
    );
    quit_repl_cleanly(&mut term, &mut child);
    assert_eq!(
        term.slave_termios(),
        saved_termios,
        "termios must be restored byte-for-byte after metrics REPL"
    );

    // Part B: remaining 3 built-ins (`bar-chart`, `donut-chart`, `flame-graph`).
    let extra_c = scratch.path().join("extra_charts.c");
    let extra_bin = scratch.path().join("extra_charts");
    let extra_views = scratch.path().join("extra_charts.views");
    std::fs::write(&extra_c, EXTRA_CHARTS_C).expect("write extra_charts.c");
    std::fs::write(&extra_views, EXTRA_CHARTS_VIEWS).expect("write extra_charts.views");
    compile_c_debug_target(&extra_c, &extra_bin, &[]);

    let mut term2 = HeadlessTerm::new(96, 30, 9, 18, true);
    let saved_termios2 = term2.slave_termios();
    let mut child2 = term2
        .spawn(
            &bin,
            &[
                "debug",
                extra_bin.to_str().expect("utf8 extra bin"),
                "--views",
                extra_views.to_str().expect("utf8 extra views"),
            ],
            &[
                ("TERM", "xterm-ghostty"),
                ("HOME", home_s),
                ("XDG_CONFIG_HOME", home_s),
                ("XDG_STATE_HOME", home_s),
            ],
            false,
        )
        .expect("spawn microscope debug extra_charts");

    wait_for_prompt(&mut term2, "initial extra_charts prompt");
    term2
        .write_input(b"break extra_charts.c:27\n")
        .expect("break extra_charts");
    assert!(
        term2.wait_until(
            |t| t.screen_text().contains("breakpoint 1 set at") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "failed to set breakpoint on extra_charts; screen:\n{}",
        term2.screen_text()
    );
    term2.write_input(b"run\n").expect("run extra_charts");
    assert!(
        term2.wait_until(
            |t| t.screen_text().contains("stopped at breakpoint 1") && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to stop at extra_charts.c:16; screen:\n{}",
        term2.screen_text()
    );

    let extra_cases: &[(&str, &str)] = &[
        ("bar-chart", "4 entries"),
        ("donut-chart", "4 slices"),
        ("flame-graph", "4 frames, 200 in all"),
    ];
    for &(renderer, expected_caption) in extra_cases {
        let before_ids = placement_ids(&term2);
        let gen_before = term2.kitty_generation();
        let cmd = format!("draw -r {renderer} c\n");
        term2.write_input(cmd.as_bytes()).expect("write extra draw");
        assert!(
            term2.wait_until(
                |t| t.kitty_generation() > gen_before
                    && new_placement_since(t, &before_ids).is_some()
                    && t.screen_text().contains(expected_caption)
                    && at_idle_prompt(t),
                Duration::from_secs(15)
            ),
            "built-in `{renderer}` failed to render `{expected_caption}`; screen:\n{}",
            term2.screen_text()
        );
        let added = new_placement_since(&term2, &before_ids).expect("extra placement");
        assert_valid_rgba8_placement(&added, renderer);
    }

    quit_repl_cleanly(&mut term2, &mut child2);
    assert_eq!(term2.slave_termios(), saved_termios2);
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end REPL journey covering custom life/cells, SGR-Pixel hit/marker precedence, interactive controls, previous-stop diff, and stale-path invalidation"
)]
#[test]
fn repl_life_cells_interactive_hit_marker_controls_diff_and_stale_invalidation() {
    let scratch = ScratchDir::new("repl-life-cells");
    write_hermetic_config(scratch.path());
    let root = manifest_dir();
    let bin = microscope_bin();
    let built = compiled_visualizers();

    // Compile `life.c` and populate `.microscope/views/{life,cells,controls-demo,trap-demo}.{views,wasm}`.
    let life_bin = scratch.path().join("life");
    compile_c_debug_target(&root.join("tests/fixtures/c/life/life.c"), &life_bin, &[]);

    let views_dir = scratch.path().join(".microscope/views");
    std::fs::create_dir_all(&views_dir).expect("create .microscope/views");

    let life_views = views_dir.join("life.views");
    std::fs::copy(root.join("tests/fixtures/c/life/life.views"), &life_views)
        .expect("copy life.views");
    std::fs::copy(&built.life_wasm, views_dir.join("life.wasm")).expect("copy life.wasm");

    let cells_views = views_dir.join("cells.views");
    std::fs::write(
        &cells_views,
        "microscope-views 1\n\nextend c life {\n    visualize \"cells\" {\n        cells = bytes(&cells[0][0], sizeof(cells))\n        columns = 64\n    }\n}\n",
    )
    .expect("write cells.views");
    std::fs::copy(&built.cells_wasm, views_dir.join("cells.wasm")).expect("copy cells.wasm");

    let controls_views = views_dir.join("controls-demo.views");
    std::fs::write(
        &controls_views,
        "microscope-views 1\n\nextend c life {\n    visualize \"controls-demo\" {\n        generation = generation\n    }\n}\n",
    )
    .expect("write controls-demo.views");
    std::fs::copy(&built.controls_wasm, views_dir.join("controls-demo.wasm"))
        .expect("copy controls-demo.wasm");

    let trap_views = views_dir.join("trap-demo.views");
    std::fs::write(
        &trap_views,
        "microscope-views 1\n\nextend c life {\n    visualize \"trap-demo\" {\n        generation = generation\n    }\n}\n",
    )
    .expect("write trap-demo.views");
    std::fs::copy(&built.trap_wasm, views_dir.join("trap-demo.wasm")).expect("copy trap-demo.wasm");

    let home_s = scratch.path().to_str().expect("utf8 scratch");
    let cols: u16 = 96;
    let rows: u16 = 28;
    let cell_w: u16 = 9;
    let cell_h: u16 = 18;
    let mut term = HeadlessTerm::new(cols, rows, u32::from(cell_w), u32::from(cell_h), true);
    let saved_termios = term.slave_termios();

    let mut child = term
        .spawn(
            &bin,
            &[
                "debug",
                life_bin.to_str().expect("utf8 life bin"),
                "--views",
                life_views.to_str().expect("utf8 life views"),
                "--views",
                cells_views.to_str().expect("utf8 cells views"),
                "--views",
                controls_views.to_str().expect("utf8 controls views"),
                "--views",
                trap_views.to_str().expect("utf8 trap views"),
            ],
            &[
                ("TERM", "xterm-ghostty"),
                ("HOME", home_s),
                ("XDG_CONFIG_HOME", home_s),
                ("XDG_STATE_HOME", home_s),
            ],
            false,
        )
        .expect("spawn microscope debug life");

    wait_for_prompt(&mut term, "initial life prompt");
    term.write_input(b"break life.c:55\n")
        .expect("break life.c:55");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("breakpoint 1 set at") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "failed to set breakpoint life.c:55; screen:\n{}",
        term.screen_text()
    );
    term.write_input(b"run\n").expect("run life");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("stopped at breakpoint 1 (hit 1)") && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to stop at life.c:55; screen:\n{}",
        term.screen_text()
    );

    // 1. Inline custom `life` at generation 1 (captures baseline pixels with no previous stop).
    let before_life1 = placement_ids(&term);
    let gen0 = term.kitty_generation();
    term.write_input(b"draw -r life life\n")
        .expect("draw life gen 1");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen0
                && new_placement_since(t, &before_life1).is_some()
                && t.screen_text().contains("generation 1")
                && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to render inline life gen 1; screen:\n{}",
        term.screen_text()
    );
    let gen1_placement = new_placement_since(&term, &before_life1).expect("gen1 placement");
    assert_valid_rgba8_placement(&gen1_placement, "life gen 1");
    // The 408px board gets 6px of padding to fill 46 columns.
    assert_eq!((gen1_placement.cols, gen1_placement.rows), (46, 17));
    assert_eq!((gen1_placement.width, gen1_placement.height), (414, 306));
    let gen1_rgba = gen1_placement.rgba;

    // 2. Hostile trapping WASM visualizer falls back cleanly to variable text summary.
    term.write_input(b"draw -r trap-demo life\n")
        .expect("draw trap-demo");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("life = ")
                && t.screen_text().contains("trap-demo unavailable")
                && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "trapping wasm must fall back cleanly to variable text summary; screen:\n{}",
        term.screen_text()
    );

    // 3. Interactive `cells` over `life`: click cell (31, 20) -> `life.cells[1311] == 1`,
    //    and hover + click overlapping `"marker"` polygon to verify marker precedence.
    let gen_before_cells = term.kitty_generation();
    term.write_input(b"draw -i -r cells life\n")
        .expect("draw -i cells");
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() > gen_before_cells
                && !t.placements().is_empty(),
            Duration::from_secs(15)
        ),
        "failed to open interactive cells viewer; screen:\n{}",
        term.screen_text()
    );

    // The 384 x 288 scene occupies 624 x 468 pixels plus 6px of right padding.
    let placement = &term.placements()[0];
    assert_eq!((placement.cols, placement.rows), (70, 26));
    assert_eq!((placement.width, placement.height), (630, 468));
    let scale = f32::from(rows - 2) * f32::from(cell_h) / 288.0;
    let to_dev = |sx: f32, sy: f32| (sx * scale, sy * scale);

    // Click cell (31, 20) center = (31*6 + 3, 20*6 + 3) = (189, 123).
    let (cell_x, cell_y) = to_dev(189.0, 123.0);
    term.send_mouse(cell_x, cell_y, true)
        .expect("click cell (31, 20)");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("life.cells[1311] == 1"),
            Duration::from_secs(5)
        ),
        "clicking cell (31, 20) must inspect `life.cells[1311] == 1`; screen:\n{}",
        term.screen_text()
    );

    // Hover & click overlapping `"marker"` polygon at scene (310, 52) — must beat cell underneath!
    let (marker_x, marker_y) = to_dev(310.0, 52.0);
    term.send_mouse(marker_x, marker_y, false)
        .expect("hover marker");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("marker"),
            Duration::from_secs(5)
        ),
        "hovering overlapping marker must display `marker`; screen:\n{}",
        term.screen_text()
    );
    term.send_mouse(marker_x, marker_y, true)
        .expect("click marker");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("marker") && !t.screen_text().contains("life.cells[1311]"),
            Duration::from_secs(5)
        ),
        "clicking marker must take precedence over cell underneath; screen:\n{}",
        term.screen_text()
    );

    // Re-select cell (31, 20) before quitting so we can verify stale-path invalidation on next stop.
    term.send_mouse(cell_x, cell_y, true)
        .expect("re-select cell (31, 20)");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("life.cells[1311] == 1"),
            Duration::from_secs(5)
        ),
        "failed to re-select cell (31, 20); screen:\n{}",
        term.screen_text()
    );

    // Quit interactive cells back to rustyline prompt.
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Q,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("q"),
    )
    .expect("quit cells interactive");
    assert!(
        term.wait_until(
            |t| t.is_primary_screen() && at_idle_prompt(t),
            Duration::from_secs(5)
        ),
        "must return to primary screen and idle prompt after quitting cells interactive"
    );

    // 4. Verify cooked termios & rustyline prompt echo work cleanly.
    term.write_input(b"print life.generation\n")
        .expect("print generation after interactive");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("life.generation = 1") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "rustyline prompt/echo failed after quitting interactive viewer; screen:\n{}",
        term.screen_text()
    );

    // 5. Interactive guest `Control` toggle + slider adjustment & redraw verification.
    let gen_before_ctrl = term.kitty_generation();
    term.write_input(b"draw -i -r controls-demo life\n")
        .expect("draw -i controls-demo");
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() > gen_before_ctrl
                && t.screen_text().contains("highlight=off")
                && t.placements().len() == 1,
            Duration::from_secs(15)
        ),
        "failed to enter interactive controls-demo; screen:\n{}",
        term.screen_text()
    );
    let ctrl_p_before = term.placements()[0].clone();
    let ctrl_id_before = ctrl_p_before.image_id;
    let ctrl_rgba_before = ctrl_p_before.rgba;

    // Toggle `highlight` (off -> on) via Enter.
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ENTER,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("toggle highlight control");
    assert!(
        term.wait_until(
            |t| {
                let ps = t.placements();
                ps.len() == 1
                    && ps[0].image_id != ctrl_id_before
                    && t.screen_text().contains("highlight=on")
            },
            Duration::from_secs(5)
        ),
        "toggling guest control must replace placement and show `highlight=on`; screen:\n{}",
        term.screen_text()
    );
    let ctrl_p_after = term.placements()[0].clone();
    assert_ne!(
        ctrl_rgba_before, ctrl_p_after.rgba,
        "toggling guest control must change rendered Kitty pixels"
    );

    // Cycle to `scale` slider via Tab and step up via ArrowRight.
    let ctrl_id_mid = ctrl_p_after.image_id;
    term.write_input(b"\t").expect("Tab to slider control");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("scale=2"),
            Duration::from_secs(3)
        ),
        "Tab must focus `scale` slider; screen:\n{}",
        term.screen_text()
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ARROW_RIGHT,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("increment slider");
    assert!(
        term.wait_until(
            |t| {
                let ps = t.placements();
                ps.len() == 1
                    && ps[0].image_id != ctrl_id_mid
                    && t.screen_text().contains("scale=2.4")
            },
            Duration::from_secs(5)
        ),
        "adjusting slider must replace placement and show `scale=2.4`; screen:\n{}",
        term.screen_text()
    );

    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Q,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("q"),
    )
    .expect("quit controls-demo");
    assert!(
        term.wait_until(
            |t| t.is_primary_screen() && at_idle_prompt(t),
            Duration::from_secs(5)
        ),
        "must return to primary screen and idle prompt after quitting controls-demo"
    );

    // 6. Continue to generation 2: verify `previous`-stop diff pixels/caption on `life`
    //    AND stale-selection invalidation on `cells`.
    term.write_input(b"continue\n").expect("continue to gen 2");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("stopped at breakpoint 1 (hit 2)") && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to continue to second hit of life.c:55; screen:\n{}",
        term.screen_text()
    );

    let before_life2 = placement_ids(&term);
    let gen_before_life2 = term.kitty_generation();
    term.write_input(b"draw -r life life\n")
        .expect("draw life gen 2");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_before_life2
                && new_placement_since(t, &before_life2).is_some()
                && t.screen_text().contains("generation 2")
                && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to draw life gen 2; screen:\n{}",
        term.screen_text()
    );
    let gen2_placement = new_placement_since(&term, &before_life2).expect("gen2 placement");
    assert_valid_rgba8_placement(&gen2_placement, "life gen 2");
    assert_ne!(
        gen1_rgba, gen2_placement.rgba,
        "generation 2 life pixels must differ from generation 1"
    );
    // `life.rs` paints newly born cells in orange `[176, 80, 10]` ONLY when `ctx.previous` is populated.
    let orange_diff_pixels = gen2_placement
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] >= 150 && (50..=120).contains(&px[1]) && px[2] <= 40)
        .count();
    assert!(
        orange_diff_pixels > 10,
        "expected `previous`-stop orange diff pixels in generation 2 life drawing, found {orange_diff_pixels}"
    );

    // Re-open `cells` on generation 2: wait for the rendered status strip before asserting
    // that the prior stop's selection (`life.cells[1311]`) was invalidated and did NOT carry over.
    let gen_before_cells2 = term.kitty_generation();
    term.write_input(b"draw -i -r cells life\n")
        .expect("draw -i cells gen 2");
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() > gen_before_cells2
                && !t.placements().is_empty()
                && t.screen_text().contains("life (cells")
                && t.screen_text().contains("Click inspect"),
            Duration::from_secs(15)
        ),
        "failed to re-open interactive cells on gen 2; screen:\n{}",
        term.screen_text()
    );
    assert!(
        !term.screen_text().contains("life.cells[1311]"),
        "stale selection from stop 1 must NOT carry over to stop 2; screen:\n{}",
        term.screen_text()
    );

    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Q,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("q"),
    )
    .expect("quit cells gen 2");
    assert!(
        term.wait_until(
            |t| t.is_primary_screen() && at_idle_prompt(t),
            Duration::from_secs(5)
        ),
        "must return to primary screen after quitting cells gen 2"
    );

    quit_repl_cleanly(&mut term, &mut child);
    assert_eq!(
        term.slave_termios(),
        saved_termios,
        "termios must be restored byte-for-byte after full life REPL session"
    );
}

#[test]
fn dap_and_non_tty_draw_emit_zero_terminal_escapes() {
    let bin = microscope_bin();
    let scratch = ScratchDir::new("repl-dap-non-tty");
    let root = manifest_dir();
    let built = compiled_visualizers();

    // 1. `microscope dap` responds cleanly to `initialize` with zero Kitty/probe escapes.
    let mut dap = Command::new(&bin)
        .arg("dap")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn microscope dap");
    if let Some(mut stdin) = dap.stdin.take() {
        let init = r#"{"seq":1,"type":"request","command":"initialize","arguments":{"adapterID":"microscope"}}"#;
        let msg = format!("Content-Length: {}\r\n\r\n{init}", init.len());
        stdin
            .write_all(msg.as_bytes())
            .expect("write DAP initialize");
        stdin.flush().expect("flush DAP stdin");
    }
    let dap_out = dap.wait_with_output().expect("wait dap");
    assert!(
        dap_out.status.success(),
        "microscope dap failed with {}; stderr={}",
        dap_out.status,
        String::from_utf8_lossy(&dap_out.stderr)
    );
    assert_contains_no_kitty_or_probe_escapes(&dap_out.stdout, "microscope dap stdout");
    assert_contains_no_kitty_or_probe_escapes(&dap_out.stderr, "microscope dap stderr");
    let dap_stdout = String::from_utf8_lossy(&dap_out.stdout);
    assert!(
        dap_stdout.contains("\"command\":\"initialize\"")
            && dap_stdout.contains("\"success\":true"),
        "expected valid DAP initialize response, got:\n{dap_stdout}"
    );

    // 2. Non-TTY piped `draw` (plain and `--json`) falls back cleanly with zero Kitty/probe escapes.
    let life_bin = scratch.path().join("life");
    compile_c_debug_target(&root.join("tests/fixtures/c/life/life.c"), &life_bin, &[]);
    let views_dir = scratch.path().join(".microscope/views");
    std::fs::create_dir_all(&views_dir).expect("create views dir");
    let life_views = views_dir.join("life.views");
    std::fs::copy(root.join("tests/fixtures/c/life/life.views"), &life_views)
        .expect("copy life.views");
    std::fs::copy(&built.life_wasm, views_dir.join("life.wasm")).expect("copy life.wasm");

    for extra_flag in [None, Some("--json")] {
        let mut args = vec![
            "debug",
            life_bin.to_str().expect("utf8 life"),
            "--batch",
            "--views",
            life_views.to_str().expect("utf8 life views"),
            "-e",
            "break life.c:55",
            "-e",
            "run",
            "-e",
            "draw -r life life",
            "-e",
            "quit",
        ];
        if let Some(flag) = extra_flag {
            args.insert(3, flag);
        }
        let piped = Command::new(&bin)
            .args(&args)
            .env("TERM", "xterm-ghostty")
            .env("HOME", scratch.path())
            .env("XDG_CONFIG_HOME", scratch.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run piped batch draw");
        assert!(
            piped.status.success(),
            "piped batch draw ({extra_flag:?}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&piped.stdout),
            String::from_utf8_lossy(&piped.stderr)
        );
        assert_contains_no_kitty_or_probe_escapes(&piped.stdout, "piped batch draw stdout");
        assert_contains_no_kitty_or_probe_escapes(&piped.stderr, "piped batch draw stderr");
        let stdout_s = String::from_utf8_lossy(&piped.stdout);
        assert!(
            stdout_s.contains("generation 1"),
            "piped draw ({extra_flag:?}) must print caption + summary, got:\n{stdout_s}"
        );
        if extra_flag == Some("--json") {
            assert!(
                stdout_s.lines().all(|line| line.trim().is_empty()
                    || serde_json::from_str::<serde_json::Value>(line).is_ok()),
                "--json output must be valid JSON lines, got:\n{stdout_s}"
            );
        }
    }
}

fn draw_life_inline_and_wait(term: &mut HeadlessTerm, label: &str) {
    let before = term.kitty_generation();
    term.write_input(b"draw -r life life\n")
        .expect("draw life inline");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > before
                && !t.placements().is_empty()
                && t.screen_text().contains("generation 1")
                && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to render inline life ({label}); screen:\n{}",
        term.screen_text()
    );
}

fn assert_kitty_cleared_at_row_zero(
    term: &mut HeadlessTerm,
    gen_before: u64,
    expected_last_line: &str,
    label: &str,
) {
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_before
                && t.placements().is_empty()
                && !t.screen_text().contains("generation 1")
                && t.cursor_pos().1 == 0
                && t.screen_text()
                    .lines()
                    .last()
                    .is_some_and(|last| last.trim() == expected_last_line),
            Duration::from_secs(10)
        ),
        "{label} must delete Kitty placements and repaint on row 0; placements={} cursor={:?} screen:\n{}",
        term.placements().len(),
        term.cursor_pos(),
        term.screen_text()
    );
}

#[test]
fn repl_ctrl_l_and_clear_both_clear_inline_kitty_graphics() {
    let bin = microscope_bin();
    let scratch = ScratchDir::new("repl-ctrl-l-clear");
    let root = manifest_dir();
    let built = compiled_visualizers();

    let life_bin = scratch.path().join("life");
    compile_c_debug_target(&root.join("tests/fixtures/c/life/life.c"), &life_bin, &[]);

    let views_dir = scratch.path().join("custom-views");
    std::fs::create_dir_all(&views_dir).expect("create custom-views");
    let life_views = views_dir.join("life.views");
    std::fs::copy(root.join("tests/fixtures/c/life/life.views"), &life_views)
        .expect("copy life.views");
    std::fs::copy(&built.life_wasm, views_dir.join("life.wasm")).expect("copy life.wasm");

    let home_s = scratch.path().to_str().expect("utf8 scratch");
    let mut term = HeadlessTerm::new(96, 28, 9, 18, true);
    let mut child = term
        .spawn(
            &bin,
            &[
                "debug",
                "--no-config",
                "--views-dir",
                views_dir.to_str().expect("utf8 views dir"),
                life_bin.to_str().expect("utf8 life bin"),
            ],
            &[
                ("TERM", "xterm-ghostty"),
                ("HOME", home_s),
                ("XDG_CONFIG_HOME", home_s),
                ("XDG_STATE_HOME", home_s),
            ],
            false,
        )
        .expect("spawn microscope debug life");

    wait_for_prompt(&mut term, "initial prompt");
    term.write_input(b"break life.c:55\n").expect("set bp");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("set at") && at_idle_prompt(t),
            Duration::from_secs(10)
        ),
        "failed to set breakpoint; screen:\n{}",
        term.screen_text()
    );
    term.write_input(b"run\n").expect("run life");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("stopped at breakpoint") && at_idle_prompt(t),
            Duration::from_secs(15)
        ),
        "failed to stop at breakpoint; screen:\n{}",
        term.screen_text()
    );

    // 1. Draw inline Kitty graphic, type a partial line, then press Ctrl+L.
    draw_life_inline_and_wait(&mut term, "before Ctrl+L");
    term.write_input(b"print x").expect("type partial line");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("(microscope) print x"),
            Duration::from_secs(5)
        ),
        "partial line did not echo; screen:\n{}",
        term.screen_text()
    );
    let gen_before_ctrl_l = term.kitty_generation();
    term.write_input(b"\x0c").expect("send Ctrl+L");
    assert_kitty_cleared_at_row_zero(
        &mut term,
        gen_before_ctrl_l,
        "(microscope) print x",
        "Ctrl+L",
    );

    // 2. Clear partial input (`Ctrl+U`), draw again, and verify `clear` command clears identically.
    term.write_input(b"\x15").expect("clear line");
    assert!(
        term.wait_until(at_idle_prompt, Duration::from_secs(5)),
        "Ctrl+U did not restore idle prompt; screen:\n{}",
        term.screen_text()
    );
    draw_life_inline_and_wait(&mut term, "before clear");
    let gen_before_clear = term.kitty_generation();
    term.write_input(b"clear\n").expect("run clear command");
    assert_kitty_cleared_at_row_zero(&mut term, gen_before_clear, "(microscope)", "`clear`");

    term.write_input(b"quit\n").expect("quit");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("kill it and quit?"),
            Duration::from_secs(5)
        ),
        "expected quit confirmation; screen:\n{}",
        term.screen_text()
    );
    term.write_input(b"y\n").expect("confirm quit");
    assert!(
        term.wait_for_exit(&mut child, Duration::from_secs(10))
            .success()
    );
}
