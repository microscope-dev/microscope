pub mod auth;
pub mod bench;
pub mod cloud;
pub mod commands;
mod complete;
pub mod config;
pub mod format;
mod group;
pub mod help;
mod highlight;
pub mod profile;
pub mod query;
mod repl;
#[cfg(test)]
mod report_tests;
mod saved;
pub mod session;
mod stops;
pub mod symbols;
pub mod upload;
pub use crate::present::{terminal, value};

use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::ValueEnum;
use microscope_engine::{AssemblySyntax, DebuggerHandle, Error, LaunchOptions, StopReason};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::signal::unix::SignalKind;

use config::{Settings, Toggle};
use session::Session;
use terminal::{
    ColorChoice, ColorEnvironment, Look, Palette, Renderer, Role, color_enabled,
    terminal_control_enabled,
};

#[derive(Clone)]
pub struct Renderers {
    stdout_color: bool,
    stderr_color: bool,
    look: Option<std::sync::Arc<Look>>,

    pub stdout_control: bool,
}

impl Renderers {
    fn look(&self) -> &Look {
        self.look.as_deref().unwrap_or(&terminal::DEFAULT_LOOK)
    }

    pub fn stdout(&self) -> Renderer<'_> {
        Renderer::with_look(self.stdout_color, self.look())
    }

    pub fn stderr(&self) -> Renderer<'_> {
        Renderer::with_look(self.stderr_color, self.look())
    }

    pub fn detect(choice: ColorChoice, batch: bool) -> Self {
        let environment = ColorEnvironment::current();
        let stdout_is_terminal = io::stdout().is_terminal();
        let stderr_is_terminal = io::stderr().is_terminal();

        Self {
            stdout_color: color_enabled(choice, &environment, stdout_is_terminal, batch),
            stderr_color: color_enabled(choice, &environment, stderr_is_terminal, batch),
            look: None,
            stdout_control: terminal_control_enabled(&environment, stdout_is_terminal),
        }
    }

    pub fn console(color: bool, root: PathBuf) -> Self {
        let look = std::sync::Arc::new(Look {
            palette: Palette::new(
                terminal::ThemeName::Default,
                &terminal::ThemeOverrides::default(),
            ),
            paths: terminal::PathStyle::Relative,
            root: Some(root),
            unicode: true,
            hyperlinks: false,
        });

        Self {
            stdout_color: color,
            stderr_color: color,
            look: Some(look),
            stdout_control: false,
        }
    }

    pub fn configured(settings: &Settings, batch: bool) -> Self {
        let ui = &settings.config.ui;
        let detected = Self::detect(ui.color, batch);
        let stdout_is_terminal = io::stdout().is_terminal();
        let look = std::sync::Arc::new(Look {
            palette: Palette::new(ui.theme, &settings.config.theme),
            paths: ui.paths,
            root: Some(settings.root.clone()),
            unicode: match ui.unicode {
                Toggle::Always => true,
                Toggle::Never => false,
                Toggle::Auto => locale_is_utf8(),
            },
            hyperlinks: match ui.hyperlinks {
                Toggle::Always => true,
                Toggle::Never => false,
                Toggle::Auto => !batch && stdout_is_terminal && terminal_has_hyperlinks(),
            },
        });

        Self {
            stdout_color: detected.stdout_color,
            stderr_color: detected.stderr_color,
            look: Some(look),
            stdout_control: detected.stdout_control,
        }
    }
}

fn locale_is_utf8() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .is_some_and(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        })
}

fn terminal_has_hyperlinks() -> bool {
    let variable = |name| std::env::var(name).unwrap_or_default();
    let program = variable("TERM_PROGRAM");
    let term = variable("TERM");
    matches!(
        program.as_str(),
        "iTerm.app" | "WezTerm" | "vscode" | "ghostty" | "Hyper" | "rio"
    ) || ["kitty", "foot", "alacritty", "ghostty", "wezterm"]
        .iter()
        .any(|name| term.contains(name))
        || std::env::var_os("WT_SESSION").is_some()
        || std::env::var_os("KITTY_WINDOW_ID").is_some()
        || variable("VTE_VERSION")
            .parse::<u32>()
            .is_ok_and(|version| version >= 5000)
}

/// The assembly syntax `disassemble` renders.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum DisassemblySyntax {
    /// Intel syntax: destination first, `qword ptr [rbp-0x8]`.
    #[default]
    Intel,

    /// AT&T syntax as GNU tools print it: source first, `-0x8(%rbp)`.
    Att,
}

impl From<DisassemblySyntax> for AssemblySyntax {
    fn from(syntax: DisassemblySyntax) -> Self {
        match syntax {
            DisassemblySyntax::Intel => Self::Intel,
            DisassemblySyntax::Att => Self::Att,
        }
    }
}

impl From<AssemblySyntax> for DisassemblySyntax {
    fn from(syntax: AssemblySyntax) -> Self {
        match syntax {
            AssemblySyntax::Intel => Self::Intel,
            AssemblySyntax::Att => Self::Att,
        }
    }
}

enum Control {
    Continue(String),
    /// Output already rendered directly to the terminal (e.g. inline Kitty graphics);
    /// emit any trailing caption directly without invoking the pager.
    Rendered(String),
    ClearScreen,
    Quit(Option<String>),
}

#[derive(Clone, Copy)]
enum OnError {
    Abort,

    Report,
}

#[derive(Clone, Debug, Default)]
pub struct LaunchSettings {
    pub arguments: Vec<OsString>,
    pub environment: Vec<(OsString, Option<OsString>)>,
    pub working_directory: Option<PathBuf>,
}

impl LaunchSettings {
    fn options(&self) -> LaunchOptions {
        LaunchOptions {
            arguments: self.arguments.clone(),
            environment: self.environment.clone(),
            working_directory: self.working_directory.clone(),
            ..LaunchOptions::default()
        }
    }
}

/// Shared stateful debugger command session used by both the interactive
/// terminal [`Cli`] and the DAP debug console.
pub struct CommandSession {
    selected: std::sync::Mutex<Selected>,
    group: Option<group::Group>,
    pub(super) renderers: Renderers,
    pub(super) settings: Settings,
    syntax: AssemblySyntax,
    views: std::sync::Mutex<ViewSources>,
    exceptions: std::sync::Mutex<microscope_engine::ExceptionStops>,
    runtime_frames: std::sync::atomic::AtomicBool,
    highlights: std::sync::Mutex<Highlights>,
    profiling: std::sync::Mutex<Box<profile::Profiling>>,
}

/// Terminal- and REPL-only UI state owned exclusively by [`Cli`].
struct ReplUi {
    launch: LaunchSettings,
    kept: std::sync::OnceLock<std::sync::Mutex<saved::Kept>>,
    columns: std::sync::atomic::AtomicUsize,
    rows: std::sync::atomic::AtomicUsize,
    displays: std::sync::Mutex<stops::Displays>,
    changes: std::sync::Mutex<stops::Changes>,
    completion_code: std::sync::Mutex<Option<complete::Code>>,
    completion_names: std::sync::Mutex<Option<complete::Names>>,
    visual: std::sync::Mutex<commands::visual::ReplVisualState>,
    kitty_graphics_used: std::sync::Arc<std::sync::atomic::AtomicBool>,
    unfollowed_exec: std::sync::atomic::AtomicBool,
    /// Scripted commands print their outcome as JSON objects.
    json: std::sync::atomic::AtomicBool,
}

impl ReplUi {
    fn new(launch: LaunchSettings) -> Self {
        Self {
            launch,
            kept: std::sync::OnceLock::new(),
            columns: std::sync::atomic::AtomicUsize::new(0),
            rows: std::sync::atomic::AtomicUsize::new(0),
            displays: std::sync::Mutex::default(),
            changes: std::sync::Mutex::default(),
            completion_code: std::sync::Mutex::default(),
            completion_names: std::sync::Mutex::default(),
            visual: std::sync::Mutex::default(),
            kitty_graphics_used: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            unfollowed_exec: std::sync::atomic::AtomicBool::new(false),
            json: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn columns(&self) -> usize {
        match self.columns.load(std::sync::atomic::Ordering::Relaxed) {
            0 => 80,
            columns => columns,
        }
    }

    fn keeps_breakpoints(&self) -> bool {
        self.kept.get().is_some_and(|kept| {
            !kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .blocked
        })
    }

    pub(super) fn invalidate_visual_cache(&self) {
        self.visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate_views();
    }

    pub(super) fn reset_visual_session(&self) {
        self.visual
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_session();
    }
}

pub enum RunExit {
    Code(u8),
    Signal(SignalKind),
}

pub struct Cli {
    session: CommandSession,
    ui: ReplUi,
}

struct Selected {
    member: microscope_engine::MemberNumber,
    handle: DebuggerHandle,
}

type Lexed = Vec<(String, Vec<highlight::Span>)>;

type Highlights =
    std::collections::BTreeMap<PathBuf, (Option<std::time::SystemTime>, std::sync::Arc<Lexed>)>;

#[derive(Default)]
struct ViewSources {
    session: Vec<microscope_engine::view_files::ViewFile>,
    discovered: Vec<microscope_engine::view_files::ViewFile>,
}

impl CommandSession {
    pub fn new(debugger: DebuggerHandle, renderers: Renderers, settings: Settings) -> Self {
        let runtime_frames = settings.config.backtrace.runtime == config::RuntimeFrames::Show;

        Self {
            selected: std::sync::Mutex::new(Selected {
                member: 1,
                handle: debugger,
            }),
            group: None,
            renderers,
            syntax: settings.config.disassembly.syntax.into(),
            settings,
            views: std::sync::Mutex::new(ViewSources {
                session: Vec::new(),
                discovered: Vec::new(),
            }),
            exceptions: std::sync::Mutex::default(),
            runtime_frames: std::sync::atomic::AtomicBool::new(runtime_frames),
            highlights: std::sync::Mutex::default(),
            profiling: std::sync::Mutex::default(),
        }
    }

    #[must_use]
    pub fn with_group(
        mut self,
        group: microscope_engine::GroupHandle,
        source_paths: microscope_engine::SourcePathMap,
    ) -> Self {
        self.group = Some(group::Group::new(group, source_paths));
        self
    }

    /// An attached program starts with its exception stops off.
    pub fn mark_attached(&self) {
        *self
            .exceptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            microscope_engine::ExceptionStops::NONE;
    }

    pub(super) fn debugger(&self) -> DebuggerHandle {
        self.selected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handle
            .clone()
    }

    pub(super) fn group_debugger(&self) -> DebuggerHandle {
        self.group
            .as_ref()
            .map_or_else(|| self.debugger(), |group| group.handle.root())
    }

    pub(super) fn selected_member(&self) -> microscope_engine::MemberNumber {
        self.selected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .member
    }

    pub async fn load_view_sources(
        &self,
        directory: &crate::views::ViewsDir,
        paths: &[PathBuf],
    ) -> Vec<String> {
        let (session, discovered, warnings) =
            crate::views::load_into(&self.debugger(), directory, paths).await;
        {
            let mut views = self
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            views.discovered = discovered;
            views.session = session;
        }
        warnings
    }

    /// Reads the session's view files again, as they are on disk now.
    pub async fn reload_view_files(
        &self,
        directory: Option<&crate::views::ViewsDir>,
        paths: &[PathBuf],
    ) -> Vec<String> {
        match directory {
            Some(views) => self.load_view_sources(views, &[]).await,
            None => {
                self.load_view_sources(&crate::views::ViewsDir::project(&self.settings.root), paths)
                    .await
            }
        }
    }

    pub async fn debug_information_warnings(&self) -> Vec<String> {
        let program = self.debugger().module_image();
        let mut warnings = crate::present::debug_information::warnings(&program, true);
        let mut images = vec![std::sync::Arc::clone(&program)];

        if let Ok(loaded) = self.debugger().loaded_modules().await {
            for record in loaded.modules.iter() {
                if let Ok(image) = self.debugger().loaded_module_image(record.module.id).await
                    && image.id() != program.id()
                {
                    warnings.extend(crate::present::debug_information::warnings(&image, false));
                    images.push(image);
                }
            }
        }

        warnings.extend(crate::present::debug_information::unkept_images(&images));
        warnings
    }

    pub async fn live_process(&self) -> Option<microscope_engine::ProcessId> {
        self.debugger()
            .snapshot()
            .await
            .ok()?
            .inferior
            .live_process()
    }

    pub(super) fn warn(&self, message: &str) {
        eprintln!(
            "{}: {message}",
            self.renderers.stderr().paint(Role::Warning, "warning")
        );
    }

    pub(super) async fn reload_views(&self) -> Vec<String> {
        let sources = {
            let views = self
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            views
                .session
                .iter()
                .chain(&views.discovered)
                .cloned()
                .collect::<Vec<_>>()
        };

        crate::views::apply_to(&self.debugger(), &sources).await
    }
}

impl Cli {
    pub fn new(
        debugger: DebuggerHandle,
        renderers: Renderers,
        settings: Settings,
        launch: LaunchSettings,
    ) -> Self {
        Self {
            session: CommandSession::new(debugger, renderers, settings),
            ui: ReplUi::new(launch),
        }
    }

    #[must_use]
    pub fn with_group(
        mut self,
        group: microscope_engine::GroupHandle,
        source_paths: microscope_engine::SourcePathMap,
    ) -> Self {
        self.session = self.session.with_group(group, source_paths);
        self
    }

    pub(super) fn debugger(&self) -> DebuggerHandle {
        self.session.debugger()
    }

    pub async fn live_process(&self) -> Option<microscope_engine::ProcessId> {
        self.session.live_process().await
    }

    pub fn set_dimensions(&self, columns: usize, rows: usize) {
        self.ui
            .columns
            .store(columns, std::sync::atomic::Ordering::Relaxed);
        self.ui
            .rows
            .store(rows, std::sync::atomic::Ordering::Relaxed);
    }

    async fn show(&self, output: &str) -> Result<()> {
        let rows = self.ui.rows.load(std::sync::atomic::Ordering::Relaxed);
        let columns = self.columns().max(1);

        let pager = match self.session.settings.config.ui.pager.as_str() {
            "never" => None,
            "auto" => Some(
                std::env::var("PAGER")
                    .ok()
                    .filter(|pager| !pager.trim().is_empty())
                    .unwrap_or_else(|| "less -FRX".to_owned()),
            ),
            command => Some(command.to_owned()),
        };

        let tall = rows != 0
            && output
                .split('\n')
                .map(|line| {
                    terminal::plain(line)
                        .chars()
                        .count()
                        .div_ceil(columns)
                        .max(1)
                })
                .sum::<usize>()
                >= rows;

        let Some(pager) = pager.filter(|_| tall) else {
            return Ok(emit(output)?);
        };

        let text = format!("{output}\n");
        let shown = tokio::task::spawn_blocking(move || page(&pager, &text)).await?;
        if matches!(shown, Ok(true)) {
            return Ok(());
        }

        self.warn("the pager could not run; set [ui] pager, or PAGER");
        Ok(emit(output)?)
    }

    pub fn columns(&self) -> usize {
        self.ui.columns()
    }

    pub async fn load_views(&self, views_dir: &crate::views::ViewsDir, paths: &[PathBuf]) -> bool {
        let warnings = self.session.load_view_sources(views_dir, paths).await;
        for warning in &warnings {
            self.warn(&format!("views: {warning}"));
        }

        warnings.is_empty()
    }

    pub async fn run(
        &self,
        session: &Session,
        terminated: impl Future<Output = SignalKind>,
    ) -> Result<RunExit> {
        let session_batch = session.batch;

        let mut interrupts =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .context("failed to listen for Ctrl-C")?;
        let session = self.run_inputs(session);
        tokio::pin!(session, terminated);
        loop {
            tokio::select! {
                result = &mut session => {
                    result?;

                    if session_batch
                        && self.ui.unfollowed_exec.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        bail!(
                            "the inferior replaced its program with another, which microscope \
                             does not follow; launch that program itself"
                        );
                    }

                    let group = self.session.group.as_ref().map(|group| &group.handle);
                    if session_batch && group.is_some_and(microscope_engine::GroupHandle::missed_a_process)
                    {
                        bail!(
                            "a process the program started executed a program microscope \
                             cannot load; launch that program itself"
                        );
                    }

                    if session_batch
                        && group.is_some_and(microscope_engine::GroupHandle::missed_a_breakpoint_change)
                    {
                        bail!(
                            "a process the program started did not take every change to its \
                             breakpoints, so its stops may be missing"
                        );
                    }

                    if session_batch
                        && let Ok(snapshot) = self.session.group_debugger().snapshot().await
                        && let microscope_engine::InferiorState::Exited { status, .. } = snapshot.inferior
                    {
                        let code = match status {
                            microscope_engine::ExitStatus::Code(c)
                            | microscope_engine::ExitStatus::CodeWithRaw { code: c, .. } => {
                                u8::try_from(c.clamp(0, 255)).unwrap_or(1)
                            }
                            microscope_engine::ExitStatus::Terminated(info) => {
                                u8::try_from(128_u64.saturating_add(info.code).min(255))
                                    .unwrap_or(1)
                            }
                        };
                        return Ok(RunExit::Code(code));
                    }

                    return Ok(RunExit::Code(0));
                }
                Some(()) = interrupts.recv() => self.interrupt().await,
                signal = &mut terminated => return Ok(RunExit::Signal(signal)),
            }
        }
    }

    async fn interrupt(&self) {
        let paused = match &self.session.group {
            Some(group) => match self.debugger().pause().await {
                Err(Error::NotRunning | Error::AlreadyStopped) => {
                    group.handle.pause_all().await.map(|_| StopReason::Pause)
                }
                paused => paused,
            },
            None => self.debugger().pause().await,
        };
        match paused {
            Ok(_) | Err(Error::NotRunning | Error::AlreadyStopped | Error::PostMortemTarget) => {}
            Err(error) => self.report_error(&anyhow!(error).context("failed to pause inferior")),
        }
    }

    async fn run_inputs(&self, args: &Session) -> Result<()> {
        microscope_engine::timings::mark("ready");
        self.ui
            .json
            .store(args.json, std::sync::atomic::Ordering::Relaxed);
        self.announce(args)?;

        for warning in self.session.debug_information_warnings().await {
            self.warn(&warning);
        }

        let views_dir = args
            .views_dir
            .clone()
            .unwrap_or_else(|| crate::views::ViewsDir::project(&self.session.settings.root));
        self.load_views(&views_dir, &args.views).await;
        self.apply_signal_settings().await?;

        let runtime = self.session.settings.config.step.runtime.into();
        if runtime != microscope_engine::StepRuntime::Skip {
            self.debugger().set_step_runtime(runtime).await?;
        }
        if !self.session.settings.config.step.skip.is_empty() {
            let skips =
                microscope_engine::StepSkips::parse(&self.session.settings.config.step.skip)?;
            self.debugger().set_step_skips(skips).await?;
        }

        if !args.batch
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && self.debugger().core_dump().is_none()
            && self.session.settings.config.breakpoints.save
        {
            self.restore_breakpoints(&args.source_paths).await;
        }

        for command in &args.startup {
            if !self
                .run_scripted(&command.text, &command.label, OnError::Abort)
                .await?
            {
                return Ok(());
            }
        }

        for path in &args.command_files {
            let contents = fs::read_to_string(path)
                .with_context(|| format!("failed to read command file {}", path.display()))?;
            for (index, line) in contents.lines().enumerate() {
                let label = format!("{}:{}", path.display(), index + 1);
                if !self.run_scripted(line, label, OnError::Abort).await? {
                    return Ok(());
                }
            }
        }

        for (index, command) in args.commands.iter().enumerate() {
            let label = format!("--eval #{}", index + 1);
            if !self.run_scripted(command, label, OnError::Abort).await? {
                return Ok(());
            }
        }

        if !args.batch {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                let confirm = self.session.settings.config.ui.confirm_quit
                    && args.attached().is_none()
                    && self.debugger().core_dump().is_none();
                return repl::run(self, confirm).await;
            }

            return self.run_stdin(OnError::Report).await;
        }

        if args.command_files.is_empty() && args.commands.is_empty() {
            return self.run_stdin(OnError::Abort).await;
        }

        Ok(())
    }

    async fn apply_signal_settings(&self) -> Result<()> {
        let os = self.debugger().target_os();
        for (name, actions) in &self.session.settings.config.signals {
            let Some(code) = microscope_engine::signal_named_for(os, name) else {
                bail!("unknown signal '{name}' in [signals]");
            };

            let mut policy = self.debugger().signal_policy(code).await?;
            for action in actions.actions() {
                commands::apply_signal_action(&mut policy, action)?;
            }

            self.debugger().set_signal_policy(code, policy).await?;
        }

        Ok(())
    }

    fn announce(&self, args: &Session) -> Result<()> {
        let stdout = self.session.renderers.stdout();

        if let Some(core) = self.debugger().core_dump() {
            if !args.batch {
                emit(&format!(
                    "{} {} of {} (process {})\n{}",
                    stdout.paint(Role::Success, "opened core dump"),
                    stdout.paint(Role::Metadata, core.path.display()),
                    stdout.paint(Role::Name, &core.process_name),
                    core.process_id,
                    format::stop(
                        &StopReason::CoreDump {
                            exception: core.exception.clone()
                        },
                        stdout
                    )
                ))?;
            }

            for warning in format::core_module_warnings(core) {
                self.warn(&warning);
            }
        } else {
            if !args.batch {
                let action = if args.attached().is_some() {
                    "attached to"
                } else {
                    "debugging"
                };

                emit(&format!(
                    "{} {}{}",
                    stdout.paint(Role::Success, action),
                    stdout.paint(Role::Metadata, self.debugger().executable().display()),
                    args.attached()
                        .map(|pid| format!(" (process {pid})"))
                        .unwrap_or_default()
                ))?;
            }

            if args.attached().is_some() {
                self.session.mark_attached();
                self.warn(
                    "panics and exceptions do not stop an attached program; \
                     `catch` lists the stops you can turn on",
                );
            }

            if let Some(pid) = args.attached()
                && let Ok(root) = u32::try_from(pid.get())
            {
                let descendants = microscope_engine::backend::descendant_pids(root);
                let unattached = descendants.iter().filter(|&&child| child != root).count();
                if unattached > 0 {
                    let noun = if unattached == 1 {
                        "child process is"
                    } else {
                        "child processes are"
                    };
                    self.warn(&format!(
                        "{unattached} {noun} not attached (breakpoints in existing workers will not fire; attach to a worker PID directly or launch under microscope)"
                    ));
                }
            }
        }

        Ok(())
    }

    async fn run_stdin(&self, on_error: OnError) -> Result<()> {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut number = 0_u64;

        while let Some(line) = lines.next_line().await? {
            number += 1;
            if !self
                .run_scripted(&line, format!("stdin:{number}"), on_error)
                .await?
            {
                break;
            }
        }

        Ok(())
    }

    async fn run_scripted(
        &self,
        line: &str,
        label: impl Display,
        on_error: OnError,
    ) -> Result<bool> {
        if self.ui.json.load(std::sync::atomic::Ordering::Relaxed) {
            return self
                .run_scripted_json(line)
                .await
                .map_err(|error| error.context(label.to_string()));
        }

        match self.run_line(line).await {
            Ok(keep_running) => Ok(keep_running),
            Err(error) => {
                let error = error.context(label.to_string());
                match on_error {
                    OnError::Abort => Err(error),
                    OnError::Report if is_broken_pipe(&error) => Err(error),
                    OnError::Report => {
                        self.report_error(&error);
                        Ok(true)
                    }
                }
            }
        }
    }

    /// Runs one command and prints its outcome as one JSON object on a line:
    /// the command, whether it worked, and its output or its error. A
    /// failure is printed and then returned, so that the batch stops.
    async fn run_scripted_json(&self, line: &str) -> Result<bool> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return Ok(true);
        }

        let result = self.execute(line).await;
        self.save_breakpoints().await;

        let outcome = |ok: bool, key: &str, text: &str| {
            serde_json::json!({ "command": line, "ok": ok, key: terminal::plain(text) }).to_string()
        };

        match result {
            Ok(Control::Continue(output) | Control::Rendered(output)) => {
                emit(&outcome(true, "output", &output))?;
                Ok(true)
            }
            Ok(Control::ClearScreen) => {
                emit(&outcome(true, "output", ""))?;
                Ok(true)
            }
            Ok(Control::Quit(output)) => {
                emit(&outcome(true, "output", output.as_deref().unwrap_or("")))?;
                Ok(false)
            }
            Err(error) => {
                emit(&outcome(false, "error", &format!("{error:#}")))?;
                Err(error)
            }
        }
    }

    async fn run_line(&self, line: &str) -> Result<bool> {
        let result = self.run_unsaved_line(line).await;
        self.save_breakpoints().await;
        result
    }

    async fn run_unsaved_line(&self, line: &str) -> Result<bool> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return Ok(true);
        }

        match self.execute(line).await? {
            Control::Continue(output) => {
                if !output.is_empty() {
                    self.show(&output).await?;
                }

                Ok(true)
            }
            Control::Rendered(output) => {
                if !output.is_empty() {
                    emit(&output)?;
                }

                Ok(true)
            }
            Control::ClearScreen => {
                if !self.session.renderers.stdout_control {
                    bail!("cannot clear screen: stdout is not an ANSI terminal");
                }

                let mut stdout = io::stdout().lock();
                write_clear_screen(
                    &mut stdout,
                    self.ui
                        .kitty_graphics_used
                        .load(std::sync::atomic::Ordering::Relaxed),
                )?;
                Ok(true)
            }
            Control::Quit(output) => {
                if let Some(output) = output
                    && !output.is_empty()
                {
                    self.show(&output).await?;
                }
                Ok(false)
            }
        }
    }

    async fn restore_breakpoints(&self, source_paths: &microscope_engine::SourcePathMap) {
        let path = saved::path(&self.session.settings.root);
        let shown = self.session.renderers.stderr().path(&path);
        let mut kept = saved::Kept {
            path: path.clone(),
            source_paths: source_paths.clone(),
            ..saved::Kept::default()
        };

        match saved::read(&path) {
            Err(message) => {
                self.warn(&format!(
                    "cannot restore breakpoints from {shown}: {message}; none are saved until it is fixed or deleted"
                ));
                kept.blocked = true;
            }
            Ok(contents) => {
                let mut restored = 0;

                for entry in &contents.breakpoints {
                    match self.restore_breakpoint(entry, source_paths).await {
                        Ok(changed) => {
                            restored += 1;
                            if let Some(text) = &entry.line_text {
                                kept.line_texts.insert(entry.location.clone(), text.clone());
                            }

                            if changed {
                                self.warn(&format!(
                                    "{} changed since it was saved",
                                    entry.location
                                ));
                            }
                        }
                        Err(error) => {
                            self.warn(&format!(
                                "cannot restore the breakpoint at {}: {error:#}",
                                entry.location
                            ));
                            kept.unrestored.push(entry.clone());
                        }
                    }
                }

                let mut displays = 0;

                for display in &contents.displays {
                    match self.session.layout(
                        commands::Command::Print,
                        &display.format,
                        self.columns(),
                    ) {
                        Ok(_) => {
                            self.ui
                                .displays
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .add(&display.format, &display.expression);
                            displays += 1;
                        }
                        Err(error) => self.warn(&format!(
                            "cannot restore the display of {}: {error:#}",
                            display.expression
                        )),
                    }
                }

                kept.written = contents;

                let restored = [(restored, "breakpoint"), (displays, "display")]
                    .into_iter()
                    .filter(|(count, _)| *count > 0)
                    .map(|(count, noun)| format::plural(count, noun))
                    .collect::<Vec<_>>();
                if !restored.is_empty() {
                    let _ = emit(&format!(
                        "{} {}",
                        self.session
                            .renderers
                            .stdout()
                            .paint(Role::Success, "restored"),
                        restored.join(" and ")
                    ));
                }
            }
        }

        let _ = self.ui.kept.set(std::sync::Mutex::new(kept));
    }

    async fn restore_breakpoint(
        &self,
        entry: &saved::Saved,
        source_paths: &microscope_engine::SourcePathMap,
    ) -> Result<bool> {
        let spec = commands::parse_breakpoint_location(&entry.location)?
            .ok_or_else(|| anyhow!("'{}' is not a location", entry.location))?;

        let is_py = matches!(
            &spec,
            microscope_engine::BreakpointSpec::Source { path, .. }
                if path.extension().and_then(|e| e.to_str()) == Some("py")
        ) || matches!(
            &spec,
            microscope_engine::BreakpointSpec::Function(name) if name.starts_with("py:")
        );
        let options = microscope_engine::BreakpointOptions {
            hit_condition: entry.hits.as_deref().map(str::parse).transpose()?,
            condition: entry
                .condition
                .as_deref()
                .map(if is_py {
                    microscope_engine::Condition::parse_runtime
                } else {
                    microscope_engine::Condition::parse
                })
                .transpose()?,
            log_message: entry
                .log
                .as_deref()
                .map(if is_py {
                    microscope_engine::LogMessage::parse_runtime
                } else {
                    microscope_engine::LogMessage::parse
                })
                .transpose()?,
            enabled: entry.enabled,
            pending: true,
            ..microscope_engine::BreakpointOptions::default()
        };

        let breakpoint = self.debugger().add_breakpoint_with(spec, options).await?;
        let Some(text) = &entry.line_text else {
            return Ok(false);
        };

        Ok(self
            .current_line_text(&breakpoint, source_paths)
            .await
            .is_some_and(|current| current.trim() != text.trim()))
    }

    async fn current_line_text(
        &self,
        breakpoint: &microscope_engine::Breakpoint,
        source_paths: &microscope_engine::SourcePathMap,
    ) -> Option<String> {
        if !matches!(
            breakpoint.spec,
            microscope_engine::BreakpointSpec::Source { .. }
        ) {
            return None;
        }

        let placed = self.session.placed(breakpoint).await;
        let (path, line) = placed.first()?.source.clone()?;
        saved::line_text(source_paths, &path, line.get())
    }

    async fn save_breakpoints(&self) {
        let Some(kept) = self.ui.kept.get() else {
            return;
        };

        if kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .blocked
        {
            return;
        }

        let Ok(snapshot) = self.debugger().snapshot().await else {
            return;
        };

        let root = &self.session.settings.root;
        let source_paths = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source_paths
            .clone();

        let mut entries = Vec::new();

        for breakpoint in snapshot.breakpoints.iter() {
            let Some(location) = saved::location(&breakpoint.spec, root) else {
                continue;
            };

            let known = kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .line_texts
                .get(&location)
                .cloned();

            let line_text = if known.is_some() {
                known
            } else {
                let text = self.current_line_text(breakpoint, &source_paths).await;
                if let Some(text) = &text {
                    kept.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .line_texts
                        .insert(location, text.clone());
                }

                text
            };

            entries.extend(saved::saved(breakpoint, root, line_text));
        }

        let (path, error) = {
            let mut kept = kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.extend(kept.unrestored.iter().cloned());
            let contents = saved::Contents {
                breakpoints: entries,
                displays: self
                    .ui
                    .displays
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .list
                    .iter()
                    .map(|display| saved::SavedDisplay {
                        expression: display.expression.clone(),
                        format: display.format.clone(),
                    })
                    .collect(),
            };

            if contents == kept.written {
                return;
            }

            match saved::write(&kept.path, &contents) {
                Ok(()) => {
                    kept.written = contents;
                    return;
                }
                Err(error) => {
                    kept.blocked = true;
                    (kept.path.clone(), error)
                }
            }
        };

        self.warn(&format!(
            "cannot save breakpoints to {}: {error}; none are saved for the rest of the session",
            self.session.renderers.stderr().path(&path)
        ));
    }

    fn report_error(&self, error: &anyhow::Error) {
        eprintln!(
            "{}: {error:#}",
            self.session.renderers.stderr().paint(Role::Error, "error")
        );
    }

    fn warn(&self, message: &str) {
        self.session.warn(message);
    }
}

fn page(pager: &str, text: &str) -> io::Result<bool> {
    let mut child = crate::sys::command("sh")
        .args(["-c", pager])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(text.as_bytes());
    }

    Ok(wait_for_child(&mut child)?.is_none_or(|status| status.code() != Some(127)))
}

pub fn wait_for_child(
    child: &mut std::process::Child,
) -> io::Result<Option<std::process::ExitStatus>> {
    match child.wait() {
        Ok(status) => Ok(Some(status)),
        Err(error) if error.raw_os_error() == Some(nix::libc::ECHILD) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Prints a line to standard output, failing rather than panicking when
/// the reader has gone, as `head` does.
pub fn print(text: &str) -> io::Result<()> {
    emit(text)
}

/// Reports why a command failed and gives its exit code. A reader that
/// closed the pipe early is not a failure.
pub fn failed(error: &anyhow::Error) -> std::process::ExitCode {
    if is_broken_pipe(error) {
        return std::process::ExitCode::SUCCESS;
    }

    if error
        .downcast_ref::<crate::present::kitty::UnsupportedVisualError>()
        .is_some()
    {
        eprintln!("{error:#}");
        return std::process::ExitCode::from(crate::present::kitty::EXIT_UNSUPPORTED_VISUAL);
    }

    eprintln!("error: {error:#}");
    std::process::ExitCode::FAILURE
}

fn emit(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()
}

/// Clears the active terminal screen and moves the cursor to row 1, column 1.
///
/// Shared by the REPL `clear` command and `Ctrl+L` so both paths clear inline
/// Kitty graphics placements identically. Only emits the quiet Kitty delete-visible
/// sequence (`a=d,d=A,q=2`) when Kitty graphics was actually rendered in this session,
/// keeping non-Kitty terminals free of Kitty APC bytes.
fn write_clear_screen(out: &mut impl io::Write, clear_kitty_graphics: bool) -> io::Result<()> {
    if clear_kitty_graphics {
        out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
    }
    out.write_all(b"\x1b[2J\x1b[H")?;
    out.flush()
}

pub fn is_broken_pipe(error: &anyhow::Error) -> bool {
    // serde_json keeps the I/O error it met out of the chain.
    error.chain().any(|cause| {
        let kind = cause
            .downcast_ref::<io::Error>()
            .map(io::Error::kind)
            .or_else(|| {
                cause
                    .downcast_ref::<serde_json::Error>()
                    .and_then(serde_json::Error::io_error_kind)
            });
        kind == Some(io::ErrorKind::BrokenPipe)
    })
}

#[cfg(test)]
mod renderers_tests {
    use super::*;

    #[test]
    fn console_and_configured_renderers_release_look_on_drop() {
        let console = Renderers::console(true, PathBuf::from("/tmp/project"));
        let weak_console = std::sync::Arc::downgrade(console.look.as_ref().expect("console look"));
        assert!(console.stdout().is_colored());
        drop(console);
        assert!(weak_console.upgrade().is_none(), "console Look leaked");

        let settings = Settings::defaults(PathBuf::from("/tmp/project"));
        let configured = Renderers::configured(&settings, true);
        let weak_configured =
            std::sync::Arc::downgrade(configured.look.as_ref().expect("configured look"));
        drop(configured);
        assert!(
            weak_configured.upgrade().is_none(),
            "configured Look leaked"
        );
    }

    #[test]
    fn write_clear_screen_gates_kitty_delete_on_session_usage() {
        let cases: &[(bool, &[u8])] = &[
            (false, b"\x1b[2J\x1b[H"),
            (true, b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[2J\x1b[H"),
        ];
        for &(clear_kitty, expected) in cases {
            let mut buf = Vec::new();
            write_clear_screen(&mut buf, clear_kitty).expect("write clear screen");
            assert_eq!(buf, expected, "clear_kitty={clear_kitty}");
        }
    }
}
