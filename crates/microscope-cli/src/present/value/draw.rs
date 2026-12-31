//! Shared debugger-visualizer draw-input preparation, stop-keyed caching,
//! `previous`-stop history, guest `Control` validation, and selection path
//! resolution shared by DAP (`microscope/draw`) and the CLI REPL (`draw`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use microscope_engine::{
    DebuggerHandle, Evaluation, EvaluationMode, ExecutionContext, Expression, Renderer,
    StackFrameId, StopContext, StopId, VariableState,
};
use microscope_visual::{
    ArrayKind, Control, HostValue, Palette, ThemeMode, apply_path_offset, join_expression_path,
    strip_path_offset,
};
use serde::Serialize;

use super::host_value::{Walk, WalkedInput, input_limits, pointee_with_drawings};

/// Lightweight metadata describing one walked visualizer input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrawInputMeta {
    pub name: String,
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_offset: Option<u64>,
}

/// Walked visualizer inputs ready for `microscope_visual_v1` encoding and
/// host-side selection inspection without re-reading target memory.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedInputs {
    pub meta: Vec<DrawInputMeta>,
    pub record: Vec<(String, HostValue)>,
}

impl PreparedInputs {
    /// Returns the inputs as a `HostValue::Record`.
    #[must_use]
    pub fn as_host_value(&self) -> HostValue {
        HostValue::Record(self.record.clone())
    }

    /// Encodes the inputs record in `microscope_visual_v1` binary wire format.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        microscope_visual::encode_value(&self.as_host_value())
    }

    /// Builds the `context.paths` record mapping input name to program path (or `null`).
    #[must_use]
    pub fn paths_host_value(&self) -> HostValue {
        HostValue::Record(
            self.meta
                .iter()
                .map(|m| {
                    let val = m
                        .path
                        .as_ref()
                        .map_or(HostValue::Null, |p| HostValue::Str(p.clone()));
                    (m.name.clone(), val)
                })
                .collect(),
        )
    }

    /// Builds the `context.path_offsets` record for sliced array/range inputs.
    #[must_use]
    pub fn path_offsets_host_value(&self) -> HostValue {
        HostValue::Record(
            self.meta
                .iter()
                .filter_map(|m| {
                    let offset = m.path_offset.filter(|&o| o > 0)?;
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "slice offsets fit within exact f64 range in microscope_visual_v1"
                    )]
                    Some((m.name.clone(), HostValue::Num(offset as f64)))
                })
                .collect(),
        )
    }

    /// Formats the target debugger expression corresponding to a guest `select` path
    /// (e.g. root `"life"` + select `"cells[1311]"` -> `"life.cells[1311]"`).
    ///
    /// Adjusts only the trailing `tail` after the matched input `base` so nested
    /// base expressions like `matrix[0]` with `path_offset = 10` keep `matrix[0]`
    /// intact instead of shifting the base's own `[0]`.
    #[must_use]
    pub fn resolve_expression_path(&self, root_expression: &str, select_path: &str) -> String {
        let adjusted = self
            .matching_input(select_path)
            .and_then(|(meta, _, base, tail)| {
                let offset = usize::try_from(meta.path_offset.unwrap_or(0)).ok()?;
                if offset == 0 || tail.is_empty() {
                    return Some(select_path.to_owned());
                }
                // If `strip_path_offset` succeeds on `tail`, the guest already applied
                // `path_offset` (via SDK `Input::origin`). Otherwise shift raw 0-based
                // index in `tail` by `offset` and recombine with `base`.
                let adjusted_tail = if strip_path_offset(tail, offset).is_some() {
                    tail.to_owned()
                } else {
                    apply_path_offset(tail, offset)?
                };
                Some(format!("{base}{adjusted_tail}"))
            })
            .unwrap_or_else(|| select_path.to_owned());

        let root = if is_plain_expression(root_expression) {
            root_expression.to_owned()
        } else {
            format!("({root_expression})")
        };
        join_expression_path(&root, &adjusted)
    }

    /// Resolves a guest `select` path against the cached walked `HostValue` inputs
    /// without reading target memory.
    #[must_use]
    pub fn resolve_selected_value(&self, select_path: &str) -> Option<String> {
        let (meta, value, _, tail) = self.matching_input(select_path)?;
        let offset = usize::try_from(meta.path_offset.unwrap_or(0)).unwrap_or(0);
        let resolved = walk_selected_path(value, tail, offset)?;
        Some(format_host_value(&resolved))
    }

    fn matching_input<'a>(
        &'a self,
        select_path: &'a str,
    ) -> Option<(&'a DrawInputMeta, &'a HostValue, &'a str, &'a str)> {
        // First try inputs with a non-empty base path (or input name when path is None).
        for (meta, (_, value)) in self.meta.iter().zip(self.record.iter()) {
            let base = meta.path.as_deref().unwrap_or(meta.name.as_str());
            if base.is_empty() {
                continue;
            }
            if let Some(rest) = select_path.strip_prefix(base)
                && (rest.is_empty() || rest.starts_with('.') || rest.starts_with('['))
            {
                return Some((meta, value, base, rest));
            }
        }
        // Fallback: explicit-renderer inputs carry `path = Some("")` and `name = "values"`.
        for (meta, (_, value)) in self.meta.iter().zip(self.record.iter()) {
            if meta.path.as_deref() == Some("") {
                if let Some(rest) = select_path.strip_prefix(meta.name.as_str())
                    && (rest.is_empty() || rest.starts_with('.') || rest.starts_with('['))
                {
                    return Some((meta, value, meta.name.as_str(), rest));
                }
                if select_path.is_empty()
                    || select_path.starts_with('[')
                    || select_path.starts_with('.')
                    || select_path
                        .as_bytes()
                        .first()
                        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_' || *b == b'$')
                {
                    return Some((meta, value, "", select_path));
                }
            }
        }
        None
    }
}

/// Complete output of preparing a debugger expression for visualization.
#[derive(Clone, Debug)]
pub struct PreparedDraw {
    pub renderer: Arc<Renderer>,
    pub offered: bool,
    pub inputs: Result<PreparedInputs, String>,
    pub summary: String,
}

/// Failure modes while evaluating an expression or selecting a renderer.
#[derive(Debug)]
pub enum PrepareDrawError {
    Expression(microscope_engine::Error),
    Engine(microscope_engine::Error),
    RangeNotDrawable,
    NoOfferedRenderer { expression: String },
    UnknownRenderer(String),
}

impl std::fmt::Display for PrepareDrawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expression(err) | Self::Engine(err) => write!(f, "{err}"),
            Self::RangeNotDrawable => {
                f.write_str("a range of elements is drawn one element at a time")
            }
            Self::NoOfferedRenderer { expression } => write!(
                f,
                "no view offers a visualizer for `{expression}`; pass `--renderer <name>` to choose one"
            ),
            Self::UnknownRenderer(name) => write!(f, "no renderer is named `{name}`"),
        }
    }
}

impl std::error::Error for PrepareDrawError {}

/// Shared draw-input preparation used by both DAP (`microscope/draw`) and the
/// CLI REPL (`draw`).
///
/// Evaluates `expression_text`, dereferences pointers whose pointee offers
/// visualizers, resolves an offered `.views` visualizer or explicit renderer
/// fallback, and walks all inputs under [`input_limits`] (`MOST_DEPTH = 16`,
/// `MOST_VALUES = 65_536`).
pub async fn prepare_draw_inputs(
    handle: &DebuggerHandle,
    context: StopContext,
    expression_text: &str,
    requested_renderer: Option<&str>,
) -> Result<PreparedDraw, PrepareDrawError> {
    let expression = Expression::parse(expression_text).map_err(|failure| {
        PrepareDrawError::Expression(microscope_engine::Error::Expression(failure))
    })?;
    let evaluation = handle
        .at(context)
        .evaluate_with(&expression, EvaluationMode::Read, input_limits())
        .await
        .map_err(PrepareDrawError::Engine)?;
    let Evaluation::Value { value, .. } = evaluation else {
        return Err(PrepareDrawError::RangeNotDrawable);
    };

    let value = pointee_with_drawings(handle, context, expression_text, value).await;
    let summary = super::summary(value.type_info.as_ref(), &value.state);

    let offered_list = match &value.state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } => presentation.visualizers.as_ref(),
        _ => &[],
    };

    let offered = requested_renderer.map_or_else(
        || offered_list.first().cloned(),
        |name| {
            offered_list
                .iter()
                .find(|v| *v.renderer.name == *name)
                .cloned()
        },
    );

    let is_offered = offered.is_some();
    let mut walk = Walk::new(handle);

    let (renderer, walked_inputs) = if let Some(visualizer) = offered {
        let inputs = handle
            .visualizer_inputs(Arc::clone(&visualizer.inputs), input_limits())
            .await
            .map_err(PrepareDrawError::Engine)?;
        (Arc::clone(&visualizer.renderer), walk.inputs(&inputs).await)
    } else {
        let Some(name) = requested_renderer else {
            return Err(PrepareDrawError::NoOfferedRenderer {
                expression: expression_text.to_owned(),
            });
        };
        let renderer = handle
            .renderers()
            .await
            .map_err(PrepareDrawError::Engine)?
            .iter()
            .find(|r| *r.name == *name)
            .cloned()
            .ok_or_else(|| PrepareDrawError::UnknownRenderer(name.to_owned()))?;
        let walked = walk
            .value(value.type_info.as_ref(), &value.state, "values", 0)
            .await;
        (
            renderer,
            vec![WalkedInput {
                name: "values".to_owned(),
                value: walked,
                path: Some(String::new()),
                path_offset: None,
            }],
        )
    };

    let inputs = collect_walked_inputs(walked_inputs);

    Ok(PreparedDraw {
        renderer,
        offered: is_offered,
        inputs,
        summary,
    })
}

fn collect_walked_inputs(inputs: Vec<WalkedInput>) -> Result<PreparedInputs, String> {
    let mut meta = Vec::with_capacity(inputs.len());
    let mut record = Vec::with_capacity(inputs.len());
    for input in inputs {
        let value = input.value?;
        meta.push(DrawInputMeta {
            name: input.name.clone(),
            path: input.path,
            path_offset: input.path_offset,
        });
        record.push((input.name, value));
    }
    Ok(PreparedInputs { meta, record })
}

/// Builds the full `microscope_visual_v1` request envelope passed to a guest
/// visualizer (`input`, `context`, `state`).
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "maps 1:1 to the microscope_visual_v1 host request fields"
)]
pub fn build_draw_request(
    inputs: &PreparedInputs,
    previous: Option<&HostValue>,
    width: f64,
    height: f64,
    theme: ThemeMode,
    palette: &Palette,
    controls: &BTreeMap<String, ControlValue>,
    selected: Option<&str>,
) -> HostValue {
    let control_entries: Vec<(String, HostValue)> = controls
        .iter()
        .map(|(k, v)| (k.clone(), v.to_host_value()))
        .collect();

    HostValue::Record(vec![
        ("input".to_owned(), inputs.as_host_value()),
        (
            "context".to_owned(),
            HostValue::Record(vec![
                (
                    "previous".to_owned(),
                    previous.cloned().unwrap_or(HostValue::Null),
                ),
                ("paths".to_owned(), inputs.paths_host_value()),
                ("path_offsets".to_owned(), inputs.path_offsets_host_value()),
                ("width".to_owned(), HostValue::Num(width)),
                ("height".to_owned(), HostValue::Num(height)),
                (
                    "theme".to_owned(),
                    HostValue::Str(theme.as_str().to_owned()),
                ),
                ("palette".to_owned(), palette.to_host_value()),
                ("zones".to_owned(), HostValue::List(Vec::new())),
            ]),
        ),
        (
            "state".to_owned(),
            HostValue::Record(vec![
                ("controls".to_owned(), HostValue::Record(control_entries)),
                (
                    "selected".to_owned(),
                    selected.map_or(HostValue::Null, |s| HostValue::Str(s.to_owned())),
                ),
            ]),
        ),
    ])
}

/// Typed host value for a guest visualizer [`Control`].
#[derive(Clone, Debug, PartialEq)]
pub enum ControlValue {
    Number(f64),
    Bool(bool),
    Choice(String),
}

impl ControlValue {
    #[must_use]
    pub fn to_host_value(&self) -> HostValue {
        match self {
            Self::Number(v) => HostValue::Num(*v),
            Self::Bool(b) => HostValue::Bool(*b),
            Self::Choice(s) => HostValue::Str(s.clone()),
        }
    }

    #[must_use]
    pub fn display_short(&self) -> String {
        match self {
            Self::Number(v) => {
                if (v.fract()).abs() < 1e-9 {
                    format!("{v:.0}")
                } else {
                    format!("{v:.2}")
                }
            }
            Self::Bool(true) => "on".to_owned(),
            Self::Bool(false) => "off".to_owned(),
            Self::Choice(s) => s.clone(),
        }
    }

    const fn kind_name(&self) -> &'static str {
        match self {
            Self::Number(_) => "number",
            Self::Bool(_) => "boolean",
            Self::Choice(_) => "choice",
        }
    }
}

/// Validation failure returned when updating a guest visualizer [`Control`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlUpdateError {
    UnknownKey(String),
    MismatchedType {
        name: String,
        expected: &'static str,
        got: &'static str,
    },
    OutOfRange {
        name: String,
        detail: String,
    },
}

impl std::fmt::Display for ControlUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKey(name) => write!(f, "unknown visualizer control `{name}`"),
            Self::MismatchedType {
                name,
                expected,
                got,
            } => write!(f, "control `{name}` expects {expected}, got {got}"),
            Self::OutOfRange { name, detail } => {
                write!(f, "control `{name}` value out of range: {detail}")
            }
        }
    }
}

impl std::error::Error for ControlUpdateError {}

/// Strictly validates a typed control update against the guest's declared
/// [`Control`] list (rejecting unknown keys, mismatched types, and out-of-range
/// or non-finite values).
pub fn validate_control_update(
    controls: &[Control],
    name: &str,
    value: ControlValue,
) -> Result<ControlValue, ControlUpdateError> {
    let Some(control) = controls.iter().find(|c| control_name(c) == name) else {
        return Err(ControlUpdateError::UnknownKey(name.to_owned()));
    };

    match (control, value) {
        (Control::Slider { least, most, .. }, ControlValue::Number(v)) => {
            if !v.is_finite() || v < *least || v > *most {
                return Err(ControlUpdateError::OutOfRange {
                    name: name.to_owned(),
                    detail: format!("{v} is outside {least}..={most}"),
                });
            }
            Ok(ControlValue::Number(v))
        }
        (Control::Slider { .. }, other) => Err(ControlUpdateError::MismatchedType {
            name: name.to_owned(),
            expected: "number",
            got: other.kind_name(),
        }),
        (Control::Toggle { .. }, ControlValue::Bool(b)) => Ok(ControlValue::Bool(b)),
        (Control::Toggle { .. }, other) => Err(ControlUpdateError::MismatchedType {
            name: name.to_owned(),
            expected: "boolean",
            got: other.kind_name(),
        }),
        (Control::Choice { options, .. }, ControlValue::Choice(choice)) => {
            if options.iter().any(|opt| opt == &choice) {
                Ok(ControlValue::Choice(choice))
            } else {
                Err(ControlUpdateError::OutOfRange {
                    name: name.to_owned(),
                    detail: format!("`{choice}` is not one of [{}]", options.join(", ")),
                })
            }
        }
        (Control::Choice { .. }, other) => Err(ControlUpdateError::MismatchedType {
            name: name.to_owned(),
            expected: "choice",
            got: other.kind_name(),
        }),
    }
}

/// Parses a `--set key=value` string into `(key, raw_value)`.
pub fn parse_control_assignment(spec: &str) -> Result<(&str, &str), String> {
    let Some((key, value)) = spec.split_once('=') else {
        return Err(format!(
            "invalid `--set` argument `{spec}`; expected `<name>=<value>`"
        ));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(format!(
            "invalid `--set` argument `{spec}`; control name cannot be empty"
        ));
    }
    Ok((key, value.trim()))
}

/// Parses a CLI `--set name=raw` string according to the guest's declared
/// [`Control`] schema and validates it via [`validate_control_update`].
pub fn parse_and_validate_control_arg(
    controls: &[Control],
    name: &str,
    raw: &str,
) -> Result<ControlValue, ControlUpdateError> {
    let Some(control) = controls.iter().find(|c| control_name(c) == name) else {
        return Err(ControlUpdateError::UnknownKey(name.to_owned()));
    };

    let candidate = match control {
        Control::Slider { .. } => raw.parse::<f64>().map_or_else(
            |_| {
                if matches!(raw, "true" | "false" | "on" | "off") {
                    ControlValue::Bool(matches!(raw, "true" | "on"))
                } else {
                    ControlValue::Choice(raw.to_owned())
                }
            },
            ControlValue::Number,
        ),
        Control::Toggle { .. } => match raw {
            "true" | "on" => ControlValue::Bool(true),
            "false" | "off" => ControlValue::Bool(false),
            _ if raw.parse::<f64>().is_ok() => ControlValue::Number(0.0),
            _ => ControlValue::Choice(raw.to_owned()),
        },
        Control::Choice { .. } => ControlValue::Choice(raw.to_owned()),
    };

    validate_control_update(controls, name, candidate)
}

/// Returns the name of a [`Control`].
#[must_use]
pub fn control_name(control: &Control) -> &str {
    match control {
        Control::Slider { name, .. }
        | Control::Toggle { name, .. }
        | Control::Choice { name, .. } => name,
    }
}

/// Returns the current [`ControlValue`] reported by a [`Control`].
#[must_use]
pub fn control_current_value(control: &Control) -> ControlValue {
    match control {
        Control::Slider { now, .. } => ControlValue::Number(*now),
        Control::Toggle { now, .. } => ControlValue::Bool(*now),
        Control::Choice { options, now, .. } => {
            ControlValue::Choice(options.get(*now).cloned().unwrap_or_default())
        }
    }
}

/// Composite key identifying a debugger stop, execution context, frame, and
/// visualizer module digest. Any change invalidates cached inputs and selection.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DrawStopKey {
    pub stop_id: StopId,
    pub execution: ExecutionContext,
    pub frame_id: StackFrameId,
    pub module_digest: Arc<str>,
}

/// Full cache key for a prepared drawing at a specific stop/frame/module digest.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DrawCacheKey {
    pub stop: DrawStopKey,
    pub expression: String,
    pub renderer: String,
}

/// Selected element resolved from a visualizer hit on the current stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedPart {
    pub select_path: String,
    pub expr_path: String,
    pub value_text: String,
    pub title: Option<String>,
}

/// Error returned when an operation attempts to read or select against a stale
/// `(stop_id, execution, frame_id, module_digest)` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleDrawKey;

impl std::fmt::Display for StaleDrawKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stale draw key: stop, frame, or visualizer module changed")
    }
}

impl std::error::Error for StaleDrawKey {}

/// Stop-, frame-, and module-digest-scoped cache guarding both walked inputs
/// and active selection paths so stale keys never read target memory.
#[derive(Clone, Debug)]
pub struct DrawCache<T> {
    active_stop: Option<DrawStopKey>,
    views_epoch: u64,
    entries: BTreeMap<DrawCacheKey, T>,
    selected: Option<(DrawCacheKey, SelectedPart)>,
}

impl<T> Default for DrawCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DrawCache<T> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_stop: None,
            views_epoch: 0,
            entries: BTreeMap::new(),
            selected: None,
        }
    }

    /// Invalidates all cached entries and selection paths when `.views` files
    /// are reloaded or cleared.
    pub fn invalidate_views(&mut self) {
        self.views_epoch = self.views_epoch.saturating_add(1);
        self.active_stop = None;
        self.entries.clear();
        self.selected = None;
    }

    /// Activates `stop` as the current key. If any field of `(stop_id,
    /// execution, frame_id, module_digest)` differs from the previously active
    /// stop key, clears stale cached entries and selection paths immediately
    /// before any target memory read can occur.
    ///
    /// Returns `true` if prior state was invalidated.
    pub fn begin_stop(&mut self, stop: DrawStopKey) -> bool {
        if self.active_stop.as_ref() == Some(&stop) {
            return false;
        }
        let invalidated =
            self.active_stop.is_some() || !self.entries.is_empty() || self.selected.is_some();
        self.entries.retain(|k, _| k.stop == stop);
        if self.selected.as_ref().is_some_and(|(k, _)| k.stop != stop) {
            self.selected = None;
        }
        self.active_stop = Some(stop);
        invalidated
    }

    /// Synchronizes only the debugger stop/execution/frame triple (before a
    /// module digest is known). Clears all entries and selection whenever the
    /// stop, thread/task, or stack frame changes.
    pub fn sync_stop_frame(
        &mut self,
        stop_id: StopId,
        execution: ExecutionContext,
        frame_id: StackFrameId,
    ) -> bool {
        let changed = self.active_stop.as_ref().is_some_and(|active| {
            active.stop_id != stop_id
                || active.execution != execution
                || active.frame_id != frame_id
        });
        if changed {
            self.entries.clear();
            self.selected = None;
            self.active_stop = None;
        }
        changed
    }

    /// Invokes `read_memory` ONLY when `requested` matches the currently active
    /// `(stop_id, execution, frame_id, module_digest)` key. Stale keys are
    /// rejected with [`StaleDrawKey`] BEFORE `read_memory` is ever called.
    pub fn read_if_current<R, F>(
        &self,
        requested: &DrawStopKey,
        read_memory: F,
    ) -> Result<R, StaleDrawKey>
    where
        F: FnOnce() -> R,
    {
        if self.active_stop.as_ref() != Some(requested) {
            return Err(StaleDrawKey);
        }
        Ok(read_memory())
    }

    #[must_use]
    pub fn get(&self, key: &DrawCacheKey) -> Option<&T> {
        if self.active_stop.as_ref() != Some(&key.stop) {
            return None;
        }
        self.entries.get(key)
    }

    pub fn get_mut(&mut self, key: &DrawCacheKey) -> Option<&mut T> {
        if self.active_stop.as_ref() != Some(&key.stop) {
            return None;
        }
        self.entries.get_mut(key)
    }

    /// Inserts a cached entry only if `key.stop` matches the active stop key.
    pub fn insert(&mut self, key: DrawCacheKey, entry: T) -> Result<(), StaleDrawKey> {
        if self.active_stop.as_ref() != Some(&key.stop) {
            return Err(StaleDrawKey);
        }
        self.entries.insert(key, entry);
        Ok(())
    }

    /// Records the active selection path only if `key.stop` matches the active stop key.
    pub fn set_selection(
        &mut self,
        key: DrawCacheKey,
        part: SelectedPart,
    ) -> Result<(), StaleDrawKey> {
        if self.active_stop.as_ref() != Some(&key.stop) {
            return Err(StaleDrawKey);
        }
        self.selected = Some((key, part));
        Ok(())
    }

    /// Returns the active selection only if it matches `key` exactly.
    #[must_use]
    pub fn active_selection(&self, key: &DrawCacheKey) -> Option<&SelectedPart> {
        if self.active_stop.as_ref() != Some(&key.stop) {
            return None;
        }
        let (stored_key, part) = self.selected.as_ref()?;
        (stored_key == key).then_some(part)
    }

    /// Clears the current selection.
    pub fn clear_selection(&mut self) {
        self.selected = None;
    }
}

/// Per-`(expression, renderer_name)` ring history of `(StopId, HostValue)` inputs
/// (capped at 4 entries, matching `drawController.ts`) used to supply
/// `context.previous` for cross-stop diffs.
#[derive(Clone, Debug, Default)]
pub struct DrawHistory {
    entries: BTreeMap<(String, String), Vec<(StopId, HostValue)>>,
}

impl DrawHistory {
    const RING_CAPACITY: usize = 4;

    /// Returns the most recent remembered input strictly before `current_stop`.
    #[must_use]
    pub fn before(
        &self,
        expression: &str,
        renderer: &str,
        current_stop: StopId,
    ) -> Option<&HostValue> {
        let list = self
            .entries
            .get(&(expression.to_owned(), renderer.to_owned()))?;
        list.iter()
            .rev()
            .find(|(stop, _)| *stop < current_stop)
            .map(|(_, val)| val)
    }

    /// Records `input` at `stop` for `(expression, renderer)`, keeping up to 4
    /// stops in ascending `StopId` order.
    pub fn remember(&mut self, expression: &str, renderer: &str, stop: StopId, input: HostValue) {
        let list = self
            .entries
            .entry((expression.to_owned(), renderer.to_owned()))
            .or_default();
        list.retain(|(s, _)| *s != stop);
        list.push((stop, input));
        list.sort_by_key(|(s, _)| *s);
        if list.len() > Self::RING_CAPACITY {
            let excess = list.len() - Self::RING_CAPACITY;
            list.drain(0..excess);
        }
    }

    /// Clears all cross-stop diff history (used when launching a new inferior,
    /// switching processes, or after target exit).
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Checks whether `expression` is a plain identifier/field/index chain that does
/// not need parentheses when joining a child selection path.
#[must_use]
pub fn is_plain_expression(expr: &str) -> bool {
    let mut chars = expr.chars().peekable();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            chars.next();
        } else if ch == '.' {
            chars.next();
            let Some(&next) = chars.peek() else {
                return false;
            };
            if !(next.is_ascii_alphabetic() || next == '_' || next == '$') {
                return false;
            }
        } else if ch == '[' {
            chars.next();
            let mut digits = false;
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    digits = true;
                    chars.next();
                } else {
                    break;
                }
            }
            if !digits || chars.next() != Some(']') {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// Walks a `select` path suffix (e.g. `"[1311]"` or `".x[2].y"`) into a cached
/// [`HostValue`], subtracting `first_offset` from the first `[index]` step.
#[must_use]
pub fn walk_selected_path(
    root: &HostValue,
    tail: &str,
    mut first_offset: usize,
) -> Option<HostValue> {
    let mut current = root.clone();
    let bytes = tail.as_bytes();
    let mut pos = 0;

    while let Some(&byte) = bytes.get(pos) {
        match byte {
            b'.' => {
                pos += 1;
                let start = pos;
                while bytes
                    .get(pos)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                {
                    pos += 1;
                }
                if pos == start {
                    return None;
                }
                let member = tail.get(start..pos)?;
                first_offset = 0;
                current = lookup_member(&current, member)?;
            }
            b'[' => {
                pos += 1;
                let start = pos;
                while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                    pos += 1;
                }
                if pos == start || bytes.get(pos) != Some(&b']') {
                    return None;
                }
                let raw_idx: usize = tail.get(start..pos)?.parse().ok()?;
                pos += 1;
                let idx = raw_idx.checked_sub(first_offset)?;
                first_offset = 0;
                current = lookup_index(&current, idx)?;
            }
            b if pos == 0 && (b.is_ascii_alphabetic() || b == b'_' || b == b'$') => {
                let start = pos;
                while bytes
                    .get(pos)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                {
                    pos += 1;
                }
                let member = tail.get(start..pos)?;
                first_offset = 0;
                current = lookup_member(&current, member)?;
            }
            _ => return None,
        }
    }

    Some(current)
}

fn lookup_member(value: &HostValue, member: &str) -> Option<HostValue> {
    match value {
        HostValue::Record(fields) => fields
            .iter()
            .find(|(k, _)| k == member)
            .map(|(_, v)| v.clone()),
        HostValue::Map(entries) => entries
            .iter()
            .find(|(k, _)| matches!(k, HostValue::Str(s) if s == member))
            .map(|(_, v)| v.clone()),
        HostValue::Enum { name, value } => match member {
            "name" => name.as_ref().map(|n| HostValue::Str(n.clone())),
            "value" => Some((**value).clone()),
            _ => None,
        },
        _ => None,
    }
}

fn lookup_index(value: &HostValue, index: usize) -> Option<HostValue> {
    match value {
        HostValue::List(items) => items.get(index).cloned(),
        HostValue::Array { kind, bytes } => read_array_element(*kind, bytes, index),
        HostValue::Map(entries) => entries.get(index).map(|(_, v)| v.clone()),
        HostValue::Record(fields) => fields.get(index).map(|(_, v)| v.clone()),
        HostValue::Table(table) => {
            if index >= table.row_count {
                return None;
            }
            let row = table
                .columns
                .iter()
                .map(|col| (col.name.clone(), table_cell(&col.data, index)))
                .collect();
            Some(HostValue::Record(row))
        }
        _ => None,
    }
}

fn read_array_element(kind: ArrayKind, bytes: &[u8], index: usize) -> Option<HostValue> {
    let size = kind.element_size();
    let start = index.checked_mul(size)?;
    let end = start.checked_add(size)?;
    let slice = bytes.get(start..end)?;
    Some(match kind {
        ArrayKind::I8 => {
            let b: [u8; 1] = slice.try_into().ok()?;
            HostValue::Int(i128::from(i8::from_le_bytes(b)))
        }
        ArrayKind::U8 | ArrayKind::U8Clamped => {
            let b: [u8; 1] = slice.try_into().ok()?;
            HostValue::Int(i128::from(b[0]))
        }
        ArrayKind::I16 => {
            let b: [u8; 2] = slice.try_into().ok()?;
            HostValue::Int(i128::from(i16::from_le_bytes(b)))
        }
        ArrayKind::U16 => {
            let b: [u8; 2] = slice.try_into().ok()?;
            HostValue::Int(i128::from(u16::from_le_bytes(b)))
        }
        ArrayKind::I32 => {
            let b: [u8; 4] = slice.try_into().ok()?;
            HostValue::Int(i128::from(i32::from_le_bytes(b)))
        }
        ArrayKind::U32 => {
            let b: [u8; 4] = slice.try_into().ok()?;
            HostValue::Int(i128::from(u32::from_le_bytes(b)))
        }
        ArrayKind::I64 => {
            let b: [u8; 8] = slice.try_into().ok()?;
            HostValue::Int(i128::from(i64::from_le_bytes(b)))
        }
        ArrayKind::U64 => {
            let b: [u8; 8] = slice.try_into().ok()?;
            HostValue::Int(i128::from(u64::from_le_bytes(b)))
        }
        ArrayKind::F32 => {
            let b: [u8; 4] = slice.try_into().ok()?;
            HostValue::Num(f64::from(f32::from_le_bytes(b)))
        }
        ArrayKind::F64 => {
            let b: [u8; 8] = slice.try_into().ok()?;
            HostValue::Num(f64::from_le_bytes(b))
        }
    })
}

fn table_cell(data: &microscope_visual::ColumnData, row: usize) -> HostValue {
    let is_valid = |valid: Option<&Vec<bool>>| {
        valid.is_none_or(|bits| bits.get(row).copied().unwrap_or(false))
    };
    match data {
        microscope_visual::ColumnData::F64 { values, valid } if is_valid(valid.as_ref()) => values
            .get(row)
            .map_or(HostValue::Null, |&v| HostValue::Num(v)),
        microscope_visual::ColumnData::I128 { values, valid } if is_valid(valid.as_ref()) => values
            .get(row)
            .map_or(HostValue::Null, |&v| HostValue::Int(v)),
        microscope_visual::ColumnData::Bool { values, valid } if is_valid(valid.as_ref()) => values
            .get(row)
            .map_or(HostValue::Null, |&v| HostValue::Bool(v)),
        microscope_visual::ColumnData::Str { values, valid } if is_valid(valid.as_ref()) => values
            .get(row)
            .map_or(HostValue::Null, |v| HostValue::Str(v.clone())),
        microscope_visual::ColumnData::Any(values) => {
            values.get(row).cloned().unwrap_or(HostValue::Null)
        }
        microscope_visual::ColumnData::Nulls
        | microscope_visual::ColumnData::F64 { .. }
        | microscope_visual::ColumnData::I128 { .. }
        | microscope_visual::ColumnData::Bool { .. }
        | microscope_visual::ColumnData::Str { .. } => HostValue::Null,
    }
}

/// Formats a [`HostValue`] compactly for status-strip selection readouts.
#[must_use]
pub fn format_host_value(value: &HostValue) -> String {
    match value {
        HostValue::Null => "null".to_owned(),
        HostValue::Bool(b) => b.to_string(),
        HostValue::Num(n) => {
            if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{n:.0}")
            } else {
                format!("{n}")
            }
        }
        HostValue::Int(i) => i.to_string(),
        HostValue::Wide(w) => w.to_string(),
        HostValue::Str(s) => format!("{s:?}"),
        HostValue::Enum {
            name: Some(n),
            value,
        } => {
            format!("{n} ({})", format_host_value(value))
        }
        HostValue::Enum { name: None, value } => format_host_value(value),
        HostValue::List(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().take(8).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&format_host_value(item));
            }
            if items.len() > 8 {
                let _ = write!(out, ", ... ({} total)", items.len());
            }
            out.push(']');
            out
        }
        HostValue::Array { kind, bytes } => {
            let count = bytes.len() / kind.element_size().max(1);
            let mut out = String::from("[");
            for i in 0..count.min(8) {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Some(el) = read_array_element(*kind, bytes, i) {
                    out.push_str(&format_host_value(&el));
                }
            }
            if count > 8 {
                let _ = write!(out, ", ... ({count} total)");
            }
            out.push(']');
            out
        }
        HostValue::Record(fields) => {
            let mut out = String::from("{");
            for (i, (k, v)) in fields.iter().take(8).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{k}: {}", format_host_value(v));
            }
            if fields.len() > 8 {
                let _ = write!(out, ", ... ({} fields)", fields.len());
            }
            out.push('}');
            out
        }
        HostValue::Map(entries) => {
            let mut out = String::from("{");
            for (i, (k, v)) in entries.iter().take(8).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{}: {}", format_host_value(k), format_host_value(v));
            }
            if entries.len() > 8 {
                let _ = write!(out, ", ... ({} entries)", entries.len());
            }
            out.push('}');
            out
        }
        HostValue::Table(table) => {
            format!(
                "<table {} rows x {} cols>",
                table.row_count,
                table.columns.len()
            )
        }
    }
}

#[cfg(test)]
#[path = "draw_tests.rs"]
mod tests;
