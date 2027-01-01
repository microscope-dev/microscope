use std::ffi::OsString;
use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::cli::config::UserFile;
use crate::cli::terminal::ColorChoice;
use crate::{cli, dap};

const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  the command failed
  2  the command line was wrong
  3  a query found nothing, or no agent is running
  128+N  the debugged program died from signal N

Use `microscope help COMMAND` for a command, and `microscope help --json` for
every command and option as JSON.";

/// The tools by the job they do, in the order `microscope --help` lists them.
pub const GROUPS: &[(&str, &[&str])] = &[
    (
        "Observe & Debug",
        &["run", "record", "bench", "debug", "web", "dap"],
    ),
    (
        "Query",
        &["dashboard", "logs", "traces", "metrics", "profile", "sql"],
    ),
    ("Cloud", &["auth", "upload", "agent"]),
    ("Setup", &["visualizer", "config", "help"]),
];

#[derive(Parser)]
#[command(
    name = "microscope",
    version = microscope_engine::VERSION_WITH_BUILD,
    about = "Debug, profile, and query the telemetry of Linux and macOS programs",
    after_help = EXIT_CODES,
    subcommand_value_name = "COMMAND",
    disable_help_subcommand = true
)]
pub struct Args {
    /// Color the output: auto, always, or never.
    #[arg(
        long,
        value_enum,
        global = true,
        value_name = "WHEN",
        hide_possible_values = true
    )]
    pub color: Option<ColorChoice>,

    #[command(subcommand)]
    pub tool: Tool,
}

#[derive(Subcommand)]
pub enum Tool {
    /// Run a program and capture its logs, metrics, traces, and profile.
    Run(crate::telemetry_cli::run_local::RunArgs),

    /// Record where a program spends its time, from outside it.
    Record(Box<cli::profile::RecordArgs>),

    /// Compare two or more builds with paired unprofiled timings and optional profile diffs.
    Bench(Box<cli::bench::BenchArgs>),

    /// Debug a program, a running process, or a core dump.
    Debug(Box<DebugArgs>),

    /// Open the web UI for a local run or recorded `.usprof` captures.
    Web(crate::web::WebArgs),

    /// Serve the Debug Adapter Protocol to an editor.
    #[command(version = microscope_engine::VERSION_WITH_BUILD)]
    Dap(dap::DapArgs),

    /// Open or list telemetry dashboards from production, local runs, or JSON files.
    #[command(visible_alias = "dashboards")]
    Dashboard(crate::telemetry_cli::commands::DashboardArgs),

    /// Query or follow logs and events.
    Logs(crate::telemetry_cli::commands::LogsArgs),

    /// Find slow or failing spans, or show one whole trace.
    Traces(crate::telemetry_cli::commands::TracesArgs),

    /// List metric series, or show one metric's values and rates.
    Metrics(crate::telemetry_cli::commands::MetricsArgs),

    /// Inspect a recorded profile, symbolize one, or query fleet profiles.
    Profile(Box<cli::profile::ProfileArgs>),

    /// Run a Microscope SQL query, or inspect the SQL schema.
    Sql(crate::telemetry_cli::commands::SqlArgs),

    /// Sign in to a Microscope server, sign out, or show the account.
    Auth(cli::auth::AuthArgs),

    /// Upload profiles or debug symbols to a Microscope server.
    Upload(cli::upload::UploadArgs),

    /// Run the agent that registers this host with a Microscope server.
    Agent(microscope_cloud_wire::AgentArgs),

    /// Scaffold, build, and watch WebAssembly visualizers.
    Visualizer(crate::visualizer::VisualizerArgs),

    /// Show, check, and create settings files, and trust projects.
    Config(ConfigArgs),

    /// Show a command's help, or every command and option as JSON.
    Help(HelpArgs),
}

impl Tool {
    /// Whether the command was told to leave the image cache alone.
    pub const fn no_cache(&self) -> bool {
        match self {
            Self::Debug(debug) => debug.cache.no_cache,
            Self::Dap(dap) => dap.cache.no_cache,
            Self::Web(web) => web.cache.no_cache,
            Self::Record(record) => record.cache.no_cache,
            Self::Bench(bench) => bench.cache.no_cache,
            Self::Profile(profile) => match &profile.command {
                Some(cli::profile::ProfileCommand::Symbolize(sym)) => sym.cache.no_cache,
                _ => profile.report.cache.no_cache,
            },
            _ => false,
        }
    }
}

const DEBUG_EXAMPLES: &str = "\
Examples:
  microscope debug ./server -- --port 8080
  microscope debug --web ./server -- --port 8080
  microscope debug --web --attach 1234
  microscope debug --attach 1234
  microscope debug --core core.1234
  microscope debug --batch -e 'break main' -e run -e backtrace ./server
  microscope debug --batch --json -e run -e 'print config' ./server
  microscope debug views check ./server";

#[derive(Subcommand)]
pub enum DebugCommand {
    /// Check and explain how views present program types.
    Views(ViewsArgs),
}

/// Debugs a program, a running process, or a core dump, from a prompt, a
/// list of commands, or the browser UI (`--web`).
#[derive(clap::Args)]
#[command(after_help = DEBUG_EXAMPLES, args_conflicts_with_subcommands = true)]
#[expect(clippy::struct_excessive_bools, reason = "each is a flag")]
pub struct DebugArgs {
    #[command(subcommand)]
    pub subcommand: Option<DebugCommand>,

    /// Native program to launch.
    ///
    /// With --attach or --core, the program is normally discovered but
    /// can be supplied when automatic discovery is unavailable.
    #[arg(value_name = "PROGRAM", help_heading = "Target")]
    pub executable: Option<PathBuf>,

    /// Attach to a running process, by its id or by its name, which must
    /// name exactly one process.
    #[arg(
        short = 'p',
        long,
        value_name = "PID|NAME",
        conflicts_with = "core",
        help_heading = "Target"
    )]
    pub attach: Option<String>,

    /// Inspect a core dump.
    ///
    /// The program recorded in the dump is used by default.
    #[arg(long, value_name = "CORE", help_heading = "Target")]
    pub core: Option<PathBuf>,

    /// Start the project's launch configuration NAME, from its
    /// .microscope/config.toml. A project with one starts it by default.
    #[arg(
        short = 'l',
        long,
        value_name = "NAME",
        conflicts_with_all = ["attach", "core"],
        help_heading = "Target"
    )]
    pub launch: Option<String>,

    /// Which processes the program starts are debugged too, over [follow]:
    /// `auto`, `all`, or `none`, or a program to debug by file name, as
    /// `node` or 'py*'. May be repeated.
    #[arg(
        long = "follow",
        value_name = "MODE|PROGRAM",
        conflicts_with = "core",
        hide_short_help = true,
        help_heading = "Target"
    )]
    pub follow: Vec<String>,

    /// Run one debugger command. May be repeated.
    #[arg(
        short = 'e',
        long = "eval",
        value_name = "COMMAND",
        help_heading = "Commands"
    )]
    pub commands: Vec<String>,

    /// Run the debugger commands in FILE, one per line. May be repeated.
    #[arg(
        short = 's',
        long = "script",
        value_name = "FILE",
        help_heading = "Commands"
    )]
    pub command_files: Vec<PathBuf>,

    /// Run the commands and exit, without a prompt. Stops at the first
    /// command that fails.
    #[arg(long, help_heading = "Commands")]
    pub batch: bool,

    /// With --batch, print each command as one line of JSON: its text,
    /// whether it worked, and what it printed.
    #[arg(long, requires = "batch", help_heading = "Commands")]
    pub json: bool,

    #[command(flatten)]
    pub settings: SettingsArgs,

    /// Use the project's startup commands, aliases, and launch
    /// configurations in this session without being asked.
    #[arg(long, hide_short_help = true, help_heading = "Settings")]
    pub trust_project: bool,

    /// Look up the core dump's recorded module paths inside DIR, a copy of the
    /// files of the machine that wrote it, instead of on this machine.
    #[arg(
        long,
        value_name = "DIR",
        requires = "core",
        hide_short_help = true,
        help_heading = "Core dump files"
    )]
    pub sysroot: Option<PathBuf>,

    /// Search DIR for core dump modules missing from their recorded paths or
    /// not matching the dump, by file name and then by build-id. May be repeated.
    #[arg(
        long = "module-path",
        value_name = "DIR",
        requires = "core",
        hide_short_help = true,
        help_heading = "Core dump files"
    )]
    pub module_paths: Vec<PathBuf>,

    /// Use module files that cannot be proven to match the core dump.
    #[arg(
        long,
        requires = "core",
        hide_short_help = true,
        help_heading = "Core dump files"
    )]
    pub allow_module_mismatch: bool,

    /// Read source files recorded under FROM from TO instead, such as for a
    /// program built elsewhere. May be repeated; earlier rules are tried first.
    #[arg(
        long,
        value_name = "FROM=TO",
        value_parser = parse_source_map,
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub source_map: Vec<(PathBuf, PathBuf)>,

    #[command(flatten)]
    pub debug_files: DebugFileArgs,

    #[command(flatten)]
    pub cache: CacheArgs,

    /// Present values with the views in FILE, ahead of the project's, the
    /// user's, the program's own, and the built-in ones. May be repeated;
    /// later files come first.
    #[arg(
        long = "views",
        value_name = "FILE",
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub views: Vec<PathBuf>,

    /// Load views and renderers from DIR instead of .microscope/views.
    #[arg(
        long = "views-dir",
        value_name = "DIR",
        conflicts_with = "views",
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub views_dir: Option<PathBuf>,

    /// With --web, stop at the launched program's first instruction.
    #[arg(
        long,
        requires = "web",
        conflicts_with_all = ["attach", "core"],
        hide_short_help = true,
        help_heading = "Web UI"
    )]
    pub stop_at_entry: bool,

    #[command(flatten)]
    pub web: crate::web::WebOptArgs,

    /// Run the launched program in DIR instead of the current directory.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = ["attach", "core"],
        hide_short_help = true,
        help_heading = "Launch environment"
    )]
    pub cwd: Option<PathBuf>,

    /// Set NAME to VALUE in the launched program's environment. May be repeated.
    #[arg(
        long = "env",
        value_name = "NAME=VALUE",
        value_parser = parse_environment_variable,
        conflicts_with_all = ["attach", "core"],
        hide_short_help = true,
        help_heading = "Launch environment"
    )]
    pub environment: Vec<(OsString, OsString)>,

    /// Arguments passed to the launched program. Accepted with or without
    /// `--`; pass `--` when a program argument begins with `-` or when
    /// overriding a launch configuration's arguments.
    #[arg(
        value_name = "ARGS",
        conflicts_with_all = ["attach", "core"],
        help_heading = "Launch environment"
    )]
    pub arguments: Vec<OsString>,
}

/// Which settings files a command reads, and what the command line sets
/// over them. Shared by every command that reads settings.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct SettingsArgs {
    /// Read FILE instead of the user's settings file.
    #[arg(
        long,
        value_name = "FILE",
        global = true,
        hide_short_help = true,
        help_heading = "Settings"
    )]
    pub config: Option<PathBuf>,

    /// Read no settings files, neither the user's nor the project's.
    #[arg(
        long,
        global = true,
        conflicts_with = "config",
        hide_short_help = true,
        help_heading = "Settings"
    )]
    pub no_config: bool,

    /// Set a setting for this run, over the settings files, as
    /// `--set disassembly.syntax=att`. May be repeated. `microscope config
    /// show` lists the settings in effect.
    #[arg(
        long = "set",
        value_name = "KEY=VALUE",
        global = true,
        value_parser = cli::config::parse_override,
        help_heading = "Settings"
    )]
    pub set: Vec<cli::config::Override>,
}

impl SettingsArgs {
    pub fn user_file(&self) -> UserFile {
        UserFile::choose(self.no_config, self.config.as_deref())
    }
}

/// Where separate debug files come from. Shared by every command that
/// finds them.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct DebugFileArgs {
    /// Search DIR for the separate debug files of modules stripped of their
    /// debug information, before the system's directories. May be repeated.
    #[arg(
        long = "debug-dir",
        value_name = "DIR",
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub debug_directories: Vec<PathBuf>,

    /// Download debug files no directory holds from the debuginfod servers
    /// `DEBUGINFOD_URLS` lists, sending them the modules' build ids.
    #[arg(long, hide_short_help = true, help_heading = "Debug information")]
    pub debuginfod: bool,
}

/// The image cache switch. Shared by every command that reads debug
/// information.
#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub struct CacheArgs {
    /// Read debug information afresh, neither reading nor writing the image
    /// cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.
    #[arg(
        long,
        global = true,
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub no_cache: bool,
}

pub fn parse_environment_variable(text: &str) -> std::result::Result<(OsString, OsString), String> {
    let Some((name, value)) = text.split_once('=') else {
        return Err(format!("expected NAME=VALUE, found '{text}'"));
    };
    if name.is_empty() {
        return Err("environment variable name before '=' must not be empty".to_owned());
    }
    if name.contains('\0') || value.contains('\0') {
        return Err("environment variable must not contain NUL bytes".to_owned());
    }
    Ok((name.into(), value.into()))
}

fn parse_source_map(text: &str) -> std::result::Result<(PathBuf, PathBuf), String> {
    match text.split_once('=') {
        Some((from, to)) if !from.is_empty() && !to.is_empty() => Ok((from.into(), to.into())),
        _ => Err(format!("expected FROM=TO, found '{text}'")),
    }
}

const VIEWS_EXAMPLES: &str = "\
Examples:
  microscope debug views check ./server
  microscope debug views explain ./server 'std::vector<int>'
  microscope debug views replay tree.runs";

/// Checks which views present a program's types, from its debug
/// information alone.
#[derive(clap::Args)]
#[command(after_help = VIEWS_EXAMPLES)]
pub struct ViewsArgs {
    #[command(flatten)]
    pub cache: CacheArgs,

    #[command(subcommand)]
    pub command: ViewsCommand,
}

#[derive(clap::Subcommand)]
pub enum ViewsCommand {
    /// Report which view presents each of the program's types that a view's
    /// pattern names, and the loaded views that present no type. Fails
    /// when a view file, or a view loaded for the session or carried by
    /// the program, cannot be used.
    #[command(after_help = "Example:\n  microscope debug views check ./server --views team.views")]
    Check {
        /// The program whose types to check.
        program: PathBuf,

        /// Also present values with the views in FILE. May be repeated.
        #[arg(long = "views", value_name = "FILE")]
        views: Vec<PathBuf>,
    },

    /// Explain which view presents a type of the program, and why each
    /// view tried before it did not bind.
    #[command(
        after_help = "Example:\n  microscope debug views explain ./server 'std::vector<int>'"
    )]
    Explain {
        /// The program that defines the type.
        program: PathBuf,

        /// The type, as an expression names one: `intvec`, `std::vector<int>`.
        #[arg(value_name = "TYPE")]
        name: String,

        /// Also present values with the views in FILE. May be repeated.
        #[arg(long = "views", value_name = "FILE")]
        views: Vec<PathBuf>,
    },

    /// Replay the kernel runs that the debugger's `views record` wrote, with
    /// no program. Fails unless every run does again what it did.
    #[command(
        after_help = "Example:\n  microscope debug views replay tree.runs --kernel preorder.wasm"
    )]
    Replay {
        /// The recorded runs.
        recording: PathBuf,

        /// Replay with the kernel module in FILE, rather than the built-in
        /// kernel each run names.
        #[arg(long = "kernel", value_name = "FILE")]
        kernel: Option<PathBuf>,
    },
}

const CONFIG_EXAMPLES: &str = "\
Examples:
  microscope config show
  microscope config show --set disassembly.syntax=att
  microscope config init
  microscope config trust";

/// Shows, checks, and creates settings files, and trusts projects.
#[derive(clap::Args)]
#[command(after_help = CONFIG_EXAMPLES)]
pub struct ConfigArgs {
    #[command(flatten)]
    pub settings: SettingsArgs,

    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(clap::Subcommand)]
pub enum ConfigCommand {
    /// Print the project root and the settings and state files a session
    /// in this directory reads, and which exist.
    Path,

    /// Print every setting in effect and where it comes from.
    #[command(after_help = "Example:\n  microscope config show --json")]
    Show {
        /// Print the settings as JSON, each with its value and origin.
        #[arg(long)]
        json: bool,
    },

    /// Check every settings file, failing at the first error, as for a
    /// project's CI.
    Check,

    /// Write the user's settings file with every setting at its default,
    /// commented out. Refuses to overwrite one.
    Init,

    /// Trust the project's startup commands, aliases, and launch
    /// configurations until they change.
    Trust,

    /// Forget that the project is trusted.
    Untrust,

    /// List the trusted projects.
    Trusted,
}

const HELP_EXAMPLES: &str = "\
Examples:
  microscope help record
  microscope help auth login
  microscope help --json --depth 1
  microscope help --json
  microscope help record --json";

/// Shows a command's help, or the command line as data.
#[derive(clap::Args)]
#[command(after_help = HELP_EXAMPLES)]
pub struct HelpArgs {
    /// The command to describe, as `record` or `auth login`; every
    /// command when none is given.
    #[arg(value_name = "COMMAND")]
    pub command: Vec<String>,

    /// Print the command, its options, and its subcommands as JSON.
    #[arg(long)]
    pub json: bool,

    /// Limit JSON nesting depth (for example `--depth 1` prints a compact
    /// command index without nested option trees). Requires `--json`.
    #[arg(long, value_name = "N", requires = "json")]
    pub depth: Option<usize>,
}

pub fn command(color: clap::ColorChoice) -> clap::Command {
    let command = cli::help::configure(Args::command(), color);
    let template = cli::help::root_template(&command, GROUPS);
    command.help_template(template)
}

pub fn parse_args() -> std::result::Result<Args, std::process::ExitCode> {
    let mut arguments = std::env::args_os().collect::<Vec<_>>();
    if arguments.len() == 1 {
        arguments.push("-h".into());
    }

    let color = cli::help::color_choice(&arguments);

    let mut command = command(color);
    let matches = match command.try_get_matches_from_mut(&arguments) {
        Ok(matches) => matches,
        Err(error) => {
            use clap::error::ErrorKind;

            let hint = matches!(
                error.kind(),
                ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand
            )
            .then(|| unknown_tool_hint(&arguments))
            .flatten();

            match (error.kind(), hint) {
                // Our hint knows the old and foreign names, so it stands in
                // for clap's guess by spelling.
                (ErrorKind::InvalidSubcommand, Some((word, hint))) => {
                    let message = format!("unrecognized subcommand '{word}'\n\n  {hint}");
                    let _ = command.error(ErrorKind::InvalidSubcommand, message).print();
                }
                (_, hint) => {
                    let _ = error.print();
                    if let Some((_, hint)) = hint {
                        eprintln!("{hint}");
                    }
                }
            }

            return Err(std::process::ExitCode::from(
                u8::try_from(error.exit_code()).unwrap_or(2),
            ));
        }
    };
    let mut parsed = match Args::from_arg_matches(&matches) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = error.print();
            return Err(std::process::ExitCode::from(
                u8::try_from(error.exit_code()).unwrap_or(2),
            ));
        }
    };
    fix_debug_separator_executable(&arguments, &mut parsed);
    Ok(parsed)
}

/// When `microscope debug ... -- <ARGS>...` supplies `--` before any positional
/// `PROGRAM`, clap assigns the first item after `--` to `executable`. Move it
/// back into `arguments` so `session::prepare` can treat it as launch-config
/// argument overrides when a project launch configuration is active (and still
/// promote it to `executable` via `take_separator_executable` when none is).
fn fix_debug_separator_executable(raw: &[OsString], parsed: &mut Args) {
    let Tool::Debug(debug) = &mut parsed.tool else {
        return;
    };
    if debug.attach.is_some() || debug.core.is_some() {
        return;
    }
    let Some(sep) = raw.iter().position(|arg| arg == "--") else {
        return;
    };
    let after_sep = raw.len().saturating_sub(sep + 1);
    if debug.executable.is_some()
        && debug.arguments.len() + 1 == after_sep
        && let Some(first) = debug.executable.take()
    {
        debug.arguments.insert(0, first.into_os_string());
    }
}

const REPORT_ALIASES: &[&str] = &[
    "hotspots",
    "hotspot",
    "top",
    "diff",
    "compare",
    "disasm",
    "disassemble",
    "annotate",
    "flame",
    "flamegraph",
    "stats",
    "summary",
    "inspect",
    "view",
    "show",
    "read",
    "analyze",
    "analyse",
];

const RECORD_ALIASES: &[&str] = &["prof", "capture", "sample", "rec", "perf"];

/// What a word that names a command elsewhere is called here.
pub const RENAMED: &[(&str, &str)] = &[
    ("login", "auth login"),
    ("logout", "auth logout"),
    ("whoami", "auth status"),
    ("trace", "traces"),
    ("events", "logs --event any"),
    ("report", "profile"),
    ("profiles", "profile"),
    ("symbolize", "profile symbolize"),
    ("schema", "sql schema"),
    ("views", "debug views"),
    ("query", "profile"),
    ("symbols", "upload"),
    ("attach", "debug --attach"),
    ("core", "debug --core"),
    ("gdb", "debug"),
    ("lldb", "debug"),
    ("exec", "run"),
    ("strace", "record --syscalls calls --print-syscalls"),
];

fn is_profile_path(arg: &str) -> bool {
    std::path::Path::new(arg)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usprof"))
}

fn subcommand_names() -> Vec<String> {
    Args::command()
        .get_subcommands()
        .map(|sub| sub.get_name().to_owned())
        .collect()
}

fn quote_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\' | '$'))
    {
        format!("'{}'", arg.replace('\'', "'\\''"))
    } else {
        arg.to_owned()
    }
}

/// Whether `flag` is an option of `debug` and not one of the root's.
fn is_debug_option(flag: &str) -> bool {
    let root = Args::command();
    let Some(debug) = root.find_subcommand("debug") else {
        return false;
    };

    let name = flag.split('=').next().unwrap_or(flag);
    let named = |command: &clap::Command| {
        command.get_arguments().any(|argument| {
            argument
                .get_long()
                .is_some_and(|long| name.strip_prefix("--") == Some(long))
                || argument.get_short().is_some_and(|short| {
                    name.strip_prefix('-')
                        .is_some_and(|rest| rest.chars().eq([short]))
                })
        })
    };

    named(debug) && !named(&root) && !matches!(name, "-h" | "--help" | "-V" | "--version")
}

fn suggest_tool(word: &str, has_profile: bool, tools: &[String]) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    if let Some((_, renamed)) = RENAMED.iter().find(|(old, _)| *old == lower) {
        Some((*renamed).to_owned())
    } else if REPORT_ALIASES.contains(&lower.as_str()) || has_profile {
        Some("profile".to_owned())
    } else if RECORD_ALIASES.contains(&lower.as_str()) {
        Some("record".to_owned())
    } else {
        microscope_engine::suggest::nearest(&lower, tools.iter().map(String::as_str))
            .into_iter()
            .next()
            .map(str::to_owned)
    }
}

fn format_suggested_tail(suggested: &str, args: &[String]) -> String {
    let has_base_flag = args
        .iter()
        .any(|arg| arg == "--base" || arg.starts_with("--base="));
    let profile_count = args.iter().filter(|arg| is_profile_path(arg)).count();
    let insert_base = suggested == "profile" && !has_base_flag && profile_count >= 2;

    let mut inserted = false;
    let mut parts = Vec::with_capacity(args.len() + usize::from(insert_base));
    for arg in args {
        if insert_base && !inserted && is_profile_path(arg) {
            parts.push("--base".to_owned());
            inserted = true;
        }
        parts.push(quote_arg(arg));
    }
    parts.join(" ")
}

/// Suggests the command a mistyped command line most likely meant: a
/// program or a profile given with no command, a command's old or foreign
/// name, or a typo.
fn unknown_tool_hint(arguments: &[OsString]) -> Option<(String, String)> {
    let rest: Vec<String> = arguments
        .iter()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let first = rest.iter().find(|arg| !arg.starts_with('-'))?;
    let position = rest.iter().position(|arg| arg == first)?;
    let tail = rest.get(position + 1..).unwrap_or_default();

    // A command line that opens with one of the debugger's options is the
    // debugger's, from when it was the root command.
    if rest.first().is_some_and(|flag| is_debug_option(flag)) {
        let line = rest.iter().map(|arg| quote_arg(arg)).collect::<Vec<_>>();
        return Some((
            rest.first().cloned().unwrap_or_default(),
            format!("tip: did you mean 'microscope debug {}'?", line.join(" ")),
        ));
    }

    let tools = subcommand_names();
    if tools.iter().any(|tool| tool == first) {
        return None;
    }

    let whole = |command: &str, tail: &[String]| {
        let tail = format_suggested_tail(command, tail);
        let space = if tail.is_empty() { "" } else { " " };
        format!("tip: did you mean 'microscope {command}{space}{tail}'?")
    };

    let hinted = |hint: String| Some((first.clone(), hint));

    if is_profile_path(first) {
        return hinted(whole("profile", rest.get(position..).unwrap_or_default()));
    }

    if std::path::Path::new(first).exists() || first.contains('/') {
        let mut command = vec![first.clone()];
        if !tail.is_empty() {
            command.push("--".to_owned());
            command.extend(tail.iter().filter(|arg| *arg != "--").cloned());
        }
        return hinted(whole("debug", &command));
    }

    let has_profile = tail.iter().any(|arg| is_profile_path(arg));
    let suggested = suggest_tool(first, has_profile, &tools)?;

    // `symbols upload` is `upload`: the old subcommand is not said twice.
    let repeated = tail
        .first()
        .is_some_and(|next| suggested.split(' ').next_back() == Some(next.as_str()));
    let tail = if repeated {
        tail.get(1..).unwrap_or_default()
    } else {
        tail
    };

    hinted(whole(&suggested, tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn hint(args: &[&str]) -> String {
        unknown_tool_hint(&os(args))
            .map(|(_, hint)| hint)
            .unwrap_or_default()
    }

    #[test]
    fn unknown_words_suggest_the_command_meant() {
        assert_eq!(
            hint(&["microscope", "hotspots", "foo.usprof"]),
            "tip: did you mean 'microscope profile foo.usprof'?"
        );
        assert_eq!(
            hint(&["microscope", "report", "foo.usprof"]),
            "tip: did you mean 'microscope profile foo.usprof'?"
        );
        assert_eq!(
            hint(&["microscope", "foo.usprof", "--tree"]),
            "tip: did you mean 'microscope profile foo.usprof --tree'?"
        );
        assert_eq!(
            hint(&["microscope", "capture", "--", "./app"]),
            "tip: did you mean 'microscope record -- ./app'?"
        );
        assert_eq!(
            hint(&["microscope", "hotspots", "my file.usprof"]),
            "tip: did you mean 'microscope profile 'my file.usprof''?"
        );
        assert_eq!(
            hint(&["microscope", "diff", "before.usprof", "after.usprof"]),
            "tip: did you mean 'microscope profile --base before.usprof after.usprof'?"
        );
        assert_eq!(
            hint(&[
                "microscope",
                "compare",
                "before.usprof",
                "after.usprof",
                "--limit",
                "10"
            ]),
            "tip: did you mean 'microscope profile --base before.usprof after.usprof --limit 10'?"
        );
    }

    #[test]
    fn a_program_given_with_no_command_suggests_debug() {
        assert_eq!(
            hint(&["microscope", "./app"]),
            "tip: did you mean 'microscope debug ./app'?"
        );
        assert_eq!(
            hint(&["microscope", "./app", "--", "--port", "80"]),
            "tip: did you mean 'microscope debug ./app -- --port 80'?"
        );
        assert_eq!(
            hint(&["microscope", "--batch", "./app"]),
            "tip: did you mean 'microscope debug --batch ./app'?"
        );
        assert_eq!(
            hint(&["microscope", "--batch", "-e", "run", "./app"]),
            "tip: did you mean 'microscope debug --batch -e run ./app'?"
        );
        assert_eq!(
            hint(&["microscope", "-p", "1234"]),
            "tip: did you mean 'microscope debug -p 1234'?"
        );
    }

    #[test]
    fn renamed_commands_suggest_their_new_names() {
        assert_eq!(
            hint(&["microscope", "whoami"]),
            "tip: did you mean 'microscope auth status'?"
        );
        assert_eq!(
            hint(&["microscope", "trace", "4bf92f3577b34da6a3ce929d0e0e4736"]),
            "tip: did you mean 'microscope traces 4bf92f3577b34da6a3ce929d0e0e4736'?"
        );
        assert_eq!(
            hint(&["microscope", "query", "flame"]),
            "tip: did you mean 'microscope profile flame'?"
        );
        assert_eq!(
            hint(&["microscope", "profiles", "flame"]),
            "tip: did you mean 'microscope profile flame'?"
        );
        assert_eq!(
            hint(&["microscope", "symbolize", "out.usprof"]),
            "tip: did you mean 'microscope profile symbolize out.usprof'?"
        );
        assert_eq!(
            hint(&["microscope", "schema", "logs"]),
            "tip: did you mean 'microscope sql schema logs'?"
        );
        assert_eq!(
            hint(&["microscope", "views", "check", "./server"]),
            "tip: did you mean 'microscope debug views check ./server'?"
        );
        assert_eq!(
            hint(&["microscope", "symbols", "upload", "./server"]),
            "tip: did you mean 'microscope upload ./server'?"
        );
    }

    #[test]
    fn a_real_command_with_a_bad_flag_gets_no_hint() {
        assert_eq!(hint(&["microscope", "profile", "--bad-flag"]), "");
        assert_eq!(hint(&["microscope", "--bogus"]), "");
    }

    #[test]
    fn every_command_is_listed_in_exactly_one_group() {
        let mut grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        grouped.sort_unstable();

        let mut tools = subcommand_names();
        tools.sort_unstable();

        assert_eq!(grouped, tools);
    }

    #[test]
    fn the_command_line_is_well_formed() {
        Args::command().debug_assert();
    }

    #[test]
    fn global_options_are_accepted_before_and_after_a_command() {
        for line in [
            &["microscope", "--color", "never", "profile", "out.usprof"][..],
            &["microscope", "profile", "--color", "never", "out.usprof"],
            &["microscope", "profile", "out.usprof", "--color=never"],
        ] {
            let parsed = Args::try_parse_from(line).expect("parses");
            assert_eq!(parsed.color, Some(ColorChoice::Never));
            assert!(matches!(parsed.tool, Tool::Profile(_)));
        }
    }

    #[test]
    fn a_program_named_like_a_command_is_still_a_program() {
        let parsed = Args::try_parse_from(["microscope", "debug", "--attach", "1234", "record"])
            .expect("parses");
        let Tool::Debug(debug) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(debug.attach.as_deref(), Some("1234"));
        assert_eq!(debug.executable, Some(PathBuf::from("record")));
    }

    #[test]
    fn symmetric_web_and_unified_subcommands_parse() {
        // run --web --host 0.0.0.0 --cwd /tmp --env A=1 -- node server.mjs
        let parsed = Args::try_parse_from([
            "microscope",
            "run",
            "--web",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--no-open",
            "--cwd",
            "/tmp",
            "--env",
            "A=1",
            "--",
            "node",
            "server.mjs",
        ])
        .expect("run --web parses");
        let Tool::Run(run) = parsed.tool else {
            panic!("expected run");
        };
        assert!(run.web.web);
        assert_eq!(run.web.port, Some(8080));
        assert!(run.web.no_open);
        assert_eq!(run.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(run.environment, vec![("A".into(), "1".into())]);
        assert_eq!(run.command, os(&["node", "server.mjs"]));

        // run list --json
        let parsed =
            Args::try_parse_from(["microscope", "run", "list", "--json"]).expect("run list parses");
        assert!(matches!(
            parsed.tool,
            Tool::Run(r) if matches!(r.subcommand, Some(crate::telemetry_cli::run_local::RunSubcommand::List(ref l)) if l.json)
        ));

        // record --web --cwd /tmp -- ./app
        let parsed = Args::try_parse_from([
            "microscope",
            "record",
            "--web",
            "--no-open",
            "--cwd",
            "/tmp",
            "--",
            "./app",
        ])
        .expect("record --web parses");
        let Tool::Record(rec) = parsed.tool else {
            panic!("expected record");
        };
        assert!(rec.web.web);
        assert!(rec.web.no_open);

        // debug --web --stop-at-entry ./app
        let parsed = Args::try_parse_from([
            "microscope",
            "debug",
            "--web",
            "--no-open",
            "--stop-at-entry",
            "./app",
        ])
        .expect("debug --web parses");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert!(dbg.web.web);
        assert!(dbg.stop_at_entry);
        assert_eq!(dbg.executable, Some(PathBuf::from("./app")));

        // debug views check ./app
        let parsed = Args::try_parse_from(["microscope", "debug", "views", "check", "./app"])
            .expect("debug views check parses");
        assert!(matches!(
            parsed.tool,
            Tool::Debug(d) if matches!(d.subcommand, Some(DebugCommand::Views(_)))
        ));

        // web (no args), web --run (no value -> latest), web --base a.usprof b.usprof
        for line in [
            &["microscope", "web"][..],
            &["microscope", "web", "--run"],
            &["microscope", "web", "--run", "my-run", "--host", "0.0.0.0"],
            &["microscope", "web", "--base", "a.usprof", "b.usprof"],
        ] {
            let parsed = Args::try_parse_from(line).expect("web parses");
            assert!(matches!(parsed.tool, Tool::Web(_)), "{line:?}");
        }

        // profile (latest run), profile --run, profile out.usprof, profile symbolize, profile flame
        for line in [
            &["microscope", "profile"][..],
            &["microscope", "profile", "--run"],
            &["microscope", "profile", "out.usprof", "--tree"],
            &["microscope", "profile", "symbolize", "out.usprof"],
            &["microscope", "profile", "flame", "--project", "checkout"],
            &["microscope", "profile", "dimensions"],
        ] {
            let parsed = Args::try_parse_from(line).expect("profile parses");
            assert!(matches!(parsed.tool, Tool::Profile(_)), "{line:?}");
        }

        // sql "SELECT 1" and sql schema logs
        let parsed = Args::try_parse_from(["microscope", "sql", "SELECT 1"]).expect("sql parses");
        assert!(
            matches!(parsed.tool, Tool::Sql(s) if s.subcommand.is_none() && s.query.as_deref() == Some("SELECT 1"))
        );
        let parsed = Args::try_parse_from(["microscope", "sql", "schema", "logs"])
            .expect("sql schema parses");
        assert!(matches!(
            parsed.tool,
            Tool::Sql(s) if matches!(s.subcommand, Some(crate::telemetry_cli::commands::SqlCommand::Schema(_)))
        ));
    }

    #[test]
    fn debug_accepts_program_arguments_with_or_without_double_dash() {
        let parsed = Args::try_parse_from(["microscope", "debug", "python", "app.py", "arg1"])
            .expect("debug without -- parses");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.executable, Some(PathBuf::from("python")));
        assert_eq!(dbg.arguments, os(&["app.py", "arg1"]));

        let parsed = Args::try_parse_from(["microscope", "debug", "python", "--", "app.py", "-v"])
            .expect("debug with -- after program parses");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.executable, Some(PathBuf::from("python")));
        assert_eq!(dbg.arguments, os(&["app.py", "-v"]));

        let parsed = Args::try_parse_from(["microscope", "debug", "--", "python", "app.py", "-v"])
            .expect("debug with -- before program parses");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.executable, Some(PathBuf::from("python")));
        assert_eq!(dbg.arguments, os(&["app.py", "-v"]));

        let parsed = Args::try_parse_from([
            "microscope",
            "debug",
            "--batch",
            "./basic",
            "-e",
            "run",
            "-e",
            "bt",
        ])
        .expect("flags after program still parse");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.executable, Some(PathBuf::from("./basic")));
        assert_eq!(dbg.commands, vec!["run", "bt"]);
        assert!(dbg.arguments.is_empty());
    }

    #[test]
    fn debug_keeps_arguments_after_double_dash_out_of_executable_for_launch_configs() {
        let raw = os(&[
            "microscope",
            "debug",
            "--launch",
            "demo",
            "--",
            "one",
            "two",
        ]);
        let mut parsed = Args::try_parse_from(&raw).expect("parses");
        fix_debug_separator_executable(&raw, &mut parsed);
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.launch.as_deref(), Some("demo"));
        assert_eq!(dbg.executable, None);
        assert_eq!(dbg.arguments, os(&["one", "two"]));

        let raw = os(&["microscope", "debug", "python", "--", "app.py", "-v"]);
        let mut parsed = Args::try_parse_from(&raw).expect("parses");
        fix_debug_separator_executable(&raw, &mut parsed);
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.executable, Some(PathBuf::from("python")));
        assert_eq!(dbg.arguments, os(&["app.py", "-v"]));
    }

    #[test]
    fn debug_accepts_views_dir_without_web_and_conflicts_with_views() {
        let parsed = Args::try_parse_from([
            "microscope",
            "debug",
            "--views-dir",
            "/tmp/custom-views",
            "./life",
        ])
        .expect("--views-dir should parse without --web");
        let Tool::Debug(dbg) = parsed.tool else {
            panic!("expected debug");
        };
        assert_eq!(dbg.views_dir, Some(PathBuf::from("/tmp/custom-views")));
        assert!(!dbg.web.web);
        assert_eq!(dbg.executable, Some(PathBuf::from("./life")));

        assert!(
            Args::try_parse_from([
                "microscope",
                "debug",
                "--views-dir",
                "/tmp/custom-views",
                "--views",
                "/tmp/life.views",
                "./life",
            ])
            .is_err(),
            "--views-dir must still conflict with --views"
        );
    }
}
