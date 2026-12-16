use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::Args;
use microscope_cloud_wire::wire::Server;
use microscope_engine::object::OBJECT_MAGIC;
use microscope_engine::profiler::Profile;

use super::auth::http_agent;
use super::cloud::{
    CONTROL_TIMEOUT, UploadCaptureOptions, UploadCaptureResult, ca_file, fetch_projects,
    resolve_org_id, signed_in, upload_capture,
};
use super::symbols::{self, SymbolOptions, SymbolsUploaded};

const UPLOAD_EXAMPLES: &str = "\
Examples:
  microscope upload out.usprof --project checkout
  microscope upload out.usprof --name 'slow checkout' --json
  microscope upload target/release/server --project checkout --service api
  microscope upload build/ out.usprof --project checkout

A .usprof file, or a directory of --continuous segments, is sent as a profile
and gets a link to share. An ELF file, or a directory of them, is sent as debug
symbols. MICROSCOPE_SYMBOL_TOKEN holds a project upload token (msp_...) for
symbols, as a build machine uses, in place of the login.";

/// Uploads profiles and debug symbols, telling them apart by their contents.
#[derive(Args)]
#[command(after_help = UPLOAD_EXAMPLES)]
#[expect(clippy::struct_excessive_bools, reason = "each is a flag")]
pub struct UploadArgs {
    /// Profiles (.usprof files or segment directories) and ELF files or
    /// directories of them.
    #[arg(required = true, value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// The project to upload to, by name or numeric id.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,

    /// The project's organization, by name or numeric id, when projects of
    /// several organizations share the name.
    #[arg(long, value_name = "ORG")]
    pub org: Option<String>,

    /// Print what was uploaded as JSON.
    #[arg(long)]
    pub json: bool,

    /// The name a profile is shown under, rather than its file's.
    #[arg(long, value_name = "NAME", help_heading = "Profiles")]
    pub name: Option<String>,

    /// The service the debug symbols belong to.
    #[arg(long, value_name = "SERVICE", help_heading = "Debug symbols")]
    pub service: Option<String>,

    /// The commit the debug symbols were built from. The current
    /// repository's by default.
    #[arg(
        long,
        value_name = "SHA",
        conflicts_with = "no_git_commit",
        help_heading = "Debug symbols"
    )]
    pub git_commit: Option<String>,

    /// Send no commit with the debug symbols.
    #[arg(long, help_heading = "Debug symbols")]
    pub no_git_commit: bool,

    /// Send whole ELF files, rather than only their debug sections.
    #[arg(long, help_heading = "Debug symbols")]
    pub no_strip: bool,

    /// Replace debug symbols the server already has.
    #[arg(long, help_heading = "Debug symbols")]
    pub force: bool,
}

pub fn run(args: &UploadArgs) -> ExitCode {
    match upload(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => super::failed(&error),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Profile,
    Symbols,
}

/// Decides by content, not by name, as `microscope web` does. A directory
/// is a profile when it holds segments, and otherwise searched for ELF files.
fn kind(path: &Path) -> Result<Kind> {
    let is_profile = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension == "usprof")
    };
    let metadata =
        std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;

    if metadata.is_dir() {
        let segments = std::fs::read_dir(path)
            .with_context(|| format!("cannot read {}", path.display()))?
            .flatten()
            .any(|entry| is_profile(&entry.path()));
        return Ok(if segments {
            Kind::Profile
        } else {
            Kind::Symbols
        });
    }

    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(OBJECT_MAGIC.len() as u64).read_to_end(&mut head))
        .with_context(|| format!("cannot read {}", path.display()))?;

    if head.starts_with(&OBJECT_MAGIC) || is_profile(path) {
        Ok(Kind::Profile)
    } else if head.starts_with(b"\x7fELF") {
        Ok(Kind::Symbols)
    } else {
        bail!(
            "{} is neither a profile (.usprof) nor an ELF file with debug symbols",
            path.display()
        )
    }
}

fn upload(args: &UploadArgs) -> Result<()> {
    let mut profiles = Vec::new();
    let mut elves = Vec::new();
    for path in &args.paths {
        match kind(path)? {
            Kind::Profile => profiles.push(path),
            Kind::Symbols => elves.push(path.clone()),
        }
    }

    if args.name.is_some() && profiles.len() != 1 {
        bail!(
            "--name names one profile, and {} were given",
            profiles.len()
        );
    }

    let for_symbols = [
        (args.service.is_some(), "--service"),
        (args.git_commit.is_some(), "--git-commit"),
        (args.no_git_commit, "--no-git-commit"),
        (args.no_strip, "--no-strip"),
        (args.force, "--force"),
    ];
    if let (true, Some((_, flag))) = (elves.is_empty(), for_symbols.iter().find(|(set, _)| *set)) {
        bail!("{flag} applies to debug symbols, and no ELF file was given");
    }

    let mut sent_profiles = Vec::new();
    if !profiles.is_empty() {
        let (server, token) = signed_in()?;
        let ca_file = ca_file();
        let org = match args.org.as_deref() {
            Some(org) if org.trim().parse::<i64>().is_err() => {
                let agent = http_agent(CONTROL_TIMEOUT, ca_file.as_deref())?;
                Some(resolve_org_id(
                    &fetch_projects(&agent, &server, &token)?,
                    org,
                )?)
            }
            Some(org) => org.trim().parse().ok(),
            None => None,
        };

        for path in profiles {
            let result = upload_file(
                &server,
                &token,
                ca_file.as_deref(),
                path,
                args.project.as_deref(),
                org,
                args.name.as_deref(),
            )?;
            if !args.json {
                print_profile(&result)?;
            }
            sent_profiles.push(result);
        }
    }

    let mut sent_symbols = SymbolsUploaded::default();
    if !elves.is_empty() {
        sent_symbols = symbols::upload(
            &elves,
            &SymbolOptions {
                project: args.project.clone(),
                service: args.service.clone(),
                git_commit: if args.no_git_commit {
                    None
                } else {
                    args.git_commit.clone().or_else(symbols::detect_git_commit)
                },
                whole: args.no_strip,
                force: args.force,
                quiet: args.json,
            },
        )?;
        if !args.json {
            super::print(&format!(
                "debug symbols: uploaded {}, skipped {} the server already has",
                sent_symbols.uploaded.len(),
                sent_symbols.skipped
            ))?;
        }
    }

    if args.json {
        super::print(&serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "profiles": sent_profiles,
            "symbols": sent_symbols,
        }))?)?;
    }

    Ok(())
}

fn print_profile(result: &UploadCaptureResult) -> Result<()> {
    let size = format_bytes(result.byte_len);
    let redacted = match result.redacted_count {
        0 => String::new(),
        1 => ", 1 sensitive value redacted".to_owned(),
        count => format!(", {count} sensitive values redacted"),
    };
    super::print(&format!(
        "Uploaded {} to {} ({size}{redacted})\nSession: {}",
        result.name, result.project_name, result.url
    ))?;
    Ok(())
}

/// Reads a capture and uploads it. `project` is a name or a numeric id, and
/// `name` defaults to the file's name.
pub fn upload_file(
    server: &Server,
    token: &str,
    ca_file: Option<&Path>,
    file: &Path,
    project: Option<&str>,
    org: Option<i64>,
    name: Option<&str>,
) -> Result<UploadCaptureResult> {
    let read = Profile::read(file)
        .with_context(|| format!("could not read capture {}", file.display()))?;
    if read.truncated {
        eprintln!(
            "warning: {} was cut short; uploading the complete part",
            file.display()
        );
    }

    let default_name = file.file_name().map_or_else(
        || file.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(default_name, str::to_owned);

    let (project_id, project) =
        project
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or((None, None), |raw| {
                raw.parse::<i64>()
                    .map_or_else(|_| (None, Some(raw.to_owned())), |id| (Some(id), None))
            });

    upload_capture(
        server,
        token,
        ca_file,
        read.profile.into_capture(),
        &UploadCaptureOptions {
            project_id,
            project,
            org_id: org,
            name,
        },
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable byte formatting needs only f64 precision"
)]
fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    }
}
