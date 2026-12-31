//! Debugger REPL `draw` command and interactive alt-screen visualizer controller
//! for the 10 built-in debugger visualizers and custom `.microscope/views/*.wasm`
//! modules.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow, bail};
use microscope_engine::{ExecutionContext, Renderer, StackFrameId, StopContext, StopId};
use microscope_visual::{
    CompiledVisualModule, Control, HostValue, Palette, Payload, RasterOptions, RasterSession,
    ResolvedScene, ThemeMode, VisualEngine, encode_value, hit_at, resolve_scene,
};

use super::super::terminal::{Renderer as TextRenderer, Role};
use super::super::{Cli, Control as ReplControl};
use super::CommandSpec;
use super::parse::expression_error;
use crate::present::kitty::{
    ControllerAction, InlineGeometry, InlineOutcome, InteractiveController, InteractiveOutcome,
    KeyEvent, MouseEvent, MouseKind, TerminalCaps, inline_tty_preflight, render_inline_to_terminal,
    run_interactive_viewer, sanitize_terminal_text,
};
use crate::present::value::draw::{
    ControlUpdateError, ControlValue, DrawCache, DrawCacheKey, DrawHistory, DrawStopKey,
    PrepareDrawError, PreparedDraw, PreparedInputs, SelectedPart, build_draw_request,
    control_current_value, control_name, parse_and_validate_control_arg, parse_control_assignment,
    prepare_draw_inputs, validate_control_update,
};

/// Default inline scrollback drawing height in logical pixels.
const DEFAULT_INLINE_HEIGHT: f64 = 300.0;

/// Maximum compiled WASM visualizers cached in `ReplVisualState`.
const MAX_COMPILED_MODULES: usize = 32;

/// Parsed arguments for the REPL `draw` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawArgs {
    pub interactive: bool,
    pub renderer: Option<String>,
    pub set: Vec<(String, String)>,
    pub expression: String,
}

/// Parses leading flags (`-i`/`--interactive`, `-r`/`--renderer`, `--set`) and
/// leaves the trailing debugger expression intact.
pub fn parse_draw_args(rest: &str, spec: &CommandSpec) -> Result<DrawArgs> {
    let mut interactive = false;
    let mut renderer: Option<String> = None;
    let mut set: Vec<(String, String)> = Vec::new();
    let mut cursor = rest.trim_start();

    while cursor.starts_with('-') {
        let (token, after) = take_flag_token(cursor)?;
        match token.as_str() {
            "--" => {
                cursor = after.trim_start();
                break;
            }
            "-i" | "--interactive" => {
                interactive = true;
                cursor = after.trim_start();
            }
            "-r" | "--renderer" => {
                let after = after.trim_start();
                if after.is_empty() {
                    bail!("`{token}` expects a renderer name");
                }
                let (name, next) = take_flag_token(after)?;
                if name.is_empty() {
                    bail!("`{token}` expects a renderer name");
                }
                renderer = Some(name);
                cursor = next.trim_start();
            }
            "--set" => {
                let after = after.trim_start();
                if after.is_empty() {
                    bail!("`--set` expects `<name>=<value>`");
                }
                let (assign, next) = take_flag_token(after)?;
                let (k, v) = parse_control_assignment(&assign).map_err(|e| anyhow!(e))?;
                set.push((k.to_owned(), v.to_owned()));
                cursor = next.trim_start();
            }
            other if other.starts_with("--renderer=") => {
                let name = other.trim_start_matches("--renderer=");
                if name.is_empty() {
                    bail!("`--renderer=` expects a renderer name");
                }
                renderer = Some(name.to_owned());
                cursor = after.trim_start();
            }
            other if other.starts_with("--set=") => {
                let assign = other.trim_start_matches("--set=");
                let (k, v) = parse_control_assignment(assign).map_err(|e| anyhow!(e))?;
                set.push((k.to_owned(), v.to_owned()));
                cursor = after.trim_start();
            }
            other => bail!("unknown `draw` option `{other}`; {}", spec.usage),
        }
    }

    let expression = cursor.trim();
    if expression.is_empty() {
        return Err(spec.usage_error());
    }

    Ok(DrawArgs {
        interactive,
        renderer,
        set,
        expression: expression.to_owned(),
    })
}

fn take_flag_token(input: &str) -> Result<(String, &str)> {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let chars = input.char_indices();

    for (idx, ch) in chars {
        if let Some(closing) = quote {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' && closing == '"' {
                escaped = true;
            } else if ch == closing {
                quote = None;
            } else {
                out.push(ch);
            }
            continue;
        }
        if ch.is_whitespace() {
            return Ok((out, input.get(idx..).unwrap_or_default()));
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            continue;
        }
        out.push(ch);
    }

    if quote.is_some() {
        bail!("unterminated quote in `draw` arguments");
    }
    Ok((out, ""))
}

/// Cached prepared inputs and guest control state for one `(stop, frame, digest, expr, renderer)`.
#[derive(Clone, Debug)]
pub struct CachedPreparedDraw {
    pub renderer: Arc<Renderer>,
    pub inputs: PreparedInputs,
    pub summary: String,
    pub controls: Vec<Control>,
    pub control_values: BTreeMap<String, ControlValue>,
}

/// REPL-scoped visualizer engine, compiled module cache, stop-keyed draw cache,
/// and `previous`-stop diff ring history owned by `ReplUi`.
#[derive(Default)]
pub struct ReplVisualState {
    engine: Option<VisualEngine>,
    compiled: BTreeMap<String, Arc<CompiledVisualModule>>,
    cache: DrawCache<CachedPreparedDraw>,
    history: DrawHistory,
    resolved_lookup: BTreeMap<(String, Option<String>), (String, Arc<str>)>,
}

impl ReplVisualState {
    /// Invalidates all cached inputs and selection paths when `.views` files
    /// are reloaded or cleared.
    pub fn invalidate_views(&mut self) {
        self.cache.invalidate_views();
        self.resolved_lookup.clear();
    }

    /// Invalidates prior stop/frame cache and selection immediately when the
    /// debugger advances stops, changes threads/tasks, or switches frames.
    pub fn sync_stop_frame(
        &mut self,
        stop_id: StopId,
        execution: ExecutionContext,
        frame_id: StackFrameId,
    ) -> bool {
        let changed = self.cache.sync_stop_frame(stop_id, execution, frame_id);
        if changed {
            self.resolved_lookup.clear();
        }
        changed
    }

    fn compile_renderer(
        &mut self,
        renderer: &Renderer,
    ) -> Result<(Arc<CompiledVisualModule>, u32), microscope_visual::Error> {
        let compiled = if let Some(existing) = self.compiled.get(renderer.digest.as_ref()) {
            Arc::clone(existing)
        } else {
            let engine = self.engine.get_or_insert_with(VisualEngine::new);
            let module = Arc::new(engine.compile(&renderer.wasm)?);
            if self.compiled.len() >= MAX_COMPILED_MODULES {
                let _ = self.compiled.pop_first();
            }
            self.compiled
                .insert(renderer.digest.to_string(), Arc::clone(&module));
            module
        };

        let which = compiled.index_of(&renderer.name).ok_or_else(|| {
            microscope_visual::Error::Module(format!(
                "visualizer module `{}` does not export `{}`",
                renderer.origin, renderer.name
            ))
        })?;
        Ok((compiled, which))
    }
}

/// Executes the REPL `draw` command while `rustyline` is parked between prompts.
#[expect(
    clippy::too_many_lines,
    reason = "coordinates cache lookup, WASM preflight, inline/interactive TTY handoff, and text fallback"
)]
pub(super) async fn draw(cli: &Cli, rest: &str, spec: &CommandSpec) -> Result<ReplControl> {
    let args = parse_draw_args(rest, spec)?;
    let debugger = cli.debugger();
    let snapshot = debugger.snapshot().await?;
    let (Some(stop_id), Some(execution)) = (snapshot.stop_id, snapshot.selected) else {
        bail!("the program is not stopped");
    };
    let frame_id = snapshot.selected_frame.unwrap_or(StackFrameId::INNERMOST);
    let context = StopContext {
        stop: stop_id,
        execution,
        frame: frame_id,
    };

    // 1. Invalidate any stale stop/frame cache and selection BEFORE any target memory read.
    {
        let mut state = cli
            .ui
            .visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.sync_stop_frame(stop_id, execution, frame_id);
    }

    // 2. Attempt a zero-target-memory-read cache hit if renderer digest is unchanged.
    let available_renderers = debugger.renderers().await?;
    let cached_hit = {
        let mut state = cli
            .ui
            .visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lookup_key = (args.expression.clone(), args.renderer.clone());
        if let Some((resolved_name, old_digest)) = state.resolved_lookup.get(&lookup_key).cloned() {
            let current_digest = available_renderers
                .iter()
                .find(|r| *r.name == *resolved_name)
                .map(|r| Arc::clone(&r.digest));
            if current_digest.as_ref() == Some(&old_digest) {
                let cache_key = DrawCacheKey {
                    stop: DrawStopKey {
                        stop_id,
                        execution,
                        frame_id,
                        module_digest: old_digest,
                    },
                    expression: args.expression.clone(),
                    renderer: resolved_name,
                };
                state
                    .cache
                    .read_if_current(&cache_key.stop, || state.cache.get(&cache_key).cloned())
                    .ok()
                    .flatten()
                    .map(|entry| (cache_key, entry))
            } else {
                // Digest changed (e.g. sidecar wasm replaced): invalidate before reading target.
                state.invalidate_views();
                None
            }
        } else {
            None
        }
    };

    // 3. On cache miss, prepare inputs using the shared DAP/REPL walker.
    let (cache_key, mut cached_entry) = if let Some(hit) = cached_hit {
        hit
    } else {
        let prepared = match prepare_draw_inputs(
            &debugger,
            context,
            &args.expression,
            args.renderer.as_deref(),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(PrepareDrawError::Expression(err)) => {
                return Err(expression_error(&args.expression, err));
            }
            Err(err) => return Err(anyhow!(err)),
        };

        let PreparedDraw {
            renderer,
            inputs,
            summary,
            ..
        } = prepared;

        let prepared_inputs = match inputs {
            Ok(inputs) => inputs,
            Err(problem) => {
                return Ok(ReplControl::Continue(format_fallback_text(
                    &args.expression,
                    &renderer.name,
                    &summary,
                    Some(&problem),
                    cli.session.renderers.stdout(),
                )));
            }
        };

        let key = DrawCacheKey {
            stop: DrawStopKey {
                stop_id,
                execution,
                frame_id,
                module_digest: Arc::clone(&renderer.digest),
            },
            expression: args.expression.clone(),
            renderer: renderer.name.to_string(),
        };
        let entry = CachedPreparedDraw {
            renderer: Arc::clone(&renderer),
            inputs: prepared_inputs,
            summary,
            controls: Vec::new(),
            control_values: BTreeMap::new(),
        };

        let mut state = cli
            .ui
            .visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cache.begin_stop(key.stop.clone());
        let _ = state.cache.insert(key.clone(), entry.clone());
        state.resolved_lookup.insert(
            (args.expression.clone(), args.renderer.clone()),
            (renderer.name.to_string(), Arc::clone(&renderer.digest)),
        );
        drop(state);
        (key, entry)
    };

    // 4. Compile the visualizer module (invalid module falls back cleanly to variable text summary).
    let (compiled, which, previous, initial_selection) = {
        let mut state = cli
            .ui
            .visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (compiled, which) = match state.compile_renderer(&cached_entry.renderer) {
            Ok(pair) => pair,
            Err(err) => {
                drop(state);
                return Ok(ReplControl::Continue(format_fallback_text(
                    &args.expression,
                    &cached_entry.renderer.name,
                    &cached_entry.summary,
                    Some(&err.to_string()),
                    cli.session.renderers.stdout(),
                )));
            }
        };
        let previous = state
            .history
            .before(&args.expression, &cached_entry.renderer.name, stop_id)
            .cloned();
        let selection = state.cache.active_selection(&cache_key).cloned();
        drop(state);
        (compiled, which, previous, selection)
    };

    // 5. Apply and strictly validate `--set key=val` overrides against the guest's declared controls.
    if !args.set.is_empty() {
        if cached_entry.controls.is_empty() {
            let probe = run_guest_draw(
                &compiled,
                which,
                &cached_entry.inputs,
                previous.as_ref(),
                640.0,
                DEFAULT_INLINE_HEIGHT,
                ThemeMode::Dark,
                &cached_entry.control_values,
                None,
            );
            match probe {
                Ok(answer) => {
                    cached_entry.controls = answer.controls;
                }
                Err(err) => {
                    return Ok(ReplControl::Continue(format_fallback_text(
                        &args.expression,
                        &cached_entry.renderer.name,
                        &cached_entry.summary,
                        Some(&err),
                        cli.session.renderers.stdout(),
                    )));
                }
            }
        }
        for (name, raw) in &args.set {
            let validated = parse_and_validate_control_arg(&cached_entry.controls, name, raw)
                .map_err(|err| anyhow!(err))?;
            cached_entry.control_values.insert(name.clone(), validated);
        }
        let mut state = cli
            .ui
            .visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = state.cache.get_mut(&cache_key) {
            slot.controls.clone_from(&cached_entry.controls);
            slot.control_values.clone_from(&cached_entry.control_values);
        }
    }

    let json_mode = cli.ui.json.load(Ordering::Relaxed);
    let tty_capable = !json_mode && inline_tty_preflight();

    // 6. Interactive alt-screen mode (`-i` / `--interactive`).
    if args.interactive && tty_capable {
        // Preflight one guest draw before entering alt-screen so WASM traps, fuel
        // exhaustion, or guest errors fall back immediately without flashing alt-screen.
        let preflight = run_guest_draw(
            &compiled,
            which,
            &cached_entry.inputs,
            previous.as_ref(),
            640.0,
            DEFAULT_INLINE_HEIGHT,
            ThemeMode::Dark,
            &cached_entry.control_values,
            initial_selection.as_ref().map(|s| s.select_path.as_str()),
        );
        let initial_controls = match preflight {
            Ok(answer) => match answer.payload {
                Payload::Drawing(_) => answer.controls,
                Payload::Error(msg) => {
                    return Ok(ReplControl::Continue(format_fallback_text(
                        &args.expression,
                        &cached_entry.renderer.name,
                        &cached_entry.summary,
                        Some(&msg),
                        cli.session.renderers.stdout(),
                    )));
                }
            },
            Err(err) => {
                return Ok(ReplControl::Continue(format_fallback_text(
                    &args.expression,
                    &cached_entry.renderer.name,
                    &cached_entry.summary,
                    Some(&err),
                    cli.session.renderers.stdout(),
                )));
            }
        };

        let mut controller = DebuggerVisualController::new(
            args.expression.clone(),
            cached_entry.renderer.name.to_string(),
            cached_entry.renderer.origin.to_string(),
            Arc::clone(&compiled),
            which,
            cached_entry.inputs.clone(),
            cached_entry.summary.clone(),
            previous.clone(),
            cached_entry.control_values.clone(),
            initial_controls,
            initial_selection,
        );

        let (outcome_res, controller) = tokio::task::spawn_blocking(move || {
            let res = run_interactive_viewer(&mut controller);
            (res, controller)
        })
        .await?;
        let outcome = outcome_res?;

        if outcome == InteractiveOutcome::Completed {
            let mut state = cli
                .ui
                .visual
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if controller.had_successful_draw {
                state.history.remember(
                    &args.expression,
                    &cached_entry.renderer.name,
                    stop_id,
                    cached_entry.inputs.as_host_value(),
                );
            }
            if let Some(slot) = state.cache.get_mut(&cache_key) {
                slot.controls.clone_from(&controller.controls);
                slot.control_values.clone_from(&controller.control_values);
            }
            if let Some(sel) = controller.selected {
                let _ = state.cache.set_selection(cache_key, sel);
            } else {
                state.cache.clear_selection();
            }
            drop(state);
            return Ok(ReplControl::Rendered(String::new()));
        }
    }

    // 7. Inline Kitty scrollback rendering (default on Kitty-capable TTY).
    if !args.interactive && tty_capable {
        let compiled_bg = Arc::clone(&compiled);
        let inputs_bg = cached_entry.inputs.clone();
        let previous_bg = previous.clone();
        let controls_bg = cached_entry.control_values.clone();

        let inline_result = tokio::task::spawn_blocking(move || {
            let mut caption_out: Option<String> = None;
            let mut controls_out: Vec<Control> = Vec::new();
            let mut guest_error: Option<String> = None;

            let outcome = render_inline_to_terminal(
                DEFAULT_INLINE_HEIGHT,
                |caps: &TerminalCaps, geom: InlineGeometry| {
                    let palette = palette_for_theme(caps.theme);
                    let request = build_draw_request(
                        &inputs_bg,
                        previous_bg.as_ref(),
                        geom.logical_width,
                        geom.logical_height,
                        caps.theme,
                        &palette,
                        &controls_bg,
                        None,
                    );
                    let encoded = encode_value(&request);
                    let answer = match compiled_bg.draw(which, &encoded, None) {
                        Ok(answer) => answer,
                        Err(err) => {
                            guest_error = Some(err.to_string());
                            return Ok(None);
                        }
                    };
                    controls_out = answer.controls;
                    match answer.payload {
                        Payload::Drawing(drawing) => {
                            caption_out.clone_from(&drawing.caption);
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
                        Payload::Error(msg) => {
                            guest_error = Some(msg);
                            Ok(None)
                        }
                    }
                },
            )?;

            Ok::<_, std::io::Error>((outcome, caption_out, controls_out, guest_error))
        })
        .await??;

        let (outcome, caption_out, controls_out, guest_error) = inline_result;
        if outcome == InlineOutcome::Rendered {
            let mut state = cli
                .ui
                .visual
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.history.remember(
                &args.expression,
                &cached_entry.renderer.name,
                stop_id,
                cached_entry.inputs.as_host_value(),
            );
            if let Some(slot) = state.cache.get_mut(&cache_key) {
                slot.controls = controls_out;
                slot.control_values = cached_entry.control_values.clone();
            }
            drop(state);
            let caption_line = format_inline_caption(
                &args.expression,
                &cached_entry.renderer.name,
                caption_out.as_deref(),
            );
            return Ok(ReplControl::Rendered(caption_line));
        }

        if let Some(err) = guest_error {
            return Ok(ReplControl::Continue(format_fallback_text(
                &args.expression,
                &cached_entry.renderer.name,
                &cached_entry.summary,
                Some(&err),
                cli.session.renderers.stdout(),
            )));
        }
    }

    // 8. Clean text summary fallback (non-TTY, unsupported terminal, `--json`, or probe refusal).
    let headless = run_guest_draw(
        &compiled,
        which,
        &cached_entry.inputs,
        previous.as_ref(),
        640.0,
        DEFAULT_INLINE_HEIGHT,
        ThemeMode::Dark,
        &cached_entry.control_values,
        None,
    );
    match headless {
        Ok(answer) => match answer.payload {
            Payload::Drawing(drawing) => {
                let mut state = cli
                    .ui
                    .visual
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.history.remember(
                    &args.expression,
                    &cached_entry.renderer.name,
                    stop_id,
                    cached_entry.inputs.as_host_value(),
                );
                if let Some(slot) = state.cache.get_mut(&cache_key) {
                    slot.controls = answer.controls;
                    slot.control_values = cached_entry.control_values;
                }
                drop(state);
                Ok(ReplControl::Continue(format_text_summary_with_caption(
                    &args.expression,
                    &cached_entry.renderer.name,
                    &cached_entry.summary,
                    drawing.caption.as_deref(),
                    cli.session.renderers.stdout(),
                )))
            }
            Payload::Error(msg) => Ok(ReplControl::Continue(format_fallback_text(
                &args.expression,
                &cached_entry.renderer.name,
                &cached_entry.summary,
                Some(&msg),
                cli.session.renderers.stdout(),
            ))),
        },
        Err(err) => Ok(ReplControl::Continue(format_fallback_text(
            &args.expression,
            &cached_entry.renderer.name,
            &cached_entry.summary,
            Some(&err),
            cli.session.renderers.stdout(),
        ))),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "forwards request parameters directly to build_draw_request and compiled.draw"
)]
fn run_guest_draw(
    compiled: &CompiledVisualModule,
    which: u32,
    inputs: &PreparedInputs,
    previous: Option<&HostValue>,
    width: f64,
    height: f64,
    theme: ThemeMode,
    controls: &BTreeMap<String, ControlValue>,
    selected: Option<&str>,
) -> std::result::Result<microscope_visual::Answer, String> {
    let palette = palette_for_theme(theme);
    let request = build_draw_request(
        inputs, previous, width, height, theme, &palette, controls, selected,
    );
    let encoded = encode_value(&request);
    compiled
        .draw(which, &encoded, None)
        .map_err(|err| err.to_string())
}

fn palette_for_theme(theme: ThemeMode) -> Palette {
    match theme {
        ThemeMode::Light => Palette::light(),
        ThemeMode::Dark => Palette::dark(),
    }
}

fn format_inline_caption(expression: &str, renderer: &str, caption: Option<&str>) -> String {
    let expr = sanitize_terminal_text(expression);
    let name = sanitize_terminal_text(renderer);
    match caption.map(sanitize_terminal_text) {
        Some(cap) if !cap.is_empty() => format!("{expr} ({name}): {cap}"),
        _ => format!("{expr} ({name})"),
    }
}

fn format_text_summary_with_caption(
    expression: &str,
    renderer: &str,
    summary: &str,
    caption: Option<&str>,
    text_renderer: TextRenderer<'_>,
) -> String {
    let header = format_inline_caption(expression, renderer, caption);
    format!(
        "{}\n{} = {}",
        text_renderer.paint(Role::Metadata, header),
        text_renderer.paint(Role::Name, expression),
        text_renderer.paint(Role::Value, summary),
    )
}

fn format_fallback_text(
    expression: &str,
    renderer: &str,
    summary: &str,
    problem: Option<&str>,
    text_renderer: TextRenderer<'_>,
) -> String {
    let base = format!(
        "{} = {}",
        text_renderer.paint(Role::Name, expression),
        text_renderer.paint(Role::Value, summary),
    );
    match problem {
        Some(reason) => format!(
            "{base}\n{}",
            text_renderer.paint(
                Role::Warning,
                format!(
                    "({renderer} unavailable: {})",
                    sanitize_terminal_text(reason)
                )
            )
        ),
        None => base,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HoveredPart {
    title: Option<String>,
    select: Option<String>,
}

#[derive(Clone, Debug)]
struct StagedFrameMeta {
    viewport: (f64, f64),
    caption: Option<String>,
    controls: Vec<Control>,
}

/// Interactive alt-screen controller for debugger value visualizers in the REPL.
///
/// Redraws strictly from cached walked [`PreparedInputs`] (never re-reading
/// target memory), supports SGR-Pixel mouse hit-testing with reverse paint
/// order precedence, and allows interactive guest [`Control`] adjustments.
pub struct DebuggerVisualController {
    expression: String,
    renderer_name: String,
    renderer_origin: String,
    compiled: Arc<CompiledVisualModule>,
    which: u32,
    inputs: PreparedInputs,
    summary: String,
    previous: Option<HostValue>,
    control_values: BTreeMap<String, ControlValue>,
    controls: Vec<Control>,
    active_control: usize,
    caption: Option<String>,
    hovered: Option<HoveredPart>,
    selected: Option<SelectedPart>,
    active_viewport: (f64, f64),
    staged_meta: BTreeMap<u64, StagedFrameMeta>,
    data_rev: u64,
    had_successful_draw: bool,
    last_error: Option<String>,
}

impl DebuggerVisualController {
    #[expect(
        clippy::too_many_arguments,
        reason = "initializes self-contained interactive controller from prepared stop snapshot"
    )]
    #[must_use]
    pub const fn new(
        expression: String,
        renderer_name: String,
        renderer_origin: String,
        compiled: Arc<CompiledVisualModule>,
        which: u32,
        inputs: PreparedInputs,
        summary: String,
        previous: Option<HostValue>,
        control_values: BTreeMap<String, ControlValue>,
        controls: Vec<Control>,
        selected: Option<SelectedPart>,
    ) -> Self {
        Self {
            expression,
            renderer_name,
            renderer_origin,
            compiled,
            which,
            inputs,
            summary,
            previous,
            control_values,
            controls,
            active_control: 0,
            caption: None,
            hovered: None,
            selected,
            active_viewport: (640.0, 320.0),
            staged_meta: BTreeMap::new(),
            data_rev: 1,
            had_successful_draw: false,
            last_error: None,
        }
    }

    /// Validates and applies a guest control update, triggering a redraw from
    /// cached inputs without reading target memory.
    pub fn apply_control_update(
        &mut self,
        name: &str,
        value: ControlValue,
    ) -> std::result::Result<ControllerAction, ControlUpdateError> {
        let validated = validate_control_update(&self.controls, name, value)?;
        self.control_values.insert(name.to_owned(), validated);
        self.data_rev = self.data_rev.saturating_add(1);
        Ok(ControllerAction::RedrawFrame)
    }

    fn adjust_active_control(&mut self, direction: i32) -> ControllerAction {
        let Some(control) = self.controls.get(self.active_control).cloned() else {
            return ControllerAction::None;
        };
        let (name, next_val) = match control {
            Control::Toggle { name, now } => {
                let current = self
                    .control_values
                    .get(&name)
                    .and_then(|v| match v {
                        ControlValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(now);
                let next = if direction == 0 {
                    !current
                } else {
                    direction > 0
                };
                (name, ControlValue::Bool(next))
            }
            Control::Choice { name, options, now } => {
                if options.is_empty() {
                    return ControllerAction::None;
                }
                let current_idx = self
                    .control_values
                    .get(&name)
                    .and_then(|v| match v {
                        ControlValue::Choice(s) => options.iter().position(|o| o == s),
                        _ => None,
                    })
                    .unwrap_or(now);
                let len = options.len();
                let next_idx = if direction < 0 {
                    (current_idx + len - 1) % len
                } else {
                    (current_idx + 1) % len
                };
                let Some(opt) = options.get(next_idx) else {
                    return ControllerAction::None;
                };
                (name, ControlValue::Choice(opt.clone()))
            }
            Control::Slider {
                name,
                least,
                most,
                now,
            } => {
                let current = self
                    .control_values
                    .get(&name)
                    .and_then(|v| match v {
                        ControlValue::Number(n) => Some(*n),
                        _ => None,
                    })
                    .unwrap_or(now);
                let step = ((most - least) / 10.0).max(f64::EPSILON);
                let next = if direction < 0 {
                    (current - step).clamp(least, most)
                } else if direction > 0 || (current + step) <= most + 1e-9 {
                    (current + step).clamp(least, most)
                } else {
                    least
                };
                (name, ControlValue::Number(next))
            }
        };

        self.apply_control_update(&name, next_val)
            .unwrap_or(ControllerAction::None)
    }

    fn map_to_scene(&self, logical_pos: (f64, f64), scene: &ResolvedScene) -> (f64, f64) {
        let (vw, vh) = self.active_viewport;
        let sx = if vw > 0.0 && scene.width > 0.0 {
            logical_pos.0 * (scene.width / vw)
        } else {
            logical_pos.0
        };
        let sy = if vh > 0.0 && scene.height > 0.0 {
            logical_pos.1 * (scene.height / vh)
        } else {
            logical_pos.1
        };
        (sx, sy)
    }

    fn active_control_badge(&self) -> Option<String> {
        let control = self.controls.get(self.active_control)?;
        let name = control_name(control);
        let value = self
            .control_values
            .get(name)
            .cloned()
            .unwrap_or_else(|| control_current_value(control));
        Some(format!(
            "[ctrl {}/{}: {}={}]",
            self.active_control + 1,
            self.controls.len(),
            sanitize_terminal_text(name),
            sanitize_terminal_text(&value.display_short())
        ))
    }
}

impl InteractiveController for DebuggerVisualController {
    fn build_scene(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> std::result::Result<Option<ResolvedScene>, microscope_visual::Error> {
        let palette = palette_for_theme(theme);
        let selected_ref = self.selected.as_ref().map(|s| s.select_path.as_str());
        let request = build_draw_request(
            &self.inputs,
            self.previous.as_ref(),
            width,
            height,
            theme,
            &palette,
            &self.control_values,
            selected_ref,
        );
        let encoded = encode_value(&request);
        let answer = match self.compiled.draw(self.which, &encoded, None) {
            Ok(answer) => answer,
            Err(err) => {
                self.last_error = Some(err.to_string());
                return Ok(None);
            }
        };

        let controls = answer.controls;
        match answer.payload {
            Payload::Drawing(drawing) => {
                let caption = drawing.caption.clone();
                let scene = resolve_scene(&drawing, &palette)?;
                self.last_error = None;
                self.had_successful_draw = true;
                self.staged_meta.insert(
                    job_id,
                    StagedFrameMeta {
                        viewport: (width, height),
                        caption,
                        controls,
                    },
                );
                while self.staged_meta.len() > 16 {
                    let _ = self.staged_meta.pop_first();
                }
                Ok(Some(scene))
            }
            Payload::Error(msg) => {
                self.controls = controls;
                self.last_error = Some(msg);
                Ok(None)
            }
        }
    }

    fn on_frame_activated(&mut self, job_id: u64) {
        if let Some(meta) = self.staged_meta.remove(&job_id) {
            self.active_viewport = meta.viewport;
            self.caption = meta.caption;
            self.controls = meta.controls;
            if self.active_control >= self.controls.len() {
                self.active_control = 0;
            }
        }
        self.staged_meta.retain(|&id, _| id > job_id);
    }

    fn data_rev(&self) -> u64 {
        self.data_rev
    }

    fn on_key(&mut self, key: KeyEvent, _scene: Option<&ResolvedScene>) -> ControllerAction {
        match key {
            KeyEvent::Char('q' | 'Q') | KeyEvent::Ctrl('c') => ControllerAction::Quit,
            KeyEvent::Ctrl('z') => ControllerAction::Suspend,
            KeyEvent::Esc => {
                if self.selected.take().is_some() {
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                } else {
                    ControllerAction::None
                }
            }
            KeyEvent::Tab => {
                if self.controls.len() > 1 {
                    self.active_control = (self.active_control + 1) % self.controls.len();
                    ControllerAction::RedrawStatus
                } else {
                    ControllerAction::None
                }
            }
            KeyEvent::Char(' ') | KeyEvent::Enter => self.adjust_active_control(0),
            KeyEvent::Char('[' | '-') | KeyEvent::Left => self.adjust_active_control(-1),
            KeyEvent::Char(']' | '+' | '=') | KeyEvent::Right => self.adjust_active_control(1),
            _ => ControllerAction::None,
        }
    }

    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        let (Some(pos), Some(sc)) = (logical_pos, scene) else {
            return ControllerAction::None;
        };
        let (sx, sy) = self.map_to_scene(pos, sc);
        match ev.kind {
            MouseKind::Move(_) => {
                let next_hover = hit_at(sc, sx, sy).map(|hit| HoveredPart {
                    title: hit.title,
                    select: hit.select,
                });
                if self.hovered != next_hover {
                    self.hovered = next_hover;
                    return ControllerAction::RedrawStatus;
                }
                ControllerAction::None
            }
            MouseKind::Press(0) => {
                let Some(hit) = hit_at(sc, sx, sy) else {
                    if self.selected.take().is_some() {
                        self.data_rev = self.data_rev.saturating_add(1);
                        return ControllerAction::RedrawFrame;
                    }
                    return ControllerAction::None;
                };
                self.hovered = Some(HoveredPart {
                    title: hit.title.clone(),
                    select: hit.select.clone(),
                });
                if let Some(select_path) = hit.select {
                    let expr_path = self
                        .inputs
                        .resolve_expression_path(&self.expression, &select_path);
                    let value_text = self
                        .inputs
                        .resolve_selected_value(&select_path)
                        .unwrap_or_else(|| "<unavailable>".to_owned());
                    self.selected = Some(SelectedPart {
                        select_path,
                        expr_path,
                        value_text,
                        title: hit.title,
                    });
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                } else if self.selected.take().is_some() {
                    // Clicking an overlapping non-selectable shape (such as a marker)
                    // takes precedence over shapes underneath and clears cell selection.
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                } else {
                    ControllerAction::RedrawStatus
                }
            }
            _ => ControllerAction::None,
        }
    }

    fn status_lines(&self) -> (String, Option<String>) {
        if let Some(err) = &self.last_error {
            let line1 = format!(
                "{} ({}) fallback: {} = {} ({})",
                sanitize_terminal_text(&self.expression),
                sanitize_terminal_text(&self.renderer_name),
                sanitize_terminal_text(&self.expression),
                sanitize_terminal_text(&self.summary),
                sanitize_terminal_text(err),
            );
            return (line1, Some("q quit".to_owned()));
        }

        let mut parts = Vec::new();
        if let Some(sel) = &self.selected {
            parts.push(format!(
                "{} == {}",
                sanitize_terminal_text(&sel.expr_path),
                sanitize_terminal_text(&sel.value_text)
            ));
        }
        if let Some(hover) = &self.hovered
            && let Some(title) = &hover.title
        {
            let clean_title = sanitize_terminal_text(title);
            let duplicate = self
                .selected
                .as_ref()
                .and_then(|s| s.title.as_deref())
                .is_some_and(|t| t == title);
            if !duplicate || self.selected.is_none() {
                parts.push(format!("hover: {clean_title}"));
            }
        }
        if parts.is_empty() {
            let head = format!(
                "{} ({}, {})",
                sanitize_terminal_text(&self.expression),
                sanitize_terminal_text(&self.renderer_name),
                sanitize_terminal_text(&self.renderer_origin),
            );
            parts.push(head);
            if let Some(cap) = &self.caption {
                parts.push(sanitize_terminal_text(cap));
            }
        } else if let Some(cap) = &self.caption
            && self.selected.is_none()
        {
            parts.push(sanitize_terminal_text(cap));
        }

        let line1 = parts.join(" | ");
        let line2 = self.active_control_badge().map_or_else(
            || "Click inspect | Esc clear | q quit".to_owned(),
            |badge| {
                format!(
                    "{badge} | Tab ctrl | Space/[/] adjust | Click inspect | Esc clear | q quit"
                )
            },
        );
        (line1, Some(line2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::present::command_specs::command_named;
    use crate::present::value::draw::DrawInputMeta;
    use microscope_visual::{ArrayKind, BUILT_IN_VISUALIZERS_WASM};

    #[test]
    fn parse_draw_args_handles_flags_set_and_expressions() {
        let spec = command_named("draw").expect("draw spec");

        let plain = parse_draw_args("m", spec).expect("plain");
        assert_eq!(
            plain,
            DrawArgs {
                interactive: false,
                renderer: None,
                set: Vec::new(),
                expression: "m".to_owned(),
            }
        );

        let full = parse_draw_args(
            "-i -r heatmap --set log=on --set \"Limit, ms=250\" m.misses",
            spec,
        )
        .expect("full");
        assert!(full.interactive);
        assert_eq!(full.renderer.as_deref(), Some("heatmap"));
        assert_eq!(
            full.set,
            vec![
                ("log".to_owned(), "on".to_owned()),
                ("Limit, ms".to_owned(), "250".to_owned()),
            ]
        );
        assert_eq!(full.expression, "m.misses");

        let sep = parse_draw_args("--renderer=line-plot -- -x + 1", spec).expect("separator");
        assert_eq!(sep.renderer.as_deref(), Some("line-plot"));
        assert_eq!(sep.expression, "-x + 1");

        assert!(parse_draw_args("", spec).is_err());
        assert!(parse_draw_args("-i", spec).is_err());
        assert!(parse_draw_args("--unknown m", spec).is_err());
        assert!(parse_draw_args("--set badflag m", spec).is_err());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises built-in heatmap scene build, controls, and validation"
    )]
    fn controller_renders_built_in_heatmap_and_updates_status_on_click() {
        let engine = VisualEngine::new();
        let compiled = Arc::new(
            engine
                .compile(BUILT_IN_VISUALIZERS_WASM)
                .expect("compile built-ins"),
        );
        let which = compiled.index_of("heatmap").expect("heatmap index");

        let row0 = HostValue::Array {
            kind: ArrayKind::F64,
            bytes: [1.0_f64, -2.0_f64, 3.0_f64]
                .into_iter()
                .flat_map(f64::to_le_bytes)
                .collect(),
        };
        let row1 = HostValue::Array {
            kind: ArrayKind::F64,
            bytes: [-4.0_f64, 5.0_f64, 6.0_f64]
                .into_iter()
                .flat_map(f64::to_le_bytes)
                .collect(),
        };
        let inputs = PreparedInputs {
            meta: vec![DrawInputMeta {
                name: "values".to_owned(),
                path: Some("misses".to_owned()),
                path_offset: None,
            }],
            record: vec![("values".to_owned(), HostValue::List(vec![row0, row1]))],
        };

        let mut ctrl = DebuggerVisualController::new(
            "m".to_owned(),
            "heatmap".to_owned(),
            "built-in".to_owned(),
            compiled,
            which,
            inputs,
            "{<2 fields>}".to_owned(),
            None,
            BTreeMap::new(),
            vec![
                Control::Toggle {
                    name: "log".to_owned(),
                    now: false,
                },
                Control::Slider {
                    name: "gain".to_owned(),
                    least: 0.0,
                    most: 10.0,
                    now: 5.0,
                },
            ],
            None,
        );

        let scene = ctrl
            .build_scene(1, 600.0, 240.0, ThemeMode::Dark)
            .expect("build scene")
            .expect("some scene");
        ctrl.on_frame_activated(1);
        let (line1, _) = ctrl.status_lines();
        assert!(
            line1.contains("2 × 3 cells"),
            "expected heatmap caption in status, got: {line1}"
        );

        // Note: heatmap does not declare guest controls, so on_frame_activated replaces
        // `ctrl.controls` with guest's Answer::controls (empty). Re-seed controls to verify
        // key cycling and strict validation.
        ctrl.controls = vec![
            Control::Toggle {
                name: "log".to_owned(),
                now: false,
            },
            Control::Slider {
                name: "gain".to_owned(),
                least: 0.0,
                most: 10.0,
                now: 5.0,
            },
        ];
        assert_eq!(
            ctrl.on_key(KeyEvent::Char(' '), Some(&scene)),
            ControllerAction::RedrawFrame
        );
        assert_eq!(
            ctrl.control_values.get("log"),
            Some(&ControlValue::Bool(true))
        );
        assert_eq!(
            ctrl.on_key(KeyEvent::Tab, Some(&scene)),
            ControllerAction::RedrawStatus
        );
        assert_eq!(ctrl.active_control, 1);
        assert_eq!(
            ctrl.on_key(KeyEvent::Char(']'), Some(&scene)),
            ControllerAction::RedrawFrame
        );
        assert_eq!(
            ctrl.control_values.get("gain"),
            Some(&ControlValue::Number(6.0))
        );
        assert!(
            ctrl.apply_control_update("gain", ControlValue::Number(99.0))
                .is_err()
        );
        assert!(
            ctrl.apply_control_update("missing", ControlValue::Bool(true))
                .is_err()
        );
    }
}
