use anyhow::{Result, anyhow, bail};

use microscope_engine::{
    DebuggerEvent, Disassembly, DisassemblyRange, ModuleId, StepKind, StopReason, VariableKind,
    VirtualAddress, WatchAccess,
};

use super::config::{PrintStyle, Radix};
use super::format;
use super::group::Start;
use super::terminal::{Renderer, Role};
use super::value;
use super::{Cli, CommandSession, Control, ReplUi};
use parse::{
    CountedId, command_line, describe_ids, frame_line, parse_frame_target, parse_memory_byte_count,
};

const DEFAULT_HEX_DUMP_BYTES: u64 = 64;

const MAX_RBREAK: usize = 200;

pub const MAX_HEX_DUMP_BYTES: u64 = 8 * 1024;

const DISASSEMBLY_CONTEXT_BEFORE: u32 = 8;
const DISASSEMBLY_CONTEXT_AFTER: u32 = 16;

pub use crate::present::command_specs::*;

impl CommandSession {
    pub(super) fn expand_alias(&self, line: &str) -> Option<String> {
        let word = line.split_whitespace().next()?;
        let expansion = self.settings.config.aliases.get(word)?;
        let rest = line.trim_start()[word.len()..].trim();
        Some(if rest.is_empty() {
            expansion.clone()
        } else {
            format!("{expansion} {rest}")
        })
    }

    async fn map_not_running<T>(&self, result: Result<T>) -> Result<T> {
        match result {
            Err(error)
                if matches!(
                    error.downcast_ref::<microscope_engine::Error>(),
                    Some(microscope_engine::Error::NotRunning)
                ) =>
            {
                if let Ok(snapshot) = self.debugger().snapshot().await
                    && let microscope_engine::InferiorState::Exited { status, .. } =
                        snapshot.inferior
                {
                    let detail = match status {
                        microscope_engine::ExitStatus::Code(code) => {
                            format!("the inferior has exited (status {code})")
                        }
                        microscope_engine::ExitStatus::CodeWithRaw { code, raw } => {
                            format!(
                                "the inferior has exited (status {code}, exit_group code {raw})"
                            )
                        }
                        microscope_engine::ExitStatus::Terminated(info) => {
                            format!(
                                "the inferior has exited (terminated by {})",
                                info.description
                            )
                        }
                    };
                    return Err(anyhow!(detail));
                }
                Err(error)
            }
            other => other,
        }
    }

    #[expect(clippy::too_many_lines, reason = "one arm per command")]
    async fn execute_shared(
        &self,
        line: &str,
        spec: &'static CommandSpec,
        format: &str,
        rest: &str,
        arguments: &[&str],
        ui: Option<&ReplUi>,
    ) -> Result<String> {
        let first = arguments.first().copied();
        let required = |index: usize| {
            arguments
                .get(index)
                .copied()
                .ok_or_else(|| spec.usage_error())
        };
        let columns = ui.map_or(80, ReplUi::columns);
        let renderer = self.renderers.stdout();
        let debugger = &self.debugger();

        Ok(match spec.command {
            Command::Break | Command::Tbreak => {
                traps::add_breakpoint(
                    self,
                    rest,
                    spec.command == Command::Tbreak,
                    spec,
                    ui.is_some_and(ReplUi::keeps_breakpoints),
                )
                .await?
            }
            Command::Rbreak => traps::rbreak(self, rest).await?,
            Command::Save => match arguments {
                ["breakpoints", file] => traps::save_breakpoint_commands(self, file).await?,
                _ => return Err(spec.usage_error()),
            },
            Command::Breakpoints => traps::list_breakpoints(self).await?,
            Command::Info => self.info(arguments, rest, spec, columns).await?,
            Command::Handle => traps::handle_signal(self, arguments).await?,
            Command::Catch => traps::catch(self, arguments, rest, spec).await?,
            Command::Delete => traps::delete(self, arguments, false, spec).await?,
            Command::Enable => traps::set_enabled(self, arguments, true, spec).await?,
            Command::Disable => traps::set_enabled(self, arguments, false, spec).await?,
            Command::Ignore => {
                let (id, count) = (required(0)?, required(1)?);
                traps::ignore(self, id, count, spec).await?
            }
            Command::Hits => {
                let (id, hits) = (required(0)?, required(1)?);
                traps::hits(self, id, hits, spec).await?
            }
            Command::Condition => {
                let condition = arguments.get(1..).unwrap_or_default();
                traps::condition(self, required(0)?, condition, spec).await?
            }
            Command::Watch => traps::watch_stores(self, arguments, spec).await?,
            Command::AccessWatch => {
                traps::watch(self, arguments, WatchAccess::ReadWrite, spec).await?
            }
            Command::ReadWatch => traps::watch(self, arguments, WatchAccess::Read, spec).await?,
            Command::Watchpoints => traps::list_watchpoints(self).await?,
            Command::Unwatch => traps::delete(self, arguments, true, spec).await?,
            Command::Print | Command::Pp => {
                let layout = self.layout(spec.command, format, columns)?;
                if first.is_some() {
                    self.print(rest, layout, renderer).await?
                } else {
                    inspect::print_locals(self, layout).await?
                }
            }
            Command::Call => {
                let output = inspect::call(self, rest).await?;
                if let Some(ui) = ui {
                    ui.invalidate_visual_cache();
                }
                output
            }
            Command::Whatis => inspect::whatis(self, rest).await?,
            Command::Ptype => inspect::ptype(self, format, rest).await?,
            Command::Globals => inspect::globals(self, first).await?,
            Command::Views => {
                let output = inspect::views(self, arguments).await?;
                if matches!(first, Some("load" | "clear"))
                    && let Some(ui) = ui
                {
                    ui.invalidate_visual_cache();
                }
                output
            }
            Command::Set => {
                let output = inspect::set(self, rest, spec).await?;
                if let Some(ui) = ui {
                    ui.invalidate_visual_cache();
                }
                output
            }
            Command::Jump => self.jump(required(0)?, spec, ui).await?,
            Command::Examine => {
                let address = parse_address(required(0)?)?;
                let byte_count = parse_memory_byte_count(arguments.get(1).copied(), spec)?;
                format::memory_read(&debugger.read_memory(address, byte_count).await?, renderer)
            }
            Command::Disassemble => {
                code::disassemble(self, first, arguments.get(1).copied()).await?
            }
            Command::Address => inspect::address(self, required(0)?).await?,
            Command::Where => code::location(self).await?,
            Command::List => {
                self.source_listing(&self.source_context().await?, true)
                    .await
            }
            Command::Context => self.context(ui).await?,
            Command::Backtrace => match arguments {
                [] => self.backtrace(None, self.shows_runtime_frames()).await?,
                ["-r"] => self.backtrace(None, true).await?,
                _ => return Err(spec.usage_error()),
            },
            Command::Frame | Command::Up | Command::Down => {
                code::frame(self, parse_frame_target(spec, first)?).await?
            }
            Command::Registers => {
                format::registers_filtered(&debugger.registers().await?, arguments, renderer)
                    .map_err(|error| anyhow!("{error}"))?
            }
            Command::Threads => format::threads(&debugger.snapshot().await?, renderer),
            Command::Thread => code::select_thread(self, required(0)?).await?,
            Command::Processes => self.processes()?,
            Command::Process => {
                let output = self.process(required(0)?).await?;
                if let Some(ui) = ui {
                    ui.reset_visual_session();
                }
                output
            }
            Command::Detach => self.detach_member(arguments, spec).await?,
            Command::Tasks => code::tasks(self, line, arguments, spec).await?,
            Command::Task => code::task(self, line, arguments, ui).await?,
            Command::Profile => self.profile(arguments).await?,
            Command::Help => self.help(first)?,
            Command::Run
            | Command::Continue
            | Command::Step
            | Command::Next
            | Command::Stepi
            | Command::Nexti
            | Command::Finish
            | Command::Advance
            | Command::Display
            | Command::Undisplay
            | Command::Edit
            | Command::Clear
            | Command::Draw
            | Command::Quit => bail!(
                "`{}` is not available in the debug console; use the debugger's controls",
                spec.name
            ),
        })
    }

    fn help(&self, command: Option<&str>) -> Result<String> {
        let renderer = self.renderers.stdout();
        Ok(match command {
            Some(name) => format::command_help(
                command_named(name).ok_or_else(|| anyhow!("unknown command '{name}'"))?,
                renderer,
            ),
            None => format::help(&self.settings.config.aliases, renderer, |_| true),
        })
    }

    async fn advance(
        &self,
        location: &str,
        spec: &CommandSpec,
        ui: Option<&ReplUi>,
    ) -> Result<String> {
        let location = parse_breakpoint_location(location)?.ok_or_else(|| spec.usage_error())?;
        self.execute_until_stop(self.debugger().advance(location), ui)
            .await
    }

    async fn jump(&self, written: &str, spec: &CommandSpec, ui: Option<&ReplUi>) -> Result<String> {
        let location = match frame_line(written)? {
            Some(line) => traps::frame_source(self, line).await?,
            None => parse_breakpoint_location(written)?.ok_or_else(|| spec.usage_error())?,
        };

        self.execute_until_stop(self.debugger().jump(location), ui)
            .await
    }

    async fn info(
        &self,
        arguments: &[&str],
        rest: &str,
        spec: &CommandSpec,
        columns: usize,
    ) -> Result<String> {
        let renderer = self.renderers.stdout();
        let debugger = &self.debugger();

        let Some(&topic) = arguments.first() else {
            return Err(spec.usage_error());
        };

        Ok(match (topic, arguments.get(1)) {
            ("breakpoints" | "break", None) => traps::list_breakpoints(self).await?,
            ("watchpoints" | "watch", None) => traps::list_watchpoints(self).await?,
            ("catchpoints" | "catch", None) => {
                format::catchpoints(&debugger.snapshot().await?.catchpoints, renderer)
            }
            ("core", None) => debugger
                .core_dump()
                .map(|core| format::core_dump(core, renderer))
                .ok_or_else(|| anyhow!("no core dump is open"))?,
            ("symbol", Some(address)) => format::address_description(
                &debugger.describe_address(parse_address(address)?).await?,
                renderer,
            ),
            ("signals" | "handle", None) => traps::list_signals(self).await?,
            ("locals", None) => {
                let layout = self.layout(Command::Print, "", columns)?;
                inspect::print_locals(self, layout).await?
            }
            ("modules" | "sharedlibrary" | "shared", None) => inspect::list_modules(self).await?,
            ("calls", None) => format::step_targets(&debugger.step_targets().await?, renderer),
            ("view", Some(_)) => {
                let text = rest.trim_start()["view".len()..].trim();
                inspect::explain_view(self, text).await?
            }
            _ => return Err(spec.usage_error()),
        })
    }

    pub async fn console(&self, line: &str) -> Result<Option<String>> {
        let line = line.trim();
        let Some((spec, _)) = line_command(line) else {
            return Ok(None);
        };

        if !in_console(spec.command) {
            bail!(
                "`{}` is not available in the debug console; use the debugger's controls",
                spec.name
            );
        }

        if spec.command == Command::Help && line.split_whitespace().nth(1).is_none() {
            return Ok(Some(format::help(
                &self.settings.config.aliases,
                self.renderers.stdout(),
                in_console,
            )));
        }

        let expanded = self.expand_alias(line);
        let line = expanded.as_deref().unwrap_or(line);
        let (spec, format, rest, arguments) = command_line(line)?;
        if !in_console(spec.command) {
            bail!(
                "`{}` is not available in the debug console; use the debugger's controls",
                spec.name
            );
        }

        let output = self
            .map_not_running(
                self.execute_shared(line, spec, format, rest, &arguments, None)
                    .await,
            )
            .await?;
        Ok(Some(output))
    }

    pub(super) async fn loaded_images(
        &self,
    ) -> Vec<std::sync::Arc<microscope_engine::ModuleImage>> {
        loaded_images(&self.debugger()).await
    }

    async fn step(&self, kind: StepKind, ui: Option<&ReplUi>) -> Result<String> {
        let mut output = self
            .execute_until_stop(self.debugger().step(kind), ui)
            .await?;

        if kind == StepKind::Out
            && let Ok(snapshot) = self.debugger().variables().await
        {
            for variable in snapshot
                .variables
                .iter()
                .filter(|variable| variable.kind == VariableKind::Returned)
            {
                output.push('\n');
                output.push_str(&value::variable_summary(variable, self.renderers.stdout()));
            }
        }

        Ok(output)
    }

    async fn step_into_call(&self, call: &str, ui: Option<&ReplUi>) -> Result<String> {
        let targets = self.debugger().step_targets().await?;

        let target = if let Some(address) = call.strip_prefix('*') {
            let address = parse_address(address)?;
            targets
                .iter()
                .find(|target| target.call == address)
                .ok_or_else(|| {
                    anyhow!("no call on this line is at {address}; `info calls` lists them")
                })?
        } else {
            targets
                .iter()
                .find(|target| {
                    target.callee.as_deref().is_some_and(|callee| {
                        callee == call || callee.rsplit("::").next() == Some(call)
                    })
                })
                .ok_or_else(|| {
                    anyhow!("no call on this line calls {call}; `info calls` lists them")
                })?
        };

        self.execute_until_stop(self.debugger().step_into(target.call), ui)
            .await
    }

    pub(super) async fn execute_until_stop(
        &self,
        execution: impl std::future::Future<Output = microscope_engine::Result<StopReason>>,
        ui: Option<&ReplUi>,
    ) -> Result<String> {
        let debugger = self.debugger();
        let mut events = debugger.subscribe();
        let started = std::time::Instant::now();
        let mut lines = RunLines::default();

        tokio::pin!(execution);

        let reason = loop {
            tokio::select! {
                biased;
                event = events.recv() => lines.record(&debugger, event, self.renderers.stdout()),
                reason = &mut execution => break reason?,
            }
        };

        self.member_execution_end(&reason, &mut lines).await?;
        let elapsed = started.elapsed();

        loop {
            match events.try_recv() {
                Ok(event) => lines.record(&debugger, Ok(event), self.renderers.stdout()),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                    lines.record(
                        &debugger,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)),
                        self.renderers.stdout(),
                    );
                }
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
        let lines = lines.finish(self.renderers.stdout()).await;
        let stop = self.stop_report(&reason, elapsed, ui).await;

        Ok(join_lines(&lines, &stop))
    }

    pub(super) fn layout(
        &self,
        command: Command,
        format: &str,
        columns: usize,
    ) -> Result<value::Layout> {
        let print = &self.settings.config.print;
        let has = |letter| format.contains(letter);
        if has('p') && has('l') {
            bail!("/p prints a value laid out and /l on one line; choose one");
        }

        if has('x') && has('d') {
            bail!("/x prints integers in hexadecimal and /d in decimal; choose one");
        }

        let width = match print.width {
            super::config::Width::Columns(columns) => usize::from(columns),
            super::config::Width::Terminal => columns,
        };

        Ok(value::Layout {
            lines: if has('l') {
                value::Lines::One
            } else if has('p') || command == Command::Pp || print.style == PrintStyle::Pretty {
                value::Lines::Pretty
            } else {
                value::Lines::Runtime
            },
            width,
            indent: usize::from(print.indent),
            hexadecimal: !has('d') && (has('x') || print.radix == Radix::Hexadecimal),
            raw: has('r'),
            max_depth: print.max_depth,
            max_elements: print.max_elements,
        })
    }

    pub(super) fn shows_runtime_frames(&self) -> bool {
        self.runtime_frames
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn deleted_temporaries(
        &self,
        hits: &[microscope_engine::BreakpointHit],
        snapshot: &microscope_engine::StateSnapshot,
    ) -> Option<String> {
        let member = self.selected_member();
        let kept = snapshot
            .breakpoints
            .iter()
            .map(|breakpoint| {
                self.group.as_ref().map_or(Some(breakpoint.id), |group| {
                    group.handle.group_breakpoint(member, breakpoint.id)
                })
            })
            .collect::<Vec<_>>();
        let deleted = hits
            .iter()
            .filter(|hit| !kept.contains(&Some(hit.breakpoint)))
            .map(|hit| CountedId::Breakpoint(hit.breakpoint))
            .collect::<Vec<_>>();

        let renderer = self.renderers.stdout();
        (!deleted.is_empty()).then(|| {
            format!(
                "{} temporary {}",
                renderer.paint(Role::Success, "deleted"),
                describe_ids(&deleted, renderer)
            )
        })
    }

    pub(super) async fn placed(
        &self,
        breakpoint: &microscope_engine::Breakpoint,
    ) -> Vec<format::Placed> {
        traps::placed(self, breakpoint).await
    }

    pub(super) async fn print(
        &self,
        text: &str,
        layout: value::Layout,
        renderer: Renderer<'_>,
    ) -> Result<String> {
        inspect::print(self, text, layout, renderer).await
    }

    pub(super) async fn render_disassembly(
        &self,
        disassembly: &Disassembly,
        marked: VirtualAddress,
    ) -> Result<String> {
        code::render_disassembly(self, disassembly, marked).await
    }

    pub(super) async fn disassemble_query(
        &self,
        range: DisassemblyRange,
    ) -> microscope_engine::Result<Disassembly> {
        code::disassemble_query(self, range).await
    }

    pub(super) async fn selected_code(&self) -> Result<(VirtualAddress, VirtualAddress)> {
        code::selected_code(self).await
    }

    pub(super) async fn describe_location(&self, with_address: bool) -> Result<String> {
        code::describe_location(self, with_address).await
    }

    pub(super) async fn describe(
        &self,
        location: &microscope_engine::ExecutionLocation,
        with_address: bool,
    ) -> Result<String> {
        code::describe(self, location, with_address).await
    }

    pub(super) async fn source_context(
        &self,
    ) -> microscope_engine::Result<microscope_engine::SourceContext> {
        code::source_context(self).await
    }

    pub(super) async fn backtrace(&self, limit: Option<usize>, raw: bool) -> Result<String> {
        code::backtrace(self, limit, raw).await
    }

    pub(super) async fn source_listing(
        &self,
        context: &microscope_engine::SourceContext,
        show_header: bool,
    ) -> String {
        code::source_listing(self, context, show_header).await
    }
}

impl Cli {
    pub(super) async fn execute(&self, line: &str) -> Result<Control> {
        self.session
            .map_not_running(self.execute_inner(line).await)
            .await
    }

    async fn execute_inner(&self, line: &str) -> Result<Control> {
        let expanded = self.session.expand_alias(line);
        let line = expanded.as_deref().unwrap_or(line);
        let (spec, format, rest, arguments) = command_line(line)?;
        let first = arguments.first().copied();
        let required = |index: usize| {
            arguments
                .get(index)
                .copied()
                .ok_or_else(|| spec.usage_error())
        };

        let output = match spec.command {
            Command::Run => {
                self.ui.reset_visual_session();
                self.run_program(Start::Launch).await?
            }
            Command::Continue => self.run_program(Start::Continue).await?,
            Command::Display if first.is_none() && format.is_empty() => self.list_displays(),
            Command::Display => self.add_display(format, rest).await?,
            Command::Undisplay => self.undisplay(&arguments, spec)?,
            Command::Stepi => {
                self.session
                    .step(StepKind::Instruction, Some(&self.ui))
                    .await?
            }
            Command::Nexti => {
                self.session
                    .step(StepKind::OverInstruction, Some(&self.ui))
                    .await?
            }
            Command::Step => match first {
                None => {
                    self.session
                        .step(StepKind::IntoSource, Some(&self.ui))
                        .await?
                }
                Some(noun) if names_a_task(noun) => {
                    self.session
                        .step(StepKind::IntoNewTask, Some(&self.ui))
                        .await?
                }
                Some(call) => self.session.step_into_call(call, Some(&self.ui)).await?,
            },
            Command::Next => {
                self.session
                    .step(StepKind::OverSource, Some(&self.ui))
                    .await?
            }
            Command::Finish => self.session.step(StepKind::Out, Some(&self.ui)).await?,
            Command::Advance => {
                self.session
                    .advance(required(0)?, spec, Some(&self.ui))
                    .await?
            }
            Command::Edit => code::edit(&self.session).await?,
            Command::Draw => return visual::draw(self, rest, spec).await,
            Command::Clear => return Ok(Control::ClearScreen),
            Command::Quit => return Ok(Control::Quit(None)),
            Command::Detach if arguments.is_empty() => {
                let output = self.session.detach_sole_process().await?;
                return Ok(Control::Quit(Some(output)));
            }
            _ => {
                self.session
                    .execute_shared(line, spec, format, rest, &arguments, Some(&self.ui))
                    .await?
            }
        };

        Ok(Control::Continue(output))
    }
}

mod code;
mod inspect;
mod parse;
mod traps;
pub(super) mod visual;

pub use parse::{executes_programs, loaded_images};
pub(super) use parse::{join_lines, parse_break, parse_display_ids};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct RunLines {
    lines: Vec<String>,
    loaded: Vec<(microscope_engine::DebuggerHandle, ModuleId)>,
}

impl RunLines {
    pub(super) fn record(
        &mut self,
        debugger: &microscope_engine::DebuggerHandle,
        event: Result<DebuggerEvent, tokio::sync::broadcast::error::RecvError>,
        renderer: Renderer<'_>,
    ) {
        let line = match event {
            Ok(DebuggerEvent::ModuleLoaded { module, .. }) => {
                self.loaded.push((debugger.clone(), module.module.id));
                return;
            }
            Ok(DebuggerEvent::SignalReceived {
                thread_id,
                exception,
                ..
            }) => format::signal_received(thread_id, &exception, renderer),
            Ok(DebuggerEvent::LogMessage { parts, .. }) => format::log_message(&parts),
            Ok(DebuggerEvent::ChildReleased {
                process_id, child, ..
            }) => format::child_released(process_id, child, renderer),
            Ok(DebuggerEvent::ProgramChanged {
                process_id: Some(process_id),
                program,
                ..
            }) => format::program_changed(process_id, &program.path, renderer),
            Ok(DebuggerEvent::ConditionFailed { owner, error, .. }) => format!(
                "{}: the condition of {} could not be evaluated: {error}",
                renderer.paint(Role::Warning, "warning"),
                renderer.paint(Role::Metadata, format::condition_owner(owner))
            ),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => format!(
                "{}: missed {missed} events, so lines about signals, logged messages, \
             conditions, and library views may be missing",
                renderer.paint(Role::Warning, "warning"),
            ),
            _ => return,
        };
        self.lines.push(line);
    }

    pub(super) fn push(&mut self, line: String) {
        self.lines.push(line);
    }

    pub(super) async fn finish(mut self, renderer: Renderer<'_>) -> String {
        let mut images = Vec::new();

        for (debugger, module) in std::mem::take(&mut self.loaded) {
            if let Ok(image) = debugger.loaded_module_image(module).await {
                self.lines.extend(
                    crate::present::debug_information::warnings(&image, false)
                        .into_iter()
                        .map(|warning| {
                            format!("{}: {warning}", renderer.paint(Role::Warning, "warning"))
                        }),
                );
                self.lines.extend(
                    microscope_engine::embedded_view_errors(&image)
                        .into_iter()
                        .map(|error| {
                            format!(
                                "{}: views: {error}",
                                renderer.paint(Role::Warning, "warning")
                            )
                        }),
                );
                images.push(image);
            }
        }

        self.lines.extend(
            crate::present::debug_information::unkept_images(&images)
                .into_iter()
                .map(|warning| format!("{}: {warning}", renderer.paint(Role::Warning, "warning"))),
        );
        self.lines.join("\n")
    }
}
