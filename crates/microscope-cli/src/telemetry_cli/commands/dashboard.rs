//! `microscope dashboard` command: list production/local dashboards and render
//! panels from production `/api/dashboards/{id}`, local `microscope run`, or `.json` files.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::{Args, Subcommand};
use microscope_telemetry::normalizer::unix_now_ns;

use crate::cli::auth::http_agent;
use crate::cli::cloud::{CONTROL_TIMEOUT, ca_file, fetch_projects, resolve_org_id, signed_in};

use super::super::dashboard::{
    BUILTIN_DASHBOARD_NAMES, DashboardSpec, adapt_dashboard_buckets, discover_project_dashboards,
    fetch_remote_dashboard, fetch_remote_dashboards_list, load_builtin_dashboard,
    load_service_health_dashboard, parse_and_validate_dashboard, run_dashboard_panels,
};
use super::super::visual::require_visual_or_exit;
use super::super::{
    EXIT_ERR, EXIT_OK, EXIT_USAGE, QueryTarget, QueryTargetArgs, resolve_query_target,
    resolve_time_window,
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

fn load_dashboard_spec(source: Option<&str>, target: &QueryTarget) -> Result<DashboardSpec> {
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

    if let QueryTarget::Remote {
        server,
        token,
        ca_file,
        org,
        ..
    } = target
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

    let spec = match load_dashboard_spec(args.source.as_deref(), &target) {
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
        &args.target,
    ) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}
