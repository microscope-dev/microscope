//! Terminal graphical rendering for `microscope profile --visual=inline`
//! directly over [`PreparedProfile`].

use std::collections::BTreeMap;

use anyhow::Result;
use microscope_engine::profiler::{Look, NO_KEY, Query, Side, diff_trees};
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, DataResult, HostValue, LEVEL_HEIGHT, Palette, Payload, ProfileFrame,
    ProfileTree, Projection, RasterImage, RasterOptions, RasterSession, ThemeMode, VisualEngine,
    encode_value, project, resolve_scene,
};

use crate::present::kitty::{
    INLINE_MAX_LEVELS, InlineGeometry, InlineOutcome, InteractiveOutcome, TerminalCaps,
    inline_tty_preflight, render_inline_to_terminal, run_interactive_viewer,
    sanitize_terminal_text,
};

use super::args::ReportArgs;
use super::interactive::ProfileInteractiveController;
use super::load::PreparedProfile;

/// Builds a [`ProfileTree`] from `prepared` (single or `--base` differential)
/// honoring `--invert`, `--focus`, `--waits`, `--event`, `--metric`, symbol
/// rewrites, and process/iteration filters.
#[must_use]
pub fn build_profile_tree(prepared: &PreparedProfile, args: &ReportArgs) -> ProfileTree {
    build_profile_tree_with_look(prepared, args, None)
}

/// Builds a [`ProfileTree`] from `prepared` with an optional [`Look`] override
/// (used by the interactive `s` code/native stack toggle).
#[expect(
    clippy::too_many_lines,
    reason = "single and differential tree projection share scale/depth/parent remapping"
)]
#[must_use]
pub fn build_profile_tree_with_look(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    look_override: Option<Look>,
) -> ProfileTree {
    let head_keys = prepared.head.keys(prepared.granularity);
    let head_query = Query {
        invert: args.invert,
        look: look_override.unwrap_or(prepared.head.query.look),
        ..prepared.head.query.clone()
    };
    let head_tree = head_keys.aggregate(&head_query);
    let head_scale = prepared.head.scale();
    let unit = head_scale.map_or_else(
        || {
            super::report::event_unit(
                prepared.head.profile(),
                prepared.source,
                prepared.head.event(),
            )
            .into_owned()
        },
        |s| s.unit.to_string(),
    );

    let work_head = args.work.filter(|&w| w > 0);
    let scale_head = |raw: u64| -> f64 {
        let scaled = head_scale.map_or(raw, |s| s.scale(raw));
        #[expect(
            clippy::cast_precision_loss,
            reason = "profile weights fit f64 display"
        )]
        let val = scaled as f64;
        #[expect(
            clippy::cast_precision_loss,
            reason = "work denominator fits f64 display"
        )]
        work_head.map_or(val, |w| val / (w as f64))
    };

    let frames = if let Some(base) = &prepared.base {
        let base_keys = base.keys(prepared.granularity);
        let base_query = Query {
            invert: args.invert,
            look: look_override.unwrap_or(base.query.look),
            ..base.query.clone()
        };
        let base_tree = base_keys.aggregate(&base_query);
        let base_scale = base.scale();
        let work_base = args.base_work.filter(|&w| w > 0);
        let scale_base = |raw: u64| -> f64 {
            let scaled = base_scale.map_or(raw, |s| s.scale(raw));
            #[expect(
                clippy::cast_precision_loss,
                reason = "profile weights fit f64 display"
            )]
            let val = scaled as f64;
            #[expect(
                clippy::cast_precision_loss,
                reason = "work denominator fits f64 display"
            )]
            work_base.map_or(val, |w| val / (w as f64))
        };

        let diff = diff_trees((&head_keys, &head_tree), (&base_keys, &base_tree));
        let mut out = Vec::with_capacity(diff.len());
        let mut index_map = vec![None; diff.len()];
        for i in 0..diff.len() {
            let depth = diff.depth.get(i).copied().unwrap_or(0) as usize;
            if args.max_depth.is_some_and(|limit| depth >= limit) {
                continue;
            }
            let parent_raw = diff.parent.get(i).copied().unwrap_or(NO_KEY);
            let parent = if parent_raw == NO_KEY {
                None
            } else {
                index_map.get(parent_raw as usize).copied().flatten()
            };
            let key_raw = diff.key.get(i).copied().unwrap_or(0);
            let raw_name = match diff.side.get(i).copied().unwrap_or(Side::Current) {
                Side::Current => head_keys.exact_name(key_raw),
                Side::Base => base_keys.exact_name(key_raw),
            };
            let name = sanitize_terminal_text(&raw_name);
            let new_idx = out.len();
            if let Some(slot) = index_map.get_mut(i) {
                *slot = Some(new_idx);
            }
            out.push(ProfileFrame {
                key: format!("f{new_idx}"),
                name,
                parent,
                depth,
                self_weight: scale_head(diff.own.get(i).copied().unwrap_or(0)),
                inclusive: scale_head(diff.total.get(i).copied().unwrap_or(0)),
                baseline: Some(scale_base(diff.base_total.get(i).copied().unwrap_or(0))),
            });
        }
        out
    } else {
        let mut out = Vec::with_capacity(head_tree.len());
        let mut index_map = vec![None; head_tree.len()];
        for i in 0..head_tree.len() {
            let own = head_tree.own.get(i).copied().unwrap_or(0);
            let total = head_tree.total.get(i).copied().unwrap_or(0);
            if total == 0 && own == 0 {
                continue;
            }
            let depth = head_tree.depth.get(i).copied().unwrap_or(0) as usize;
            if args.max_depth.is_some_and(|limit| depth >= limit) {
                continue;
            }
            let parent_raw = head_tree.parent.get(i).copied().unwrap_or(NO_KEY);
            let parent = if parent_raw == NO_KEY {
                None
            } else {
                index_map.get(parent_raw as usize).copied().flatten()
            };
            let key_raw = head_tree.key.get(i).copied().unwrap_or(0);
            let name = sanitize_terminal_text(&head_keys.exact_name(key_raw));
            let new_idx = out.len();
            if let Some(slot) = index_map.get_mut(i) {
                *slot = Some(new_idx);
            }
            out.push(ProfileFrame {
                key: format!("f{new_idx}"),
                name,
                parent,
                depth,
                self_weight: scale_head(own),
                inclusive: scale_head(total),
                baseline: None,
            });
        }
        out
    };

    ProfileTree {
        frames,
        unit,
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: prepared.head.truncated || prepared.base.as_ref().is_some_and(|b| b.truncated),
        functions: None,
    }
}

/// Resolves `--focus <symbol>` against `tree.frames`, preferring an exact name
/// match and falling back to the heaviest substring match.
#[must_use]
pub fn resolve_focus_key<'a>(tree: &'a ProfileTree, focus: &str) -> Option<&'a str> {
    let mut exact: Option<(&'a str, f64)> = None;
    let mut substr: Option<(&'a str, f64)> = None;
    for f in &tree.frames {
        let weight = f.inclusive.max(f.baseline.unwrap_or(0.0));
        if f.name == focus {
            if exact.is_none_or(|(_, best)| weight > best) {
                exact = Some((f.key.as_str(), weight));
            }
        } else if f.name.contains(focus) && substr.is_none_or(|(_, best)| weight > best) {
            substr = Some((f.key.as_str(), weight));
        }
    }
    exact.or(substr).map(|(k, _)| k)
}

/// Narrows `tree` to the subtree rooted at `focus_key` (used when `--tree --focus`
/// are combined, since `Projection::Tree` displays rows in tree order).
///
/// Returns `(narrowed_tree, orig_indices)` where `orig_indices[new_idx]` gives the
/// corresponding frame index inside `tree.frames`.
pub(super) fn narrow_tree_to_focus(
    tree: &ProfileTree,
    focus_key: &str,
) -> (ProfileTree, Vec<usize>) {
    let Some(root_idx) = tree.frames.iter().position(|f| f.key == focus_key) else {
        return (tree.clone(), (0..tree.frames.len()).collect());
    };
    let root_depth = tree.frames.get(root_idx).map_or(0, |f| f.depth);
    let mut keep = vec![false; tree.frames.len()];
    if let Some(slot) = keep.get_mut(root_idx) {
        *slot = true;
    }
    for i in (root_idx + 1)..tree.frames.len() {
        let parent_kept = tree
            .frames
            .get(i)
            .and_then(|f| f.parent)
            .and_then(|p| keep.get(p).copied())
            .unwrap_or(false);
        if parent_kept && let Some(slot) = keep.get_mut(i) {
            *slot = true;
        }
    }
    let mut remap = vec![None; tree.frames.len()];
    let mut frames = Vec::new();
    let mut orig_indices = Vec::new();
    for (i, frame) in tree.frames.iter().enumerate() {
        if !keep.get(i).copied().unwrap_or(false) {
            continue;
        }
        let new_idx = frames.len();
        if let Some(slot) = remap.get_mut(i) {
            *slot = Some(new_idx);
        }
        let parent = frame.parent.and_then(|p| remap.get(p).copied().flatten());
        orig_indices.push(i);
        frames.push(ProfileFrame {
            key: frame.key.clone(),
            name: frame.name.clone(),
            parent,
            depth: frame.depth.saturating_sub(root_depth),
            self_weight: frame.self_weight,
            inclusive: frame.inclusive,
            baseline: frame.baseline,
        });
    }
    (
        ProfileTree {
            frames,
            unit: tree.unit.clone(),
            from_ns: tree.from_ns.clone(),
            to_ns: tree.to_ns.clone(),
            resolution: tree.resolution.clone(),
            truncated: tree.truncated,
            functions: None,
        },
        orig_indices,
    )
}

/// Rasterizes a [`ProfileTree`] through the built-in `profile` WASM visualizer
/// and CPU rasterizer (`skrifa` + `tiny-skia`) for the given theme and geometry.
pub fn rasterize_profile_tree(
    tree: &ProfileTree,
    has_base: bool,
    use_tree: bool,
    focus: Option<&str>,
    theme: ThemeMode,
    geom: InlineGeometry,
) -> Result<Option<RasterImage>, microscope_visual::Error> {
    if tree.frames.is_empty() {
        return Ok(None);
    }

    let projection = if has_base {
        Projection::Differential
    } else if use_tree {
        Projection::Tree
    } else {
        Projection::Flame
    };
    let focus_key = focus.and_then(|f| resolve_focus_key(tree, f));
    let effective_tree = if projection == Projection::Tree
        && let Some(key) = focus_key
    {
        narrow_tree_to_focus(tree, key).0
    } else {
        tree.clone()
    };
    let projected = project(
        projection,
        &BTreeMap::new(),
        &DataResult::Tree(effective_tree),
        geom.logical_width,
        0.0,
        geom.logical_height,
        focus_key,
        &BTreeMap::new(),
    )?;
    if projected.row_count == 0 {
        return Ok(None);
    }

    let palette = match theme {
        ThemeMode::Light => Palette::light(),
        ThemeMode::Dark => Palette::dark(),
    };
    let request = HostValue::Record(vec![
        ("input".to_owned(), projected.input),
        (
            "context".to_owned(),
            HostValue::Record(vec![
                ("previous".to_owned(), HostValue::Null),
                ("paths".to_owned(), HostValue::Record(Vec::new())),
                ("width".to_owned(), HostValue::Num(geom.logical_width)),
                ("height".to_owned(), HostValue::Num(geom.logical_height)),
                (
                    "theme".to_owned(),
                    HostValue::Str(theme.as_str().to_owned()),
                ),
                ("palette".to_owned(), palette.to_host_value()),
                ("zones".to_owned(), HostValue::List(Vec::new())),
                ("path_offsets".to_owned(), HostValue::Record(Vec::new())),
            ]),
        ),
        (
            "state".to_owned(),
            HostValue::Record(vec![
                ("controls".to_owned(), HostValue::Record(Vec::new())),
                ("selected".to_owned(), HostValue::Null),
            ]),
        ),
    ]);

    let engine = VisualEngine::new();
    let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
    let which = compiled.index_of("profile").ok_or_else(|| {
        microscope_visual::Error::Module("missing built-in `profile` export".to_owned())
    })?;
    let encoded = encode_value(&request);
    let answer = compiled.draw(which, &encoded, Some(tree.frames.len()))?;
    let Payload::Drawing(drawing) = answer.payload else {
        return Ok(None);
    };
    let scene = resolve_scene(&drawing, &palette)?;
    let mut session = RasterSession::new();
    let img = session.rasterize_scene(
        &scene,
        RasterOptions {
            scale: geom.scale,
            ..RasterOptions::default()
        },
    )?;
    Ok(Some(img))
}

/// Attempts to render `prepared` as an inline Kitty graphics flamegraph.
///
/// Returns `Ok(true)` if the image was transmitted and acknowledged cleanly, or
/// `Ok(false)` when the caller should fall back to the text report.
pub fn try_render_inline(prepared: &PreparedProfile, args: &ReportArgs) -> Result<bool> {
    let tree = build_profile_tree(prepared, args);
    if let Some(focus) = args.focus.as_deref()
        && !tree.frames.is_empty()
        && resolve_focus_key(&tree, focus).is_none()
    {
        anyhow::bail!("no frame matching `{focus}`");
    }

    if !inline_tty_preflight() || tree.frames.is_empty() {
        return Ok(false);
    }

    let has_base = prepared.base.is_some();
    let use_tree = args.tree;
    let focus = args.focus.as_deref();
    let visual_levels = if use_tree && !has_base {
        tree.frames.len().clamp(1, INLINE_MAX_LEVELS)
    } else {
        tree.frames
            .iter()
            .map(|f| f.depth + 1)
            .max()
            .unwrap_or(1)
            .min(INLINE_MAX_LEVELS)
    };
    #[expect(clippy::cast_precision_loss, reason = "visual_levels <= 22")]
    let desired_logical_height = (visual_levels as f64).mul_add(LEVEL_HEIGHT, 32.0);

    let outcome = render_inline_to_terminal(
        desired_logical_height,
        |caps: &TerminalCaps, geom: &mut InlineGeometry| {
            rasterize_profile_tree(&tree, has_base, use_tree, focus, caps.theme, *geom)
        },
    )?;

    Ok(outcome == InlineOutcome::Rendered)
}

/// Resolves the canonical [`microscope_visual::Selection`] for a profile frame
/// (shared identically between `--selection-json` and [`ProfileInteractiveController`]).
#[must_use]
pub fn build_profile_selection(
    tree: &ProfileTree,
    has_base: bool,
    use_tree: bool,
    focus: Option<&str>,
    select: Option<&str>,
    dataset_revision: u64,
) -> Option<microscope_visual::Selection> {
    if tree.frames.is_empty() {
        return None;
    }
    let view_id = if has_base {
        "profile.differential"
    } else if use_tree {
        "profile.tree"
    } else {
        "profile.flame"
    };
    let target_query = select.or(focus);
    let frame_idx = target_query
        .and_then(|q| {
            tree.frames
                .iter()
                .position(|f| f.key == q)
                .or_else(|| {
                    resolve_focus_key(tree, q)
                        .and_then(|k| tree.frames.iter().position(|f| f.key == k))
                })
                .or_else(|| q.parse::<usize>().ok().filter(|&i| i < tree.frames.len()))
        })
        .unwrap_or(0);
    crate::telemetry_cli::cross_signal::selection_for_profile_tree(
        tree,
        frame_idx,
        None,
        None,
        view_id,
        dataset_revision,
    )
}

/// Writes the typed [`microscope_visual::Selection`] JSON for `prepared` to `out`
/// without requiring a TTY or touching existing `--json` report schemas.
pub fn write_profile_selection_json(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let tree = build_profile_tree(prepared, args);
    if let Some(focus) = args.focus.as_deref()
        && !tree.frames.is_empty()
        && resolve_focus_key(&tree, focus).is_none()
    {
        anyhow::bail!("no frame matching `{focus}`");
    }
    let selection = build_profile_selection(
        &tree,
        prepared.base.is_some(),
        args.tree,
        args.focus.as_deref(),
        args.select.as_deref(),
        1,
    )
    .ok_or_else(|| anyhow::anyhow!("no profile frames available to select"))?;
    serde_json::to_writer_pretty(&mut *out, &selection)?;
    out.write_all(b"\n")?;
    Ok(())
}

/// Attempts to open the interactive alt-screen Kitty terminal viewer over `prepared`.
///
/// Returns `Ok(true)` if the interactive session ran to completion, or `Ok(false)`
/// when the terminal is non-interactive / unsupported so the caller may fall back.
pub fn try_render_interactive(prepared: &PreparedProfile, args: &ReportArgs) -> Result<bool> {
    let tree = build_profile_tree(prepared, args);
    if let Some(focus) = args.focus.as_deref()
        && !tree.frames.is_empty()
        && resolve_focus_key(&tree, focus).is_none()
    {
        anyhow::bail!("no frame matching `{focus}`");
    }

    if !inline_tty_preflight() || tree.frames.is_empty() {
        return Ok(false);
    }

    let mut controller = ProfileInteractiveController::new(
        tree,
        prepared.base.is_some(),
        args.tree,
        args.focus.as_deref(),
    )?
    .with_stacks_toggle(args.look.stacks, |next_stacks| {
        build_profile_tree_with_look(prepared, args, Some(next_stacks.look()))
    });
    let outcome = run_interactive_viewer(&mut controller)?;
    Ok(outcome == InteractiveOutcome::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::profile::args::ReportArgs;
    use crate::cli::profile::load::{LoadOptions, PreparedProfile};
    use clap::Parser as _;

    #[test]
    fn rasterize_shop_head_inline_succeeds() {
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            report: ReportArgs,
        }
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/test/fixtures/captures/shop-head.usprof");
        let w = W::parse_from(["prog", path.to_str().expect("utf8"), "--visual=inline"]);
        let prepared =
            PreparedProfile::load(&path, &w.report, LoadOptions::full()).expect("load capture");
        let tree = build_profile_tree(&prepared, &w.report);
        assert!(!tree.frames.is_empty());
        let geom = InlineGeometry {
            cell_px: (18.0, 36.0),
            logical_width: 900.0,
            logical_height: 360.0,
            scale: 2.0,
            cols: 100,
            rows: 20,
            ws_row: 30,
        };
        let img = rasterize_profile_tree(&tree, false, false, None, ThemeMode::Dark, geom)
            .expect("rasterize profile tree")
            .expect("expected Some(RasterImage)");
        assert!(img.width > 0 && img.height > 0);
    }
}
