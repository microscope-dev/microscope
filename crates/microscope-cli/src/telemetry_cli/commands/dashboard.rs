//! `microscope dashboard` command: list production/local dashboards and render
//! panels from production `/api/dashboards/{id}`, local `microscope run`, or `.json` files.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::{Args, Subcommand};
use microscope_telemetry::normalizer::unix_now_ns;

use crate::cli::auth::http_agent;
use crate::cli::cloud::{CONTROL_TIMEOUT, ca_file, fetch_projects, resolve_org_id, signed_in};
use crate::cli::profile::StacksArg;

use super::super::board::{
    DashboardController, DashboardControllerOptions, RefreshPolicy, parse_refresh_policy,
};
use super::super::dashboard::{
    BUILTIN_DASHBOARD_NAMES, DashboardSpec, adapt_dashboard_buckets, discover_project_dashboards,
    fetch_remote_dashboard, fetch_remote_dashboards_list, load_builtin_dashboard,
    load_service_health_dashboard, parse_and_validate_dashboard, run_dashboard_panels,
};
use super::super::run_watcher::RunSourceMode;
use super::super::visual::require_visual_or_exit;
use super::super::{
    EXIT_ERR, EXIT_OK, EXIT_USAGE, QueryTarget, QueryTargetArgs, VisualMode, resolve_query_target,
    resolve_time_window, runs_root_dir,
};

const DASHBOARD_EXAMPLES: &str = "\
Examples:
  microscope dashboard --visual=interactive
  microscope dashboard list --org acme
  microscope dashboard fleet-overview --project prod --visual=interactive
  microscope dashboard 42 --project prod --since 6h --visual=interactive
  microscope dashboard service-health --panel duration --visual=inline
  microscope dashboard ./ops/checkout.json --run latest --visual=interactive";

#[derive(Subcommand, Clone, Debug)]
pub enum DashboardCommand {
    /// List available built-in, project-local, and remote server dashboards.
    List(DashboardListArgs),
}

#[derive(Args, Clone, Debug, Default)]
pub struct DashboardListArgs {
    /// Query dashboards for this organization (id or name) on the server.
    #[arg(long, value_name = "ORG")]
    pub org: Option<String>,

    /// List dashboards from the remote server even without `--org`.
    #[arg(long)]
    pub remote: bool,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Default)]
#[command(after_help = DASHBOARD_EXAMPLES, args_conflicts_with_subcommands = true)]
pub struct DashboardArgs {
    #[command(subcommand)]
    pub subcommand: Option<DashboardCommand>,

    /// Dashboard ID (e.g. `fleet-overview`, `42`), built-in template
    /// (`service-health`, `profile-comparison`, `capture`), or path to a `.json` file.
    /// Omit to open the default local dashboard.
    #[arg(value_name = "DASHBOARD")]
    pub source: Option<String>,

    /// Render or select one specific panel ID (e.g. `duration`, `spans`, `cost`).
    #[arg(long, value_name = "PANEL_ID")]
    pub panel: Option<String>,

    /// Narrow panel queries to this service name.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Override auto-refresh interval (e.g. `2s`, `10s`, `off`).
    #[arg(long, value_name = "DURATION|off")]
    pub refresh: Option<String>,

    /// Override terminal backing pixel scale (`1` or `2`).
    #[arg(long, value_name = "1|2", value_parser = clap::value_parser!(u8).range(1..=2))]
    pub scale: Option<u8>,

    /// Stack view for profile panels: `code` (hide interpreter frames), `tasks`, or `native`.
    #[arg(long, value_enum, value_name = "VIEW", default_value_t = StacksArg::Code)]
    pub stacks: StacksArg,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

fn resolve_org_opt(
    server: &microscope_cloud_wire::wire::Server,
    token: &str,
    ca: Option<&std::path::Path>,
    raw: Option<&str>,
) -> Result<Option<i64>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Ok(id) = raw.parse::<i64>() {
        return Ok(Some(id));
    }
    let agent = http_agent(CONTROL_TIMEOUT, ca)?;
    let projects = fetch_projects(&agent, server, token)?;
    Ok(Some(resolve_org_id(&projects, raw)?))
}

fn run_list(args: &DashboardListArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = crate::cli::config::project_root(&cwd);
    let local_files = discover_project_dashboards(&root);

    let want_remote = args.remote || args.org.is_some();
    let remote_list = if want_remote {
        let (server, token) = signed_in()?;
        let ca = ca_file();
        let org_id = resolve_org_opt(&server, &token, ca.as_deref(), args.org.as_deref())?;
        Some(fetch_remote_dashboards_list(
            &server,
            &token,
            ca.as_deref(),
            org_id,
        )?)
    } else if let Ok((server, token)) = signed_in() {
        let ca = ca_file();
        fetch_remote_dashboards_list(&server, &token, ca.as_deref(), None).ok()
    } else {
        None
    };

    if args.json {
        let local_json: Vec<serde_json::Value> = local_files
            .iter()
            .map(|(name, path)| {
                serde_json::json!({
                    "id": name,
                    "source": "project",
                    "path": path.display().to_string(),
                })
            })
            .collect();
        let out = serde_json::json!({
            "builtins": BUILTIN_DASHBOARD_NAMES,
            "project": local_json,
            "remote": remote_list,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::from(EXIT_OK));
    }

    println!("Built-in templates:");
    for &name in BUILTIN_DASHBOARD_NAMES {
        println!("  {name}");
    }
    if !local_files.is_empty() {
        println!("\nProject dashboards (.microscope/dashboards/):");
        for (name, path) in &local_files {
            println!("  {:<24} {}", name, path.display());
        }
    }
    if let Some(remote) = remote_list {
        println!("\nRemote dashboards (org {}):", remote.org_id);
        for d in &remote.dashboards {
            let kind = if d.builtin { "builtin" } else { "saved" };
            println!("  {:<20} {:<8} {}", d.id, kind, d.name);
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

fn load_dashboard_spec(
    source: Option<&str>,
    target: Option<&QueryTarget>,
) -> Result<DashboardSpec> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = crate::cli::config::project_root(&cwd);

    let Some(src) = source.map(str::trim).filter(|s| !s.is_empty()) else {
        if let Some((_, path)) = discover_project_dashboards(&root).into_iter().next() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            return parse_and_validate_dashboard(&raw);
        }
        return load_service_health_dashboard();
    };

    let as_path = PathBuf::from(src);
    if as_path.is_file() {
        let raw = std::fs::read_to_string(&as_path)
            .with_context(|| format!("reading {}", as_path.display()))?;
        return parse_and_validate_dashboard(&raw);
    }

    if let Some((_, path)) = discover_project_dashboards(&root)
        .into_iter()
        .find(|(name, _)| name == src)
    {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        return parse_and_validate_dashboard(&raw);
    }

    if let Some(QueryTarget::Remote {
        server,
        token,
        ca_file,
        org,
        ..
    }) = target
    {
        let (srv, _) = microscope_cloud_wire::wire::Server::parse(server)?;
        let org_id = org.as_deref().and_then(|s| s.parse::<i64>().ok());
        match fetch_remote_dashboard(&srv, token, ca_file.as_deref(), src, org_id) {
            Ok(spec) => return Ok(spec),
            Err(remote_err) => {
                if let Some(builtin) = load_builtin_dashboard(src) {
                    return builtin;
                }
                return Err(remote_err);
            }
        }
    }

    if let Some(builtin) = load_builtin_dashboard(src) {
        return builtin;
    }

    anyhow::bail!(
        "dashboard '{src}' not found as a file, project dashboard, or built-in template \
         ({}); pass --remote or --project to fetch from the server",
        BUILTIN_DASHBOARD_NAMES.join(", ")
    );
}

const fn is_follow_latest_mode(target: &QueryTargetArgs) -> bool {
    target.run.is_none() && !target.remote && target.project.is_none() && target.org.is_none()
}

fn run_interactive_board(args: &DashboardArgs, refresh_policy: RefreshPolicy) -> ExitCode {
    let fixed_window =
        if args.target.since.is_some() || args.target.from.is_some() || args.target.to.is_some() {
            match resolve_time_window(&args.target, unix_now_ns()) {
                Ok(w) => Some(w),
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_USAGE);
                }
            }
        } else {
            None
        };

    let (source_mode, spec_target) = if is_follow_latest_mode(&args.target) {
        let runs_dir = match runs_root_dir() {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        };
        (RunSourceMode::FollowLatest { runs_dir }, None)
    } else {
        match resolve_query_target(&args.target) {
            Ok(t) => (RunSourceMode::Pinned(t.clone()), Some(t)),
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        }
    };

    let spec = match load_dashboard_spec(args.source.as_deref(), spec_target.as_ref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    let opts = DashboardControllerOptions {
        spec,
        explicit_source: args.source.is_some(),
        source_mode,
        service: args.service.clone(),
        fixed_window,
        initial_preset_idx: 3,
        refresh_policy,
        scale_override: args.scale,
        stacks: args.stacks,
        embedded_run: None,
    };
    let mut ctrl = match DashboardController::new(opts) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    match ctrl.run_interactive(args.scale) {
        Ok(crate::present::kitty::InteractiveOutcome::Completed) => ExitCode::from(EXIT_OK),
        Ok(crate::present::kitty::InteractiveOutcome::Fallback) => {
            eprintln!(
                "error: terminal could not sustain interactive --visual=interactive dashboard"
            );
            ExitCode::from(crate::present::kitty::EXIT_UNSUPPORTED_VISUAL)
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

/// Runs `microscope dashboard`.
#[must_use]
pub fn run_dashboard(args: &DashboardArgs) -> ExitCode {
    if let Some(DashboardCommand::List(list_args)) = &args.subcommand {
        return match run_list(list_args) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::from(EXIT_ERR)
            }
        };
    }

    if let Some(mode) = args.target.visual
        && let Err(code) = require_visual_or_exit(mode)
    {
        return code;
    }

    let refresh_policy = match parse_refresh_policy(args.refresh.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    if args.target.visual == Some(VisualMode::Interactive) && args.panel.is_none() {
        return run_interactive_board(args, refresh_policy);
    }

    let (from_ns, to_ns) = match resolve_time_window(&args.target, unix_now_ns()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let target = match resolve_query_target(&args.target) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    let spec = match load_dashboard_spec(args.source.as_deref(), Some(&target)) {
        Ok(spec) => {
            if matches!(
                target,
                QueryTarget::LocalUds { .. } | QueryTarget::LocalDuckDb { .. }
            ) {
                let dur = i128::from(to_ns).saturating_sub(i128::from(from_ns));
                adapt_dashboard_buckets(&spec, (dur > 0).then_some(dur))
            } else {
                spec
            }
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    match run_dashboard_panels(
        &spec,
        &target,
        args.service.as_deref(),
        (from_ns, to_ns),
        args.panel.as_deref(),
        args.stacks,
        &args.target,
    ) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}
