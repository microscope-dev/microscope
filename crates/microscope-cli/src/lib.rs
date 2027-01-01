#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod args;
mod cli;
#[doc(hidden)]
pub mod dap;
#[doc(hidden)]
pub use present::kitty as kitty_protocol;
pub mod local_store;
#[doc(hidden)]
pub use microscope_telemetry;
mod present;
pub(crate) mod sys;
mod target;
pub mod telemetry_cli;
mod termination;
mod views;
pub mod visualizer;
mod web;

use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
use tokio::signal::unix::SignalKind;

use microscope_engine::Debugger;
use microscope_engine::timings;

use args::{
    ConfigArgs, ConfigCommand, DebugArgs, DebugCommand, HelpArgs, Tool, ViewsArgs, ViewsCommand,
    parse_args,
};
use cli::session::{Session, Target};
use cli::terminal::{ColorChoice, Role};
use cli::{Cli, Renderers};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MacosVersionSupport {
    Supported,
    Warn(String),
    Unsupported(String),
}

pub(crate) fn validate_macos_version(version: &str) -> MacosVersionSupport {
    let trimmed = version.trim();
    let Some(major) = trimmed
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok())
    else {
        return MacosVersionSupport::Warn(format!(
            "unrecognized macOS version '{trimmed}'; continuing on a best-effort basis"
        ));
    };
    if major <= 14 {
        return MacosVersionSupport::Unsupported(format!(
            "macOS {trimmed} is not supported (macOS 14 and older are out of support; macOS 26+ is officially supported, macOS 15 is best-effort)"
        ));
    }
    if major == 15 {
        return MacosVersionSupport::Warn(format!(
            "macOS {trimmed} is best-effort; officially supported versions are macOS 26 and 27"
        ));
    }
    if matches!(major, 26 | 27) {
        return MacosVersionSupport::Supported;
    }
    MacosVersionSupport::Warn(format!(
        "macOS {trimmed} is outside the tested versions (macOS 26-27); continuing on a best-effort basis"
    ))
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct UnsupportedOsVersion(String);

fn check_host_os_version() -> std::result::Result<(), UnsupportedOsVersion> {
    if let Some(version) = microscope_engine::backend::os_product_version() {
        match validate_macos_version(&version) {
            MacosVersionSupport::Supported => {}
            MacosVersionSupport::Warn(message) => {
                eprintln!("warning: {message}");
            }
            MacosVersionSupport::Unsupported(message) => {
                return Err(UnsupportedOsVersion(message));
            }
        }
    }
    Ok(())
}

#[must_use]
pub fn main() -> ExitCode {
    main_with_agent(|_| {
        let caps = microscope_engine::target::capability::PlatformCapabilities::host();
        if let microscope_engine::target::capability::Support::No(reason) = caps.fleet_agent {
            eprintln!("error: {reason}");
        } else {
            eprintln!("error: agent subcommand is not linked in this binary");
        }
        ExitCode::from(2)
    })
}

#[must_use]
pub fn main_with_agent(
    run_agent: impl FnOnce(&microscope_cloud_wire::AgentArgs) -> ExitCode,
) -> ExitCode {
    // SAFETY: the process has no other thread yet.
    #[allow(unsafe_code, reason = "mimalloc's options are set unsynchronized")]
    unsafe {
        microscope_engine::timings::alloc::return_freed_memory_promptly();
    }

    if let Err(message) = check_host_os_version() {
        eprintln!("error: {message}");
        return ExitCode::from(2);
    }

    // Internal helper modes run before starting the Tokio runtime or flight
    // recorder so they stay lightweight and don't inherit background threads.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|command| command == "dap-launcher")
    {
        return dap::launcher::run(std::env::args_os().skip(1));
    }

    if std::env::args_os()
        .skip(1)
        .any(|argument| argument == "agent")
    {
        match parse_args() {
            Ok(args) => {
                if let Tool::Agent(agent) = args.tool {
                    return run_agent(&agent);
                }
            }
            Err(code) => return code,
        }
    }

    #[cfg(debug_assertions)]
    start_flight_recording();

    // SAFETY: the process has no other thread yet.
    #[allow(unsafe_code, reason = "the environment can only be edited unsafely")]
    unsafe {
        cli::config::take_environment();
    }

    // Cap Tokio workers at 4; CPU-heavy debug-info loading runs on `pool`.
    let workers = std::thread::available_parallelism().map_or(1, |cpus| cpus.get().min(4));
    match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            let code = runtime.block_on(async_main());
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            code
        }
        Err(error) => {
            eprintln!("error: cannot start the async runtime: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(debug_assertions)]
#[allow(unsafe_code, reason = "the environment can only be edited unsafely")]
fn start_flight_recording() {
    use microscope_engine::flight_recorder;

    const VARIABLE: &str = "MICROSCOPE_FLIGHT_RECORDING";
    let path = std::env::var_os(VARIABLE);

    // SAFETY: `main` calls this before microscope starts any other thread, so
    // none can read the environment meanwhile.
    unsafe { std::env::remove_var(VARIABLE) };

    let started = match path {
        Some(path) if path.is_empty() => return,
        Some(path) => flight_recorder::stream_to(std::path::Path::new(&path)),
        None if std::env::var_os("NEXTEST").is_some() => return,
        None => flight_recorder::stream_run().map(drop),
    };

    if let Err(error) = started {
        eprintln!("warning: cannot write the flight recording: {error}");
    }
}

async fn run_web(args: &web::WebArgs) -> ExitCode {
    match web::run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_web_target(target: web::Target, opts: web::ServeOptions) -> ExitCode {
    match web::serve(target, opts).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_debug_web(args: &DebugArgs) -> ExitCode {
    if args.batch || !args.commands.is_empty() || !args.command_files.is_empty() {
        eprintln!("error: --web cannot be combined with --batch, --eval, or --script");
        return ExitCode::from(2);
    }
    if args.launch.is_some() {
        eprintln!("error: --web does not support --launch yet; pass the program directly");
        return ExitCode::from(2);
    }
    let pid = match args
        .attach
        .as_deref()
        .map(|attach| (attach, attach.parse::<u64>()))
    {
        Some((_, Ok(pid))) => Some(pid),
        Some((name, Err(_))) => match cli::session::attached(name) {
            Ok(p) => Some(p.get()),
            Err(error) => {
                eprintln!("error: {error:#}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let target = match web::Target::debug(
        args.executable.clone(),
        args.arguments.clone(),
        pid,
        args.core.clone(),
        args.cwd.clone(),
        args.environment.clone(),
        args.stop_at_entry,
    ) {
        Ok(target) => target,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    };
    run_web_target(target, args.web.serve_options(args.views_dir.clone())).await
}

async fn run_bench_with_web(args: &cli::bench::BenchArgs, color: Option<ColorChoice>) -> ExitCode {
    let (code, web_info) = cli::bench::run_bench_with_path(args, color);
    let Some((report_path, web_opts)) = web_info else {
        return code;
    };
    if !web_opts.web {
        return code;
    }
    let target = match web::Target::bench(&report_path) {
        Ok(target) => target,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = web::serve(target, web_opts.serve_options(None)).await {
        eprintln!("error: {error:#}");
        return ExitCode::FAILURE;
    }
    code
}

async fn run_record_with_web(
    args: &cli::profile::RecordArgs,
    color: Option<ColorChoice>,
) -> ExitCode {
    let code = cli::profile::run_record(args, color);
    if !args.web.web || code != ExitCode::SUCCESS {
        return code;
    }
    let path = cli::profile::record_capture_path(args);
    let target = match web::Target::captures(None, vec![path]) {
        Ok(target) => target,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = web::serve(target, args.web.serve_options(None)).await {
        eprintln!("error: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Ends a command that reports with `Ok(false)` that it found a problem.
fn outcome(result: Result<bool>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => cli::failed(&error),
    }
}

async fn async_main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(code) => return code,
    };
    if let Err(error) = microscope_engine::cache::configure(
        args.tool
            .no_cache()
            .then_some(microscope_engine::cache::Setting::Off),
    ) {
        eprintln!("warning: {error}; loading debug information without it");
    }

    let needs_live_entitlement = match &args.tool {
        Tool::Debug(debug) => debug.subcommand.is_none() && debug.core.is_none(),
        Tool::Dap(_) | Tool::Record(_) => true,
        Tool::Run(run) => run.subcommand.is_none(),
        _ => false,
    };
    if needs_live_entitlement
        && let Some(remediation) = microscope_engine::backend::debugger_entitlement_remediation()
    {
        eprintln!("warning: {remediation}");
    }

    let color = args.color;
    match &args.tool {
        Tool::Run(run_args) => telemetry_cli::run_local::run_local(run_args).await,
        Tool::Record(record) => run_record_with_web(record, color).await,
        Tool::Bench(bench) => run_bench_with_web(bench, color).await,
        Tool::Debug(debug) => {
            if let Some(DebugCommand::Views(views)) = &debug.subcommand {
                return outcome(run_views(views, color).await);
            }
            if debug.web.web {
                return run_debug_web(debug).await;
            }
            run_debug(debug, color).await
        }
        Tool::Web(web_args) => run_web(web_args).await,
        Tool::Dap(dap_args) => match dap::run(dap_args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error:#}");
                ExitCode::FAILURE
            }
        },
        Tool::Dashboard(dash_args) => telemetry_cli::commands::run_dashboard(dash_args),
        Tool::Logs(logs_args) => telemetry_cli::commands::run_logs(logs_args),
        Tool::Traces(traces_args) => telemetry_cli::commands::run_traces(traces_args),
        Tool::Metrics(metrics_args) => telemetry_cli::commands::run_metrics(metrics_args),
        Tool::Profile(profile) => cli::profile::run_profile(profile, color),
        Tool::Sql(sql_args) => telemetry_cli::commands::run_sql(sql_args),
        Tool::Auth(auth) => cli::auth::run(auth),
        Tool::Upload(upload) => cli::upload::run(upload),
        Tool::Agent(_) => {
            eprintln!("error: internal: the agent runs before the async runtime starts");
            ExitCode::FAILURE
        }
        Tool::Visualizer(vis) => match visualizer::run(vis).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => cli::failed(&error),
        },
        Tool::Config(config) => outcome(run_config(config)),
        Tool::Help(help) => outcome(run_help(help, color)),
    }
}

fn run_help(args: &HelpArgs, color: Option<ColorChoice>) -> Result<bool> {
    let mut root = args::command(color.map_or(clap::ColorChoice::Auto, Into::into));
    root.build();

    let mut command = &mut root;
    for name in &args.command {
        let known = command
            .get_subcommands()
            .map(|sub| sub.get_name().to_owned())
            .collect::<Vec<_>>();
        command = command.find_subcommand_mut(name).ok_or_else(|| {
            anyhow!(
                "there is no command '{name}'; the commands here are {}",
                known.join(", ")
            )
        })?;
    }

    if args.json {
        cli::print(&serde_json::to_string_pretty(
            &cli::help::describe_with_depth(command, args.depth),
        )?)?;
    } else {
        command.print_long_help()?;
    }

    Ok(true)
}

async fn run_debug(args: &DebugArgs, color: Option<ColorChoice>) -> ExitCode {
    let timings_file = cli::config::timings_file();
    let recording = match &timings_file {
        Some(_) => match timings::Recording::start(timings::Options { instructions: true }) {
            Ok(recording) => Some(recording),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let early = Renderers::detect(color.unwrap_or_default(), args.batch);
    let session = match cli::session::prepare(args, color, early.stderr()) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("{}: {error:#}", early.stderr().paint(Role::Error, "error"));
            return ExitCode::FAILURE;
        }
    };

    let renderers = Renderers::configured(&session.settings, args.batch);

    let result = run(session, renderers.clone()).await;

    if let (Some(recording), Some(path)) = (recording, &timings_file)
        && let Err(error) = write_timings(recording, path)
    {
        eprintln!(
            "{}: cannot write the timings to {}: {error}",
            renderers.stderr().paint(Role::Error, "error"),
            path.display()
        );
        return ExitCode::FAILURE;
    }

    match result {
        Ok(cli::RunExit::Code(code)) => ExitCode::from(code),
        Ok(cli::RunExit::Signal(signal)) => {
            ExitCode::from(u8::try_from(128 + signal.as_raw_value()).unwrap_or(1))
        }
        Err(error) if cli::is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}: {error:#}",
                renderers.stderr().paint(Role::Error, "error")
            );
            ExitCode::FAILURE
        }
    }
}

fn write_timings(
    recording: microscope_engine::timings::Recording,
    path: &std::path::Path,
) -> Result<()> {
    std::fs::write(path, recording.finish()?.to_json()?)?;
    Ok(())
}

async fn run(session: Session, renderers: Renderers) -> Result<cli::RunExit> {
    let terminated = termination::first_of([SignalKind::terminate(), SignalKind::hangup()])
        .context("failed to listen for SIGTERM and SIGHUP")?;
    let opened = open_cli_target(&session).await?;
    let handle = opened
        .handle()
        .with_source_paths(session.source_paths.clone());
    let mut cli = Cli::new(
        handle,
        renderers.clone(),
        session.settings.clone(),
        session.launch.clone(),
    );
    if let target::OpenedTarget::Group(group) = &opened {
        cli = cli.with_group(group.handle(), session.source_paths.clone());
    }

    let result = tokio::spawn(async move { cli.run(&session, terminated).await })
        .await
        .unwrap_or_else(|error| Err(anyhow!("internal error: {error}")));
    let shutdown = opened
        .shutdown()
        .await
        .context("failed to shut down debugger");

    let signal = result?;
    shutdown?;
    Ok(signal)
}

async fn open_cli_target(session: &Session) -> Result<target::OpenedTarget> {
    let policy = session.settings.config.follow.policy(&[]);
    target::open_target(&session.target, policy, &session.debug_files)
        .await
        .with_context(|| match &session.target {
            Target::Program(executable) => {
                format!("failed to initialize debugger for {}", executable.display())
            }
            Target::Attach {
                process,
                executable: Some(_),
            } => format!("failed to attach to process {process}"),
            Target::Attach {
                process,
                executable: None,
            } => format!(
                "failed to attach to process {process}; if automatic /proc executable discovery is unavailable, pass PROGRAM explicitly"
            ),
            Target::Core(options) => {
                format!("failed to open core dump {}", options.core.display())
            }
        })
}

const MAX_RECORDING_BYTES: u64 = 64 * 1024 * 1024;

fn replay_views(recording: &std::path::Path, kernel: Option<&std::path::Path>) -> Result<bool> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(recording)
        .and_then(|file| file.take(MAX_RECORDING_BYTES + 1).read_to_string(&mut text))
        .with_context(|| format!("failed to read {}", recording.display()))?;

    if text.len() as u64 > MAX_RECORDING_BYTES {
        anyhow::bail!(
            "{} is larger than a recording may be, {MAX_RECORDING_BYTES} bytes",
            recording.display()
        );
    }

    let wasm = kernel
        .map(|path| {
            std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
        })
        .transpose()?;
    let runs = microscope_engine::replay_kernel_runs(&text, wasm.as_deref())
        .map_err(|error| anyhow::anyhow!("{}: {error}", recording.display()))?;
    let mut reproduced = true;

    for (index, run) in runs.iter().enumerate() {
        match &run.outcome {
            Ok(events) => println!(
                "run {}: kernel `{}` reproduced {events} of {} events",
                index + 1,
                run.kernel,
                run.events
            ),
            Err(difference) => {
                reproduced = false;
                println!(
                    "run {}: kernel `{}` differs: {difference}",
                    index + 1,
                    run.kernel
                );
            }
        }
    }

    Ok(reproduced && !runs.is_empty())
}

async fn run_views(args: &ViewsArgs, color: Option<ColorChoice>) -> Result<bool> {
    let (program, views, name) = match &args.command {
        ViewsCommand::Check { program, views } => (program, views, None),
        ViewsCommand::Explain {
            program,
            views,
            name,
        } => (program, views, Some(name)),
        ViewsCommand::Replay { recording, kernel } => {
            return replay_views(recording, kernel.as_deref());
        }
    };

    let debugger = Debugger::new(program)
        .with_context(|| format!("failed to initialize debugger for {}", program.display()))?;
    let renderers = Renderers::detect(color.unwrap_or_default(), true);
    let root = cli::config::project_root(&std::env::current_dir().unwrap_or_default());
    let handle = debugger.handle();
    let (_, _, warnings) = views::load_into(&handle, &views::ViewsDir::project(&root), views).await;
    for warning in &warnings {
        eprintln!(
            "{}: views: {warning}",
            renderers
                .stderr()
                .paint(present::terminal::Role::Warning, "warning")
        );
    }
    let usable = warnings.is_empty();
    let reported: Result<bool> = async {
        Ok(match name {
            None => {
                let check = handle.check_views().await?;
                let (report, failed) = cli::format::view_check(&check, renderers.stdout());
                println!("{report}");
                !failed
            }
            Some(name) => {
                let types = handle.explain_type(name).await?;
                println!(
                    "{}",
                    cli::format::type_views(name, &types, renderers.stdout())
                );
                !types.is_empty()
            }
        })
    }
    .await;
    let shutdown = debugger
        .shutdown()
        .await
        .context("failed to shut down the debugger");
    let succeeded = reported?;
    shutdown?;

    Ok(succeeded && usable)
}

fn print_config_paths(start: &std::path::Path, user: Option<&std::path::Path>) {
    let exists = |path: &std::path::Path| if path.exists() { "" } else { " (missing)" };
    let root = cli::config::project_root(start);
    println!("project root: {}", root.display());

    match user {
        Some(path) => println!("user:         {}{}", path.display(), exists(path)),
        None => println!("user:         none (MICROSCOPE_CONFIG is empty)"),
    }

    let mut files = vec![
        ("project:", root.join(".microscope/config.toml")),
        ("local:", root.join(".microscope/config.local.toml")),
        ("views:", root.join(".microscope/views")),
        (
            "breakpoints:",
            root.join(".microscope/state/breakpoints.toml"),
        ),
    ];

    if let Some(state) = cli::config::state_directory() {
        files.push(("trust:", state.join("trust.toml")));
        files.push(("history:", state.join("history")));
    }

    for (name, path) in files {
        println!("{name:<13} {}{}", path.display(), exists(&path));
    }
}

fn run_config(args: &ConfigArgs) -> Result<bool> {
    use cli::config::{self, Files, TrustStore, UserFile};
    let start = std::env::current_dir().context("cannot read the working directory")?;
    let user = args.settings.user_file();
    let read = || Files::read(&start, &user).map(|files| files.with_overrides(&args.settings.set));
    let user_path = match &user {
        UserFile::Named(path) => Some(path.clone()),
        UserFile::Standard => {
            config::user_directory().map(|directory| directory.join("config.toml"))
        }
        UserFile::Disabled => None,
    };

    match args.command {
        ConfigCommand::Path => {
            print_config_paths(&start, user_path.as_deref());
            Ok(true)
        }
        ConfigCommand::Show { .. } | ConfigCommand::Check => {
            let files = read()?;
            let settings = files.settings(true)?;

            if let ConfigCommand::Show { json } = args.command {
                cli::print(&if json {
                    serde_json::to_string_pretty(&settings.show_json())?
                } else {
                    settings.show()
                })?;
            } else {
                for file in &files.read {
                    println!("{}: ok", file.path.display());
                }

                if files.read.is_empty() {
                    println!("no settings files exist");
                }
            }

            Ok(true)
        }
        ConfigCommand::Init => {
            let path = user_path.context("no user settings file: set XDG_CONFIG_HOME or HOME")?;
            if path.exists() {
                anyhow::bail!("{} already exists; it was left as it is", path.display());
            }

            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }

            std::fs::write(&path, config::commented_defaults())
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!("wrote {}", path.display());
            Ok(true)
        }
        ConfigCommand::Trust => {
            let files = read()?;
            let Some(acting) = files.acting() else {
                println!(
                    "the project at {} has no startup commands, aliases, or launch configurations to trust",
                    files.root.display()
                );
                return Ok(true);
            };

            let mut store = TrustStore::load()?;
            store
                .trust(&files.root, &acting)
                .map_err(anyhow::Error::msg)?;
            println!(
                "trusted the project at {}:
",
                files.root.display()
            );
            for line in acting.lines() {
                println!("    {line}");
            }

            Ok(true)
        }
        ConfigCommand::Untrust => {
            let root = config::project_root(&start);
            let mut store = TrustStore::load()?;

            if store.untrust(&root).map_err(anyhow::Error::msg)? {
                println!("forgot the project at {}", root.display());
            } else {
                println!("the project at {} was not trusted", root.display());
            }

            Ok(true)
        }
        ConfigCommand::Trusted => {
            let store = TrustStore::load()?;
            let mut any = false;

            for root in store.roots() {
                println!("{}", root.display());
                any = true;
            }

            if !any {
                println!("no project is trusted");
            }

            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MacosVersionSupport, validate_macos_version};

    #[test]
    fn macos_version_gate_matches_support_policy() {
        assert!(matches!(
            validate_macos_version("14.7.1"),
            MacosVersionSupport::Unsupported(_)
        ));
        assert!(matches!(
            validate_macos_version("13.6"),
            MacosVersionSupport::Unsupported(_)
        ));
        assert!(matches!(
            validate_macos_version("15.5"),
            MacosVersionSupport::Warn(_)
        ));
        assert_eq!(
            validate_macos_version("26.0"),
            MacosVersionSupport::Supported
        );
        assert_eq!(
            validate_macos_version("27.0.1"),
            MacosVersionSupport::Supported
        );
        assert!(matches!(
            validate_macos_version("28.0"),
            MacosVersionSupport::Warn(_)
        ));
        assert!(matches!(
            validate_macos_version("unknown"),
            MacosVersionSupport::Warn(_)
        ));
    }
}
