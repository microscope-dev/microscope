//! Interactive alt-screen controller for `microscope profile --visual=interactive`
//! and `microscope record --visual=interactive`.

use std::collections::BTreeMap;

use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, CompiledVisualModule, DataResult, HostValue, LEVEL_HEIGHT, Palette,
    Payload, ProfileTree, Projection, ResolvedScene, ThemeMode, VisualEngine, encode_value, hit_at,
    navigate_band_vertical, parse_row_index, project, resolve_scene,
};

use crate::present::kitty::{
    ControllerAction, InteractiveController, KeyEvent, MouseEvent, MouseKind,
    sanitize_terminal_text,
};

use super::args::StacksArg;
use super::visual::{narrow_tree_to_focus, resolve_focus_key};

type StacksBuilder<'a> = Box<dyn FnMut(StacksArg) -> ProfileTree + 'a>;

/// Interactive controller driving profile flame/differential/tree navigation,
/// mouse hover/click, search, and bottom readout state.
pub struct ProfileInteractiveController<'a> {
    tree: ProfileTree,
    has_base: bool,
    use_tree: bool,
    compiled: CompiledVisualModule,
    profile_export: u32,
    focus_stack: Vec<String>,
    scroll_px: f64,
    total_height: f64,
    viewport_height: f64,
    data_rev: u64,
    last_indices: Vec<usize>,
    /// Row-to-frame index maps staged per worker `job_id` until activated on screen.
    staged_indices: BTreeMap<u64, Vec<usize>>,
    /// Currently highlighted row index inside the current projected `rows` slice.
    selected_row: Option<usize>,
    /// Currently hovered/selected frame index inside `self.tree.frames`.
    active_frame: Option<usize>,
    /// Saved `active_frame` before entering `/` search mode so `Esc` cancels cleanly.
    pre_search_frame: Option<usize>,
    /// Active `/` search prompt state.
    search_mode: bool,
    search_query: String,
    search_matches: Vec<usize>,
    search_cursor: usize,
    root_total: f64,
    stacks: Option<StacksArg>,
    rebuild_stacks: Option<StacksBuilder<'a>>,
}

impl<'a> ProfileInteractiveController<'a> {
    pub fn new(
        tree: ProfileTree,
        has_base: bool,
        use_tree: bool,
        initial_focus: Option<&str>,
    ) -> Result<Self, microscope_visual::Error> {
        let engine = VisualEngine::new();
        let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
        let profile_export = compiled.index_of("profile").ok_or_else(|| {
            microscope_visual::Error::Module("missing built-in `profile` export".to_owned())
        })?;

        let mut focus_stack = Vec::new();
        if let Some(focus) = initial_focus
            && let Some(key) = resolve_focus_key(&tree, focus)
        {
            focus_stack.push(key.to_owned());
        }

        let root_total: f64 = tree
            .frames
            .iter()
            .filter(|f| f.parent.is_none())
            .map(|f| f.inclusive)
            .sum();

        let active_frame = focus_stack
            .last()
            .and_then(|key| tree.frames.iter().position(|f| f.key == *key))
            .or_else(|| (!tree.frames.is_empty()).then_some(0));

        Ok(Self {
            tree,
            has_base,
            use_tree,
            compiled,
            profile_export,
            focus_stack,
            scroll_px: 0.0,
            total_height: LEVEL_HEIGHT,
            viewport_height: LEVEL_HEIGHT * 10.0,
            data_rev: 1,
            last_indices: Vec::new(),
            staged_indices: BTreeMap::new(),
            selected_row: Some(0),
            active_frame,
            pre_search_frame: None,
            search_mode: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_cursor: 0,
            root_total,
            stacks: None,
            rebuild_stacks: None,
        })
    }

    /// Enables live `s` toggling between `code` and `native` stacks.
    #[must_use]
    pub fn with_stacks_toggle(
        mut self,
        initial: StacksArg,
        rebuild: impl FnMut(StacksArg) -> ProfileTree + 'a,
    ) -> Self {
        self.stacks = Some(initial);
        self.rebuild_stacks = Some(Box::new(rebuild));
        self
    }

    fn toggle_stacks(&mut self) -> ControllerAction {
        let (Some(cur), Some(rebuild)) = (self.stacks, self.rebuild_stacks.as_mut()) else {
            return ControllerAction::None;
        };
        let next = cur.toggle_code_native();
        let tree = rebuild(next);
        if tree.frames.is_empty() {
            return ControllerAction::None;
        }
        self.stacks = Some(next);
        self.root_total = tree
            .frames
            .iter()
            .filter(|f| f.parent.is_none())
            .map(|f| f.inclusive)
            .sum();
        self.tree = tree;
        self.focus_stack.clear();
        self.scroll_px = 0.0;
        self.selected_row = Some(0);
        self.active_frame = Some(0);
        self.search_matches.clear();
        self.search_cursor = 0;
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn current_focus(&self) -> Option<&str> {
        self.focus_stack.last().map(String::as_str)
    }

    /// Returns the typed [`microscope_visual::Selection`] for the currently active frame,
    /// matching `microscope profile --selection-json`.
    #[cfg(test)]
    #[must_use]
    pub fn active_selection(&self) -> Option<microscope_visual::Selection> {
        let idx = self.active_frame?;
        let key = self.tree.frames.get(idx).map(|f| f.key.as_str());
        super::visual::build_profile_selection(
            &self.tree,
            self.has_base,
            self.use_tree,
            self.current_focus(),
            key,
            self.data_rev,
        )
    }

    fn frame_index_for_row(&self, row: usize) -> Option<usize> {
        self.last_indices.get(row).copied()
    }

    fn update_search_matches(&mut self) {
        self.search_matches.clear();
        self.search_cursor = 0;
        if self.search_query.is_empty() {
            return;
        }
        let needle = self.search_query.to_ascii_lowercase();
        for (idx, frame) in self.tree.frames.iter().enumerate() {
            if frame.name.to_ascii_lowercase().contains(&needle) {
                self.search_matches.push(idx);
            }
        }
        if let Some(&first_match) = self.search_matches.first() {
            self.active_frame = Some(first_match);
        }
    }

    fn focus_frame_index(&mut self, frame_idx: usize) -> ControllerAction {
        let Some(frame) = self.tree.frames.get(frame_idx) else {
            return ControllerAction::None;
        };
        let key = frame.key.clone();
        if self.focus_stack.last().is_some_and(|k| k == &key) {
            return ControllerAction::RedrawStatus;
        }
        self.focus_stack.push(key);
        self.scroll_px = 0.0;
        self.active_frame = Some(frame_idx);
        self.selected_row = Some(0);
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn scroll_by(&mut self, delta_px: f64) -> ControllerAction {
        let max_scroll = (self.total_height - self.viewport_height).max(0.0);
        let next = (self.scroll_px + delta_px).clamp(0.0, max_scroll);
        if (next - self.scroll_px).abs() < 0.5 {
            return ControllerAction::None;
        }
        self.scroll_px = next;
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> ControllerAction {
        match key {
            KeyEvent::Esc => {
                self.search_mode = false;
                self.active_frame = self.pre_search_frame.take();
                self.search_query.clear();
                self.search_matches.clear();
                self.search_cursor = 0;
                ControllerAction::RedrawStatus
            }
            KeyEvent::Enter => {
                self.search_mode = false;
                self.pre_search_frame = None;
                if let Some(&matched) = self.search_matches.get(self.search_cursor) {
                    return self.focus_frame_index(matched);
                }
                ControllerAction::RedrawStatus
            }
            KeyEvent::Backspace => {
                self.search_query.pop();
                self.update_search_matches();
                ControllerAction::RedrawStatus
            }
            KeyEvent::Char(ch) => {
                if self.search_query.len() < 128 {
                    self.search_query.push(ch);
                    self.update_search_matches();
                }
                ControllerAction::RedrawStatus
            }
            _ => ControllerAction::None,
        }
    }

    fn navigate_vertical(&mut self, delta: i32, scene: Option<&ResolvedScene>) -> ControllerAction {
        if let Some(sc) = scene
            && let Some(bands) = &sc.bands
        {
            let cur_row = self.selected_row.unwrap_or(0);
            if let Some((band_idx, span_idx)) = find_band_span_for_row(bands, cur_row) {
                if let Some((nb, ns)) = navigate_band_vertical(bands, band_idx, span_idx, delta < 0)
                    && let Some(&(_, _, row)) = bands.get(nb).and_then(|b| b.spans.get(ns))
                {
                    self.selected_row = Some(row);
                    self.active_frame = self.frame_index_for_row(row);
                    return ControllerAction::RedrawStatus;
                }
                return ControllerAction::None;
            }
        }

        if self.last_indices.is_empty() {
            return ControllerAction::None;
        }
        let cur = self.selected_row.unwrap_or(0);
        let next = if delta > 0 {
            cur.saturating_add(1)
                .min(self.last_indices.len().saturating_sub(1))
        } else {
            cur.saturating_sub(1)
        };
        if next == cur && self.selected_row.is_some() {
            return ControllerAction::None;
        }
        self.selected_row = Some(next);
        self.active_frame = self.frame_index_for_row(next);
        ControllerAction::RedrawStatus
    }

    fn navigate_horizontal(
        &mut self,
        delta: i32,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        if let Some(sc) = scene
            && let Some(bands) = &sc.bands
        {
            let cur_row = self.selected_row.unwrap_or(0);
            if let Some((band_idx, span_idx)) = find_band_span_for_row(bands, cur_row)
                && let Some(band) = bands.get(band_idx)
                && !band.spans.is_empty()
            {
                let next_span = if delta > 0 {
                    span_idx
                        .saturating_add(1)
                        .min(band.spans.len().saturating_sub(1))
                } else {
                    span_idx.saturating_sub(1)
                };
                if let Some(&(_, _, row)) = band.spans.get(next_span) {
                    self.selected_row = Some(row);
                    self.active_frame = self.frame_index_for_row(row);
                    return ControllerAction::RedrawStatus;
                }
            }
        }
        ControllerAction::None
    }

    fn jump_next_match(&mut self) -> ControllerAction {
        if self.search_matches.is_empty() {
            return ControllerAction::RedrawStatus;
        }
        self.search_cursor = (self.search_cursor + 1) % self.search_matches.len();
        if let Some(&frame_idx) = self.search_matches.get(self.search_cursor) {
            return self.focus_frame_index(frame_idx);
        }
        ControllerAction::RedrawStatus
    }
    fn caller_path_label(&self, frame_idx: usize) -> String {
        let mut chain = Vec::new();
        let mut cur = Some(frame_idx);
        // Include up to 2 ancestor callers (`grandparent -> parent -> frame`) without cycles,
        // bounding segment lengths so `total=... self=...` stays visible on 80–100 col panes.
        for step in 0..3 {
            let Some(idx) = cur else {
                break;
            };
            let Some(frame) = self.tree.frames.get(idx) else {
                break;
            };
            let clean = sanitize_terminal_text(&frame.name);
            let max_chars = if step == 0 { 28 } else { 16 };
            chain.push(elide_segment(&clean, max_chars));
            cur = frame.parent;
            if cur == Some(idx) {
                break;
            }
        }
        chain.reverse();
        chain.join(" -> ")
    }
    fn project_current_view(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
    ) -> Result<Option<HostValue>, microscope_visual::Error> {
        let projection = if self.has_base {
            Projection::Differential
        } else if self.use_tree {
            Projection::Tree
        } else {
            Projection::Flame
        };
        let focus_key = self.current_focus().map(str::to_owned);
        let focus_ref = focus_key.as_deref();
        let (effective_tree, orig_map) = if projection == Projection::Tree
            && let Some(key) = focus_ref
        {
            let (narrowed, map) = narrow_tree_to_focus(&self.tree, key);
            (narrowed, Some(map))
        } else {
            (self.tree.clone(), None)
        };

        let mut projected = project(
            projection,
            &BTreeMap::new(),
            &DataResult::Tree(effective_tree.clone()),
            width,
            self.scroll_px,
            height,
            focus_ref,
            &BTreeMap::new(),
        )?;
        self.total_height = projected.total_height;
        if projected.row_count == 0 && self.scroll_px > 0.0 {
            self.scroll_px = (projected.total_height - height).max(0.0);
            projected = project(
                projection,
                &BTreeMap::new(),
                &DataResult::Tree(effective_tree),
                width,
                self.scroll_px,
                height,
                focus_ref,
                &BTreeMap::new(),
            )?;
            self.total_height = projected.total_height;
        }
        let mapped_indices: Vec<usize> = match orig_map {
            Some(map) => projected
                .indices
                .into_iter()
                .filter_map(|i| usize::try_from(i).ok().and_then(|u| map.get(u).copied()))
                .collect(),
            None => projected
                .indices
                .into_iter()
                .filter_map(|i| usize::try_from(i).ok())
                .collect(),
        };
        self.staged_indices.insert(job_id, mapped_indices);
        while self.staged_indices.len() > 16 {
            let _ = self.staged_indices.pop_first();
        }
        Ok((projected.row_count > 0).then_some(projected.input))
    }
}

fn find_band_span_for_row(bands: &[microscope_visual::Band], row: usize) -> Option<(usize, usize)> {
    for (bi, band) in bands.iter().enumerate() {
        for (si, &(_, _, span_row)) in band.spans.iter().enumerate() {
            if span_row == row {
                return Some((bi, si));
            }
        }
    }
    bands
        .iter()
        .enumerate()
        .find_map(|(bi, b)| (!b.spans.is_empty()).then_some((bi, 0)))
}

impl InteractiveController for ProfileInteractiveController<'_> {
    fn build_scene(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> Result<Option<ResolvedScene>, microscope_visual::Error> {
        if self.tree.frames.is_empty() {
            return Ok(None);
        }
        self.viewport_height = height;
        let Some(input) = self.project_current_view(job_id, width, height)? else {
            return Ok(None);
        };

        let palette = match theme {
            ThemeMode::Light => Palette::light(),
            ThemeMode::Dark => Palette::dark(),
        };
        let request = HostValue::Record(vec![
            ("input".to_owned(), input),
            (
                "context".to_owned(),
                HostValue::Record(vec![
                    ("previous".to_owned(), HostValue::Null),
                    (
                        "paths".to_owned(),
                        HostValue::Record(vec![(
                            "rows".to_owned(),
                            HostValue::Str("rows".to_owned()),
                        )]),
                    ),
                    ("width".to_owned(), HostValue::Num(width)),
                    ("height".to_owned(), HostValue::Num(height)),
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

        let encoded = encode_value(&request);
        let answer =
            self.compiled
                .draw(self.profile_export, &encoded, Some(self.tree.frames.len()))?;
        let Payload::Drawing(drawing) = answer.payload else {
            return Ok(None);
        };
        let scene = resolve_scene(&drawing, &palette)?;
        Ok(Some(scene))
    }

    fn on_frame_activated(&mut self, job_id: u64) {
        if let Some(indices) = self.staged_indices.remove(&job_id) {
            self.last_indices = indices;
        }
        self.staged_indices.retain(|&k, _| k > job_id);
        if self
            .selected_row
            .is_some_and(|r| r >= self.last_indices.len())
        {
            self.selected_row = (!self.last_indices.is_empty()).then_some(0);
        }
    }

    fn data_rev(&self) -> u64 {
        self.data_rev
    }

    fn on_key(&mut self, key: KeyEvent, scene: Option<&ResolvedScene>) -> ControllerAction {
        if self.search_mode {
            return self.handle_search_key(key);
        }
        match key {
            KeyEvent::Char('q' | 'Q') | KeyEvent::Ctrl('c') => ControllerAction::Quit,
            KeyEvent::Ctrl('z') => ControllerAction::Suspend,
            KeyEvent::Up => self.navigate_vertical(-1, scene),
            KeyEvent::Down => self.navigate_vertical(1, scene),
            KeyEvent::Left => self.navigate_horizontal(-1, scene),
            KeyEvent::Right => self.navigate_horizontal(1, scene),
            KeyEvent::Enter => self
                .active_frame
                .map_or(ControllerAction::None, |frame_idx| {
                    self.focus_frame_index(frame_idx)
                }),
            KeyEvent::Esc => {
                if self.focus_stack.pop().is_some() {
                    self.scroll_px = 0.0;
                    self.selected_row = Some(0);
                    self.active_frame = self
                        .current_focus()
                        .and_then(|key| self.tree.frames.iter().position(|f| f.key == key))
                        .or_else(|| (!self.tree.frames.is_empty()).then_some(0));
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                } else {
                    ControllerAction::None
                }
            }
            KeyEvent::Home => {
                if !self.focus_stack.is_empty() || self.scroll_px > 0.0 {
                    self.focus_stack.clear();
                    self.scroll_px = 0.0;
                    self.selected_row = Some(0);
                    self.active_frame = (!self.tree.frames.is_empty()).then_some(0);
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                } else {
                    ControllerAction::None
                }
            }
            KeyEvent::PageUp => self.scroll_by(-(self.viewport_height * 0.8).max(LEVEL_HEIGHT)),
            KeyEvent::PageDown => self.scroll_by((self.viewport_height * 0.8).max(LEVEL_HEIGHT)),
            KeyEvent::Char('/') => {
                self.search_mode = true;
                self.pre_search_frame = self.active_frame;
                self.search_query.clear();
                self.search_matches.clear();
                self.search_cursor = 0;
                ControllerAction::RedrawStatus
            }
            KeyEvent::Char('n') => self.jump_next_match(),
            KeyEvent::Char('s') => self.toggle_stacks(),
            _ => ControllerAction::None,
        }
    }

    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        match ev.kind {
            MouseKind::WheelUp => self.scroll_by(-(LEVEL_HEIGHT * 3.0)),
            MouseKind::WheelDown => self.scroll_by(LEVEL_HEIGHT * 3.0),
            MouseKind::Move(_) => {
                let (Some((lx, ly)), Some(sc)) = (logical_pos, scene) else {
                    return ControllerAction::None;
                };
                let Some(hit) = hit_at(sc, lx, ly) else {
                    return ControllerAction::None;
                };
                if let Some(row) = hit.select.as_deref().and_then(parse_row_index) {
                    let frame_idx = self.frame_index_for_row(row);
                    if self.active_frame != frame_idx {
                        self.selected_row = Some(row);
                        self.active_frame = frame_idx;
                        return ControllerAction::RedrawStatus;
                    }
                }
                ControllerAction::None
            }
            MouseKind::Press(0) => {
                let (Some((lx, ly)), Some(sc)) = (logical_pos, scene) else {
                    return ControllerAction::None;
                };
                let Some(hit) = hit_at(sc, lx, ly) else {
                    return ControllerAction::None;
                };
                if let Some(row) = hit.select.as_deref().and_then(parse_row_index)
                    && let Some(frame_idx) = self.frame_index_for_row(row)
                {
                    self.selected_row = Some(row);
                    return self.focus_frame_index(frame_idx);
                }
                ControllerAction::None
            }
            _ => ControllerAction::None,
        }
    }

    fn on_paste(&mut self, text: &str) -> ControllerAction {
        if !self.search_mode {
            return ControllerAction::None;
        }
        let clean = sanitize_terminal_text(text);
        for ch in clean.chars() {
            if self.search_query.len() >= 128 {
                break;
            }
            self.search_query.push(ch);
        }
        self.update_search_matches();
        ControllerAction::RedrawStatus
    }

    fn status_lines(&self) -> (String, Option<String>) {
        if self.search_mode {
            let count = self.search_matches.len();
            let pos = if count == 0 {
                0
            } else {
                self.search_cursor + 1
            };
            let line1 = format!(
                "/{}  ({pos}/{count} matches)",
                sanitize_terminal_text(&self.search_query)
            );
            return (
                line1,
                Some("Enter focus match | Esc cancel search | Backspace edit".to_owned()),
            );
        }

        let focus_prefix = self.current_focus().map_or_else(String::new, |key| {
            let fname = self
                .tree
                .frames
                .iter()
                .find(|f| f.key == key)
                .map_or(key, |f| f.name.as_str());
            format!("[focus: {}] ", sanitize_terminal_text(fname))
        });

        let stacks_prefix = self
            .stacks
            .map_or_else(String::new, |s| format!("[stacks: {}] ", s.label()));
        let unit = self.tree.unit.as_str();
        let line1 = self
            .active_frame
            .and_then(|i| self.tree.frames.get(i).map(|f| (i, f)))
            .map_or_else(
                || {
                    format!(
                        "{stacks_prefix}{focus_prefix}{} frames  total={}",
                        self.tree.frames.len(),
                        format_compact_weight(self.root_total, unit, false),
                    )
                },
                |(idx, frame)| {
                    let pct = if self.root_total > 0.0 {
                        (frame.inclusive / self.root_total) * 100.0
                    } else {
                        0.0
                    };
                    let delta = frame
                        .baseline
                        .map(|b| {
                            format!(
                                "  delta={}",
                                format_compact_weight(frame.inclusive - b, unit, true)
                            )
                        })
                        .unwrap_or_default();
                    format!(
                        "{stacks_prefix}{focus_prefix}{}  total={} ({pct:.1}%)  self={}{delta}",
                        self.caller_path_label(idx),
                        format_compact_weight(frame.inclusive, unit, false),
                        format_compact_weight(frame.self_weight, unit, false),
                    )
                },
            );

        let search_hint = if self.search_matches.is_empty() {
            String::new()
        } else {
            format!(
                " | n next ({}/{})",
                self.search_cursor + 1,
                self.search_matches.len()
            )
        };
        let stacks_hint = if self.stacks.is_some() {
            " | s stacks"
        } else {
            ""
        };
        let line2 = format!(
            "Arrows move | Enter/Click zoom | Esc back | Home root | PgUp/PgDn scroll | / search{search_hint}{stacks_hint} | q quit"
        );
        (line1, Some(line2))
    }
}

/// Truncates a single symbol segment with `...` if it exceeds `max_chars`
/// so long C++/glibc versioned names never push cost readouts off-screen.
fn elide_segment(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Formats profile weights compactly so the 1-line readout fits comfortably in
/// an 80-column terminal (e.g. `4.04s`, `12.3ms`, `+120ms`, `42.5k samples`).
fn format_compact_weight(value: f64, unit: &str, signed: bool) -> String {
    let sign = if signed {
        if value > 0.0 {
            "+"
        } else if value < 0.0 {
            "-"
        } else {
            ""
        }
    } else if value < 0.0 {
        "-"
    } else {
        ""
    };
    let abs = value.abs();
    if unit == "nanoseconds" || unit == "ns" {
        if abs >= 1_000_000_000.0 {
            format!("{sign}{:.2}s", abs / 1_000_000_000.0)
        } else if abs >= 1_000_000.0 {
            format!("{sign}{:.1}ms", abs / 1_000_000.0)
        } else if abs >= 1_000.0 {
            format!("{sign}{:.1}us", abs / 1_000.0)
        } else {
            format!("{sign}{abs:.0}ns")
        }
    } else if abs >= 1_000_000.0 {
        format!("{sign}{:.2}M {unit}", abs / 1_000_000.0)
    } else if abs >= 1_000.0 {
        format!("{sign}{:.1}k {unit}", abs / 1_000.0)
    } else {
        format!("{sign}{abs:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microscope_visual::ProfileFrame;

    fn sample_tree() -> ProfileTree {
        ProfileTree {
            frames: vec![
                ProfileFrame {
                    key: "f0".to_owned(),
                    name: "main".to_owned(),
                    parent: None,
                    depth: 0,
                    self_weight: 10.0,
                    inclusive: 100.0,
                    baseline: None,
                },
                ProfileFrame {
                    key: "f1".to_owned(),
                    name: "parse_json".to_owned(),
                    parent: Some(0),
                    depth: 1,
                    self_weight: 20.0,
                    inclusive: 60.0,
                    baseline: None,
                },
                ProfileFrame {
                    key: "f2".to_owned(),
                    name: "scan_token".to_owned(),
                    parent: Some(1),
                    depth: 2,
                    self_weight: 40.0,
                    inclusive: 40.0,
                    baseline: None,
                },
                ProfileFrame {
                    key: "f3".to_owned(),
                    name: "flush_out".to_owned(),
                    parent: Some(0),
                    depth: 1,
                    self_weight: 30.0,
                    inclusive: 30.0,
                    baseline: None,
                },
            ],
            unit: "ms".to_owned(),
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
            functions: None,
        }
    }

    #[test]
    fn controller_focus_tree_remap_search_cancel_esc_and_post_scroll_resize() {
        // 1. Initial `--tree --focus parse_json` sets active_frame to `parse_json` (idx 1)
        //    and remaps narrowed row indices back into `self.tree.frames` only on activation.
        let mut ctrl =
            ProfileInteractiveController::new(sample_tree(), false, true, Some("parse_json"))
                .expect("init controller");
        assert_eq!(ctrl.active_frame, Some(1));
        let sel = ctrl.active_selection().expect("active selection");
        assert_eq!(sel.key, "f1");
        assert_eq!(sel.view_id, "profile.tree");
        assert_eq!(sel.caller_chain, vec!["main", "parse_json"]);
        let (line1, _) = ctrl.status_lines();
        assert!(
            line1.contains("main -> parse_json"),
            "status must include caller path, got: {line1}"
        );
        let scene = ctrl
            .build_scene(1, 600.0, 200.0, ThemeMode::Dark)
            .expect("build scene")
            .expect("some scene");
        // Before `on_frame_activated`, last_indices is still empty (no stale race).
        assert!(ctrl.last_indices.is_empty());
        ctrl.on_frame_activated(1);
        assert_eq!(ctrl.last_indices, vec![1, 2]);
        // Navigate down to `scan_token` (index 2 in original tree, not index 1!)
        assert_eq!(
            ctrl.on_key(KeyEvent::Down, Some(&scene)),
            ControllerAction::RedrawStatus
        );
        assert_eq!(ctrl.active_frame, Some(2));
        let (line_deep, _) = ctrl.status_lines();
        assert!(
            line_deep.contains("main -> parse_json -> scan_token"),
            "expected full caller chain, got: {line_deep}"
        );

        // 2. Enter zooms into `scan_token`; Esc pops back to `parse_json` (idx 1, not 0).
        assert_eq!(
            ctrl.on_key(KeyEvent::Enter, Some(&scene)),
            ControllerAction::RedrawFrame
        );
        assert_eq!(ctrl.current_focus(), Some("f2"));
        assert_eq!(
            ctrl.on_key(KeyEvent::Esc, Some(&scene)),
            ControllerAction::RedrawFrame
        );
        assert_eq!(ctrl.current_focus(), Some("f1"));
        assert_eq!(ctrl.active_frame, Some(1));

        // 3. `/` search + `Esc` cancels cleanly: restores pre-search active_frame and clears matches.
        assert_eq!(
            ctrl.on_key(KeyEvent::Char('/'), Some(&scene)),
            ControllerAction::RedrawStatus
        );
        assert_eq!(
            ctrl.on_key(KeyEvent::Char('f'), Some(&scene)),
            ControllerAction::RedrawStatus
        );
        assert_eq!(ctrl.active_frame, Some(3)); // matched `flush_out`
        assert_eq!(
            ctrl.on_key(KeyEvent::Esc, Some(&scene)),
            ControllerAction::RedrawStatus
        );
        assert_eq!(ctrl.active_frame, Some(1));
        assert!(ctrl.search_matches.is_empty());

        // 4. Post-scroll resize: if scroll_px exceeds enlarged height, build_scene clamps & re-projects.
        ctrl.scroll_px = 5_000.0;
        let resized = ctrl
            .build_scene(2, 600.0, 400.0, ThemeMode::Dark)
            .expect("clamped build scene");
        assert!(resized.is_some());
        assert!(ctrl.scroll_px < 5_000.0);
    }
}
