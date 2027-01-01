//! CLI session assembly: merges CLI flags, user/project config, and launch profiles.
//!
//! Project files that can execute commands or pick launch targets are gated behind
//! an explicit trust check before their settings take effect.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use microscope_engine::{CoreDumpOptions, ProcessId, SourcePathMap};

use super::LaunchSettings;
use super::config::{
    self, Answer, AttachTarget, Files, Launch, LaunchTarget, Origin, Settings, StartupCommand,
    Trust, TrustStore,
};

use super::terminal::ColorChoice;
use super::terminal::{ColorEnvironment, Renderer, Role};
use crate::args::DebugArgs;

pub use crate::target::DebugTarget as Target;

pub struct Session {
    pub settings: Settings,
    pub target: Target,

    pub launch: LaunchSettings,

    pub startup: Vec<StartupCommand>,
    pub command_files: Vec<PathBuf>,
    pub commands: Vec<String>,
    pub batch: bool,

    /// Print each scripted command's outcome as a JSON object.
    pub json: bool,

    pub views: Vec<PathBuf>,
    pub views_dir: Option<crate::views::ViewsDir>,
    pub source_paths: SourcePathMap,

    pub debug_files: microscope_engine::DebugFileOptions,
}

impl Session {
    pub const fn attached(&self) -> Option<ProcessId> {
        match self.target {
            Target::Attach { process, .. } => Some(process),
            _ => None,
        }
    }
}

fn flagged_settings(
    mut settings: Settings,
    args: &DebugArgs,
    color: Option<ColorChoice>,
) -> Settings {
    if let Some(choice) = color {
        settings.override_color(choice, Origin::Flag("--color"));
    } else if let Some((choice, variable)) = ColorEnvironment::current().choice() {
        settings.override_color(choice, Origin::Environment(variable));
    }

    settings.override_follow(&args.follow);
    settings
}

fn initial_arguments(args: &DebugArgs) -> Vec<OsString> {
    if args.launch.is_some() {
        args.executable
            .iter()
            .map(|path| path.as_os_str().to_os_string())
            .chain(args.arguments.iter().cloned())
            .collect()
    } else {
        args.arguments.clone()
    }
}

pub fn prepare(
    args: &DebugArgs,
    color: Option<ColorChoice>,
    warnings: Renderer<'_>,
) -> Result<Session> {
    let start = std::env::current_dir().context("cannot read the working directory")?;
    let files = read_files(&start, args)?;
    let interactive = !args.batch && io::stdin().is_terminal() && io::stdout().is_terminal();
    let trusted = decide_trust(&files, args.trust_project, interactive, warnings)?;
    let settings = flagged_settings(files.settings(trusted)?, args, color);

    let mut startup = settings.startup.clone();
    let mut views = Vec::new();
    let mut launch = LaunchSettings {
        arguments: initial_arguments(args),
        environment: args
            .environment
            .iter()
            .map(|(name, value)| (name.clone(), Some(value.clone())))
            .collect(),
        working_directory: args.cwd.clone(),
    };

    let explicit = args.executable.is_some() || args.attach.is_some() || args.core.is_some();
    let after_separator = take_separator_executable(args, &settings, explicit, &mut launch);
    let chosen = match (&args.launch, explicit || after_separator.is_some()) {
        (Some(name), _) => Some(chosen_launch(&settings, &files, trusted, name)?),
        (None, true) => None,
        (None, false) => match settings.config.launch.as_slice() {
            [] => bail!(
                "nothing to debug: give a PROGRAM, --attach PID, or --core CORE, or describe the program in a launch configuration"
            ),
            [only] => Some(only),
            several => bail!(
                "the project has {} launch configurations; choose one with --launch NAME:\n{}",
                several.len(),
                several
                    .iter()
                    .map(|launch| format!("  {}", launch.name))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        },
    };

    let target = match (chosen, after_separator) {
        (Some(chosen), _) => {
            let origin = settings.origin(&format!("launch.{}", chosen.name));
            for (index, text) in chosen.startup.iter().enumerate() {
                startup.push(StartupCommand {
                    label: format!("launch '{}' startup command {}", chosen.name, index + 1),
                    origin: origin.clone(),
                    text: text.clone(),
                });
            }

            views.extend(chosen.views.iter().map(|path| settings.root.join(path)));
            launch_target(chosen, &settings.root, args, &mut launch)?
        }
        (None, Some(executable)) => Target::Program(executable),
        (None, None) => explicit_target(args)?,
    };
    let target = resolve_target_script(target, &mut launch.arguments)?;

    views.extend(args.views.iter().cloned());
    let views_dir = args
        .views_dir
        .as_deref()
        .map(crate::views::ViewsDir::open)
        .transpose()?;
    let source_paths = build_source_paths(args, &settings)?;

    let debug_info = &settings.config.debug_info;
    let debug_files = microscope_engine::DebugFileOptions {
        directories: args
            .debug_files
            .debug_directories
            .iter()
            .cloned()
            .chain(
                debug_info
                    .directories
                    .iter()
                    .map(|directory| settings.root.join(directory)),
            )
            .collect(),
        debuginfod: args.debug_files.debuginfod || debug_info.debuginfod,
        ..microscope_engine::DebugFileOptions::default()
    };

    microscope_engine::pool::configure(None, debug_info.jobs)
        .context("cannot load debug information")?;

    Ok(Session {
        debug_files,
        settings,
        target,
        launch,
        startup,
        command_files: args.command_files.clone(),
        commands: args.commands.clone(),
        batch: args.batch,
        json: args.json,
        views,
        views_dir,
        source_paths,
    })
}

pub fn read_files(start: &Path, args: &DebugArgs) -> Result<Files> {
    Files::read(start, &args.settings.user_file())
        .map(|files| files.with_overrides(&args.settings.set))
        .map_err(|error| anyhow!("{error}\n(--no-config starts without settings files)"))
}

fn build_source_paths(args: &DebugArgs, settings: &Settings) -> Result<SourcePathMap> {
    let mut source_paths = SourcePathMap::new();
    for (from, to) in &args.source_map {
        source_paths
            .push(from, to)
            .context("invalid --source-map rule")?;
    }
    for rule in &settings.config.source_map {
        source_paths
            .push(&rule.from, settings.root.join(&rule.to))
            .context("invalid [[source-map]] rule")?;
    }
    Ok(source_paths)
}

fn chosen_launch<'a>(
    settings: &'a Settings,
    files: &Files,
    trusted: bool,
    name: &str,
) -> Result<&'a Launch> {
    settings.launch(name).map_err(|message| {
        if !trusted && files.acting().is_some_and(|acting| acting.contains("launch")) {
            anyhow!(
                "the launch configurations of the project at {} are not trusted; run `microscope config trust` to trust them",
                files.root.display()
            )
        } else {
            anyhow!(message)
        }
    })
}

fn launch_target(
    chosen: &Launch,
    root: &Path,
    args: &DebugArgs,
    launch: &mut LaunchSettings,
) -> Result<Target> {
    let launched = |flag| -> Result<()> {
        bail!(
            "{flag} applies only to a launched program, and launch configuration '{}' does not launch one",
            chosen.name
        )
    };

    Ok(match chosen.target(root)? {
        LaunchTarget::Program(program) => {
            if launch.arguments.is_empty() {
                launch.arguments = chosen.args.iter().map(OsString::from).collect();
            }

            let mut environment = chosen
                .env
                .iter()
                .map(|(name, value)| (OsString::from(name), Some(OsString::from(value))))
                .collect::<Vec<_>>();
            environment.append(&mut launch.environment);
            launch.environment = environment;

            if launch.working_directory.is_none() {
                launch.working_directory = Some(
                    chosen
                        .cwd
                        .as_ref()
                        .map_or_else(|| root.to_path_buf(), |cwd| root.join(cwd)),
                );
            }

            Target::Program(program)
        }
        other => {
            if !launch.arguments.is_empty() {
                launched("an argument after --")?;
            }

            if !args.environment.is_empty() {
                launched("--env")?;
            }

            if args.cwd.is_some() {
                launched("--cwd")?;
            }

            match other {
                LaunchTarget::Attach(target, executable) => Target::Attach {
                    process: attach_process(&target)?,
                    executable,
                },
                LaunchTarget::Core(core, executable) => Target::Core(CoreDumpOptions {
                    core,
                    executable,
                    sysroot: chosen.sysroot.as_ref().map(|path| root.join(path)),
                    module_paths: chosen
                        .module_path
                        .iter()
                        .map(|path| root.join(path))
                        .collect(),
                    allow_module_mismatch: chosen.allow_module_mismatch,
                    debug_files: microscope_engine::DebugFileOptions::default(),
                }),
                LaunchTarget::Program(_) => bail!("a launched program was matched above"),
            }
        }
    })
}

fn take_separator_executable(
    args: &DebugArgs,
    settings: &Settings,
    explicit: bool,
    launch: &mut LaunchSettings,
) -> Option<PathBuf> {
    if args.launch.is_some() || explicit || !settings.config.launch.is_empty() {
        return None;
    }
    let (first, rest) = args.arguments.split_first()?;
    launch.arguments = rest.to_vec();
    Some(PathBuf::from(first))
}

fn explicit_target(args: &DebugArgs) -> Result<Target> {
    if let Some(core) = &args.core {
        return Ok(Target::Core(CoreDumpOptions {
            core: core.clone(),
            executable: args.executable.clone(),
            sysroot: args.sysroot.clone(),
            module_paths: args.module_paths.clone(),
            allow_module_mismatch: args.allow_module_mismatch,
            debug_files: microscope_engine::DebugFileOptions::default(),
        }));
    }

    if let Some(attach) = &args.attach {
        return Ok(Target::Attach {
            process: attached(attach)?,
            executable: args.executable.clone(),
        });
    }

    let Some(executable) = args.executable.clone() else {
        bail!("the command line gives no program, process, or core");
    };

    Ok(Target::Program(executable))
}

fn resolve_target_script(target: Target, arguments: &mut Vec<OsString>) -> Result<Target> {
    match target {
        Target::Program(executable) => Ok(Target::Program(resolve_python_script(
            executable, arguments,
        )?)),
        other => Ok(other),
    }
}

/// If `executable` is a `.py` script rather than a native binary, resolves the
/// Python interpreter (honoring any `#!` shebang, otherwise `python3` / `python`
/// on `PATH`) and prepends the script path to `arguments`.
pub fn resolve_python_script(
    executable: PathBuf,
    arguments: &mut Vec<OsString>,
) -> Result<PathBuf> {
    if !executable
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
    {
        return Ok(executable);
    }

    if !executable.is_file() {
        bail!("Python script '{}' was not found", executable.display());
    }

    let interpreter = shebang_python(&executable)
        .or_else(|| find_on_path("python3"))
        .or_else(|| find_on_path("python"))
        .ok_or_else(|| {
            anyhow!(
                "'{}' is a Python script, not a native executable; run `microscope debug <python> -- {}`",
                executable.display(),
                executable.display()
            )
        })?;

    arguments.insert(0, executable.into_os_string());
    Ok(interpreter)
}

fn shebang_python(script: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(script).ok()?;
    let first_line = bytes.split(|&byte| byte == b'\n').next()?;
    let line = std::str::from_utf8(first_line)
        .ok()?
        .strip_prefix("#!")?
        .trim();
    let mut parts = line.split_whitespace();
    let head = parts.next()?;
    if Path::new(head).file_name().and_then(|n| n.to_str()) == Some("env") {
        let candidate = parts.find(|part| !part.starts_with('-'))?;
        return find_on_path(candidate);
    }
    let path = PathBuf::from(head);
    path.is_file().then_some(path)
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

pub fn attached(attach: &str) -> Result<ProcessId> {
    let target = attach
        .parse()
        .map_or_else(|_| AttachTarget::Name(attach.to_owned()), AttachTarget::Pid);
    attach_process(&target)
}

fn attach_process(target: &AttachTarget) -> Result<ProcessId> {
    let name = match target {
        AttachTarget::Pid(pid) => return Ok(ProcessId::new(*pid)),
        AttachTarget::Name(name) => name,
    };

    let found = microscope_engine::processes_named(name)?;
    match found.as_slice() {
        [] => bail!("no process matches '{name}'"),
        [process] => Ok(process.process_id),
        several => {
            let width = several
                .iter()
                .map(|process| process.process_id.to_string().len())
                .max()
                .unwrap_or(0);
            let lines: Vec<String> = several
                .iter()
                .map(|process| {
                    let matched = match process.matched {
                        microscope_engine::NameMatch::Command => "command",
                        microscope_engine::NameMatch::Program => "program",
                        microscope_engine::NameMatch::Title => "title",
                        microscope_engine::NameMatch::Script => "script",
                    };
                    format!(
                        "  {:>width$}  {}  ({matched})",
                        process.process_id, process.command_line
                    )
                })
                .collect();
            bail!(
                "{} processes match '{name}'; attach to one by its id:\n{}",
                several.len(),
                lines.join("\n")
            )
        }
    }
}

fn decide_trust(
    files: &Files,
    flag: bool,
    interactive: bool,
    renderer: Renderer<'_>,
) -> Result<bool> {
    let Some(acting) = files.acting() else {
        return Ok(true);
    };

    let root = &files.root;
    let warn = |message: String| {
        eprintln!("{}: {message}", renderer.paint(Role::Warning, "warning"));
    };

    let left_out = |why: &str| {
        format!(
            "left out the startup commands, aliases, and launch configurations of the project at {}, {why}",
            root.display()
        )
    };

    match files.trust_policy() {
        Trust::Always => return Ok(true),
        Trust::Never => {
            warn(left_out("since [projects] trust is \"never\""));
            return Ok(false);
        }
        Trust::Ask => {}
    }

    if flag {
        return Ok(true);
    }

    let mut store = TrustStore::load()?;
    if store.trusts(root, &acting) {
        return Ok(true);
    }

    if !interactive {
        bail!(
            "the project at {} has startup commands, aliases, or launch configurations that have not been trusted:\n\n{}\nPass --trust-project to use them in this session, or run `microscope config trust` to trust them until they change.",
            root.display(),
            indent(&acting)
        );
    }

    let answer = config::ask_trust(root, &acting, &mut io::stdin().lock(), &mut io::stderr())
        .context("cannot ask whether to trust the project")?;

    match answer {
        Answer::Yes => {
            if let Err(error) = store.trust(root, &acting) {
                warn(format!(
                    "trusted the project for this session only: {error}"
                ));
            }

            Ok(true)
        }
        Answer::Once => Ok(true),
        Answer::No => {
            warn(left_out("since they were not trusted"));
            Ok(false)
        }
    }
}

fn indent(text: &str) -> String {
    text.lines().fold(String::new(), |mut indented, line| {
        indented.push_str("    ");
        indented.push_str(line);
        indented.push('\n');
        indented
    })
}
