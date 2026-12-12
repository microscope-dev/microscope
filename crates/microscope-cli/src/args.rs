use std::ffi::OsString;
use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::cli::DisassemblySyntax;
use crate::cli::terminal::ColorChoice;
use crate::{cli, dap};

const COMMON_FORMS: &str = "\
Common forms:
  microscope record -o out.usprof -- PROGRAM [ARGS...]
  microscope report out.usprof
  microscope EXECUTABLE [-- ARGS...]
  microscope --attach PID|NAME [EXECUTABLE]
  microscope --core CORE [EXECUTABLE]
  microscope --launch NAME              a launch configuration of the project

Use `microscope --help` for every option, and `microscope config` for settings.";

#[derive(Parser)]
#[expect(clippy::struct_excessive_bools, reason = "each is a flag")]
#[command(
    version,
    about = "Debug Linux x86-64 programs, processes, and core dumps",
    after_help = COMMON_FORMS,
    subcommand_help_heading = "Tools",
    subcommand_value_name = "TOOL",
    subcommand_negates_reqs = true,
    args_conflicts_with_subcommands = true
)]
pub struct Args {
    /// Native executable to launch.
    ///
    /// With --attach or --core, the executable is normally discovered but
    /// can be supplied when automatic discovery is unavailable.
    #[arg(value_name = "EXECUTABLE", help_heading = "Target")]
    pub executable: Option<PathBuf>,

    /// Attach to a running process, by its id or by its name, which must
    /// name exactly one process.
    ///
    /// The executable is discovered through /proc by default.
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
    /// The executable recorded in the dump is used by default.
    #[arg(long, value_name = "CORE", help_heading = "Target")]
    pub core: Option<PathBuf>,

    /// Which processes the program starts are debugged too, over [follow]:
    /// `auto`, `all`, or `none`, or a program to debug by file name, as
    /// `node` or 'py*'. May be repeated.
    #[arg(
        long = "follow",
        value_name = "MODE|PROGRAM",
        conflicts_with = "core",
        help_heading = "Target"
    )]
    pub follow: Vec<String>,

    /// Start the project's launch configuration NAME, from its
    /// .microscope/config.toml. A project with one starts it by default.
    #[arg(
        short = 'l',
        long,
        value_name = "NAME",
        conflicts_with_all = ["executable", "attach", "core"],
        help_heading = "Target"
    )]
    pub launch: Option<String>,

    /// Execute commands from a file. May be repeated.
    #[arg(
        short = 'c',
        long = "command",
        value_name = "FILE",
        help_heading = "Startup"
    )]
    pub command_files: Vec<PathBuf>,

    /// Execute one command. May be repeated.
    #[arg(
        short = 'e',
        long = "eval",
        value_name = "COMMAND",
        help_heading = "Startup"
    )]
    pub commands: Vec<String>,

    /// Execute commands without starting the interactive REPL.
    #[arg(long, help_heading = "Startup")]
    pub batch: bool,

    /// Read FILE instead of the user's settings file.
    #[arg(
        long,
        value_name = "FILE",
        hide_short_help = true,
        help_heading = "Settings"
    )]
    pub config: Option<PathBuf>,

    /// Read no settings files, neither the user's nor the project's.
    #[arg(
        long,
        conflicts_with = "config",
        hide_short_help = true,
        help_heading = "Settings"
    )]
    pub no_config: bool,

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
        num_args = 2,
        value_names = ["FROM", "TO"],
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub source_map: Vec<PathBuf>,

    /// Search DIR for the separate debug files of modules stripped of their
    /// debug information, before the system's directories. May be repeated.
    #[arg(
        long = "debug-directory",
        value_name = "DIR",
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub debug_directories: Vec<PathBuf>,

    /// Download debug files no directory holds from the debuginfod servers
    /// `DEBUGINFOD_URLS` lists.
    #[arg(long, hide_short_help = true, help_heading = "Debug information")]
    pub debuginfod: bool,

    /// Read debug information afresh, neither reading nor writing the image
    /// cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.
    #[arg(
        long,
        global = true,
        hide_short_help = true,
        help_heading = "Debug information"
    )]
    pub no_cache: bool,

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

    /// Arguments passed to the launched program.
    #[arg(
        last = true,
        value_name = "ARGS",
        conflicts_with_all = ["attach", "core"],
        hide_short_help = true,
        help_heading = "Launch environment"
    )]
    pub arguments: Vec<OsString>,

    /// Control colored terminal output, over [ui] color.
    #[arg(long, value_enum, hide_short_help = true, help_heading = "Display")]
    pub color: Option<ColorChoice>,

    /// The assembly syntax `disassemble` renders, over [disassembly] syntax.
    #[arg(long, value_enum, hide_short_help = true, help_heading = "Display")]
    pub disassembly_syntax: Option<DisassemblySyntax>,

    /// Write where the session's time and memory went to FILE: JSON with a
    /// summary, totals per phase, and Chrome trace events, which
    /// ui.perfetto.dev opens.
    #[arg(
        long,
        value_name = "FILE",
        hide_short_help = true,
        help_heading = "Diagnostics"
    )]
    pub timings: Option<PathBuf>,

    #[command(subcommand)]
    pub tool: Option<Tool>,
}

#[derive(Subcommand)]
pub enum Tool {
    /// Serve the Debug Adapter Protocol to an editor.
    #[command(version)]
    Dap(dap::DapArgs),

    /// Check and explain how views present program types.
    Views(ViewsArgs),

    /// Show, check, and create settings files, and trust projects.
    Config(ConfigArgs),

    /// Record where a program spends its time, from outside it.
    Record(Box<cli::profile::RecordArgs>),

    /// Summarize a recorded profile.
    Report(cli::profile::ReportArgs),

    /// Give a profile recorded with `--symbols later` its source lines.
    Symbolize(cli::profile::SymbolizeArgs),

    /// Upload debug symbols to a Microscope server.
    Symbols(cli::symbols::SymbolsArgs),

    /// Upload a recorded capture (.usprof) and get a shareable session link.
    Upload(cli::upload::UploadArgs),

    /// Query recorded fleet profiling data from a Microscope server.
    Query(cli::query::QueryArgs),

    /// Sign in to a Microscope server for debuginfod and uploads.
    Login(cli::auth::LoginArgs),

    /// Sign out and remove stored Microscope credentials.
    Logout(cli::auth::LogoutArgs),

    /// Show the currently signed-in Microscope account.
    Whoami,

    /// Register this host with a Microscope server.
    Agent(microscope_agent::AgentArgs),

    /// Open the web UI to debug a program, explore captures or query a local run.
    Web(crate::web::WebArgs),

    /// Run a program (or collect from this host) with automatic OTLP, `StatsD`, Prometheus, and log capture.
    Run(crate::telemetry_cli::run_local::RunArgs),

    /// Run a Microscope SQL query against a local run or remote server.
    Sql(crate::telemetry_cli::commands::SqlArgs),

    /// Query or follow structured logs.
    Logs(crate::telemetry_cli::commands::LogsArgs),

    /// Query slow or failing trace spans.
    Traces(crate::telemetry_cli::commands::TracesArgs),

    /// Show a full distributed trace: span tree, logs, and correlated profile samples.
    Trace(crate::telemetry_cli::commands::TraceArgs),

    /// List metric series or inspect metric values and rates.
    Metrics(crate::telemetry_cli::commands::MetricsArgs),

    /// Query system, kernel, process-lifecycle, and Kubernetes events.
    Events(crate::telemetry_cli::commands::EventsArgs),

    /// Print Microscope SQL tables, columns, functions, catalog examples, and live attributes.
    Schema(crate::telemetry_cli::commands::SchemaArgs),
}

pub fn parse_environment_variable(text: &str) -> std::result::Result<(OsString, OsString), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err(format!("expected NAME=VALUE, found '{text}'")),
    }
}

/// Checks which views present a program's types, from its debug
/// information alone.
#[derive(clap::Args)]
pub struct ViewsArgs {
    #[command(subcommand)]
    pub command: ViewsCommand,
}

#[derive(clap::Subcommand)]
pub enum ViewsCommand {
    /// Report which view presents each of the program's types that a view's
    /// pattern names, and the loaded views that present no type. Fails
    /// when a view file, or a view loaded for the session or carried by
    /// the program, cannot be used.
    Check {
        /// The program whose types to check.
        program: PathBuf,

        /// Also present values with the views in FILE. May be repeated.
        #[arg(long = "views", value_name = "FILE")]
        views: Vec<PathBuf>,
    },

    /// Explain which view presents a type of the program, and why each
    /// view tried before it did not bind.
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

    /// Replay kernel runs that `views record` recorded, with no program.
    /// Fails unless every run does again what it did.
    Replay {
        /// The recorded runs.
        recording: PathBuf,

        /// Replay with the kernel module in FILE, rather than the built-in
        /// kernel each run names.
        #[arg(long = "kernel", value_name = "FILE")]
        kernel: Option<PathBuf>,
    },
}

/// Shows, checks, and creates settings files, and trusts projects.
#[derive(clap::Args)]
pub struct ConfigArgs {
    /// Read FILE instead of the user's settings file.
    #[arg(long, value_name = "FILE", global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(clap::Subcommand)]
pub enum ConfigCommand {
    /// Print the project root and the settings and state files a session
    /// in this directory reads, and which exist.
    Path,

    /// Print every setting in effect and where it comes from.
    Show,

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

pub fn parse_args() -> Args {
    let mut arguments = normalize_global_flags(std::env::args_os().collect::<Vec<_>>());

    if arguments.len() == 1 && !project_launches() {
        arguments.push("-h".into());
    }

    let color = cli::help::color_choice(&arguments);
    let command = cli::help::configure(Args::command(), color);
    let matches = match command.try_get_matches_from(&arguments) {
        Ok(matches) => matches,
        Err(error) => {
            let hint = matches!(
                error.kind(),
                clap::error::ErrorKind::UnknownArgument | clap::error::ErrorKind::InvalidSubcommand
            )
            .then(|| unknown_tool_hint(&arguments))
            .flatten();
            let _ = error.print();
            if let Some(hint) = hint {
                eprintln!("{hint}");
            }
            std::process::exit(error.exit_code());
        }
    };
    Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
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

const RECORD_ALIASES: &[&str] = &["profile", "prof", "capture", "trace", "sample", "rec"];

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

fn suggest_tool(word: &str, has_profile: bool, tools: &[String]) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    if REPORT_ALIASES.contains(&lower.as_str()) || has_profile {
        Some("report".to_owned())
    } else if RECORD_ALIASES.contains(&lower.as_str()) {
        Some("record".to_owned())
    } else {
        microscope_engine::suggest::nearest(&lower, tools.iter().map(String::as_str))
            .into_iter()
            .next()
            .map(str::to_owned)
    }
}

/// Suggests a subcommand when the user passed a bare word (e.g. `microscope hotspots`)
/// that clap parsed as `EXECUTABLE` and that does not exist on disk.
pub fn tool_hint_for_missing_program(program: &std::path::Path) -> Option<String> {
    if program.exists() || program.components().count() != 1 {
        return None;
    }
    let word = program.to_str()?;
    let tools = subcommand_names();
    if tools.iter().any(|tool| tool == word) {
        return None;
    }
    let suggested = suggest_tool(word, is_profile_path(word), &tools)?;
    Some(format!(
        "did you mean 'microscope {suggested}'? (profiling tools: record, report, symbolize)"
    ))
}

/// Moves leading global flags (currently `--no-cache`) past a recognized
/// subcommand so clap's `args_conflicts_with_subcommands` does not treat the
/// subcommand name as `[EXECUTABLE]`.
fn normalize_global_flags(mut arguments: Vec<OsString>) -> Vec<OsString> {
    let mut idx = 1;
    while arguments.get(idx).is_some_and(|arg| arg == "--no-cache") {
        idx += 1;
    }
    if idx == 1 {
        return arguments;
    }
    let Some(candidate) = arguments.get(idx).and_then(|arg| arg.to_str()) else {
        return arguments;
    };
    let tools = subcommand_names();
    if tools.iter().any(|tool| tool == candidate) {
        let subcommand = arguments.remove(idx);
        arguments.insert(1, subcommand);
    }
    arguments
}

fn format_suggested_tail(suggested: &str, args: &[String]) -> String {
    let has_base_flag = args
        .iter()
        .any(|arg| arg == "--base" || arg.starts_with("--base="));
    let profile_count = args.iter().filter(|arg| is_profile_path(arg)).count();
    let insert_base = suggested == "report" && !has_base_flag && profile_count >= 2;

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

fn unknown_tool_hint(arguments: &[OsString]) -> Option<String> {
    let mut rest: Vec<String> = arguments
        .iter()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    while rest.first().is_some_and(|arg| arg == "--no-cache") {
        rest.remove(0);
    }
    let first = rest.first()?;

    if first.starts_with('-') {
        let profile = rest.iter().find(|arg| is_profile_path(arg))?;
        return Some(format!(
            "tip: did you mean 'microscope report {}'?\n     profiling tools: record, report, symbolize",
            quote_arg(profile)
        ));
    }

    let tools = subcommand_names();
    if tools.iter().any(|tool| tool == first) || std::path::Path::new(first).exists() {
        return None;
    }

    let has_profile = rest.iter().skip(1).any(|arg| is_profile_path(arg));
    let suggested = suggest_tool(first, has_profile, &tools)?;

    let tail = rest
        .get(1..)
        .map(|slice| format_suggested_tail(&suggested, slice))
        .unwrap_or_default();
    let suffix = if tail.is_empty() {
        String::new()
    } else {
        format!(" {tail}")
    };

    Some(format!(
        "tip: did you mean 'microscope {suggested}{suffix}'?\n     profiling tools: record, report, symbolize"
    ))
}

fn project_launches() -> bool {
    let Ok(start) = std::env::current_dir() else {
        return false;
    };

    let user = cli::config::UserFile::choose(false, None);
    cli::config::Files::read(&start, &user)
        .and_then(|files| files.settings(true))
        .is_ok_and(|settings| !settings.config.launch.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn unknown_tool_hints_suggest_report_and_record() {
        let hint = unknown_tool_hint(&os(&["microscope", "hotspots", "foo.usprof"]))
            .expect("hint for hotspots");
        assert!(
            hint.contains("did you mean 'microscope report foo.usprof'?"),
            "{hint}"
        );

        let hint =
            unknown_tool_hint(&os(&["microscope", "-i", "foo.usprof"])).expect("hint for -i");
        assert!(
            hint.contains("did you mean 'microscope report foo.usprof'?"),
            "{hint}"
        );

        let hint =
            unknown_tool_hint(&os(&["microscope", "reprt", "foo.usprof"])).expect("hint for typo");
        assert!(
            hint.contains("did you mean 'microscope report foo.usprof'?"),
            "{hint}"
        );

        let hint = unknown_tool_hint(&os(&["microscope", "profile", "--", "./app"]))
            .expect("hint for profile");
        assert!(
            hint.contains("did you mean 'microscope record -- ./app'?"),
            "{hint}"
        );

        let hint = unknown_tool_hint(&os(&["microscope", "hotspots", "my file.usprof"]))
            .expect("quoted hint");
        assert!(
            hint.contains("did you mean 'microscope report 'my file.usprof''?"),
            "{hint}"
        );

        let hint = unknown_tool_hint(&os(&[
            "microscope",
            "diff",
            "before.usprof",
            "after.usprof",
        ]))
        .expect("hint for diff");
        assert!(
            hint.contains("did you mean 'microscope report --base before.usprof after.usprof'?"),
            "{hint}"
        );

        let hint = unknown_tool_hint(&os(&[
            "microscope",
            "compare",
            "before.usprof",
            "after.usprof",
            "--limit",
            "10",
        ]))
        .expect("hint for compare");
        assert!(
            hint.contains(
                "did you mean 'microscope report --base before.usprof after.usprof --limit 10'?"
            ),
            "{hint}"
        );

        let hint = unknown_tool_hint(&os(&[
            "microscope",
            "--no-cache",
            "diff",
            "before.usprof",
            "after.usprof",
        ]))
        .expect("hint for --no-cache diff");
        assert!(
            hint.contains("did you mean 'microscope report --base before.usprof after.usprof'?"),
            "{hint}"
        );

        assert!(unknown_tool_hint(&os(&["microscope", "report", "--bad-flag"])).is_none());
        assert!(unknown_tool_hint(&os(&["microscope", "--bogus", "./app"])).is_none());
        assert!(unknown_tool_hint(&os(&["microscope", "myprog", "arg"])).is_none());

        let bare = tool_hint_for_missing_program(std::path::Path::new("hotspots"))
            .expect("hint for bare hotspots");
        assert!(bare.contains("did you mean 'microscope report'?"), "{bare}");
        assert!(tool_hint_for_missing_program(std::path::Path::new("./hotspots")).is_none());
    }

    #[test]
    fn no_cache_before_subcommand_parses_subcommand_not_executable() {
        let parsed = Args::try_parse_from(normalize_global_flags(os(&[
            "microscope",
            "--no-cache",
            "record",
            "--cpu",
            "2",
            "-o",
            "out.usprof",
            "--",
            "/bin/true",
        ])))
        .expect("parse --no-cache record");
        assert!(parsed.no_cache);
        assert!(matches!(parsed.tool, Some(Tool::Record(_))));

        let parsed = Args::try_parse_from(normalize_global_flags(os(&[
            "microscope",
            "--no-cache",
            "report",
            "out.usprof",
            "--limit",
            "5",
        ])))
        .expect("parse --no-cache report");
        assert!(parsed.no_cache);
        assert!(matches!(parsed.tool, Some(Tool::Report(_))));

        let parsed = Args::try_parse_from(normalize_global_flags(os(&[
            "microscope",
            "--no-cache",
            "./myprog",
        ])))
        .expect("parse --no-cache executable");
        assert!(parsed.no_cache);
        assert!(parsed.tool.is_none());
        assert_eq!(parsed.executable, Some(PathBuf::from("./myprog")));

        let parsed = Args::try_parse_from(normalize_global_flags(os(&[
            "microscope",
            "--attach",
            "1234",
            "record",
        ])))
        .expect("parse --attach with executable named record");
        assert!(parsed.tool.is_none());
        assert_eq!(parsed.attach.as_deref(), Some("1234"));
        assert_eq!(parsed.executable, Some(PathBuf::from("record")));
    }
}
