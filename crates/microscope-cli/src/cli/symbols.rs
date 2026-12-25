use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use microscope_cloud_wire::sha256_hex;
use microscope_cloud_wire::wire::Server;
use microscope_data::symbols::{
    BuildId, extract_build_id, has_debug_or_symtab, has_dwarf_sections,
    has_macho_unpacked_debug_map, read_object_build_id_from_file, strip_to_debug_elf,
};
use microscope_engine::credentials;
use serde::{Deserialize, Serialize};

use super::auth::http_agent;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CHECK_BATCH: usize = 128;
const MAX_BATCH_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;

/// How `microscope upload` sends debug symbols.
#[derive(Debug, Default)]
pub struct SymbolOptions {
    /// The project the symbols belong to, which a user token needs.
    pub project: Option<String>,
    pub service: Option<String>,
    pub git_commit: Option<String>,

    /// Send whole ELF files rather than only their debug sections.
    pub whole: bool,

    /// Replace symbols the server already has.
    pub force: bool,

    /// Print nothing as each file is sent.
    pub quiet: bool,
}

/// What an upload of debug symbols sent, and what the server already had.
#[derive(Debug, Default, Serialize)]
pub struct SymbolsUploaded {
    pub uploaded: Vec<UploadedSymbol>,
    pub skipped: usize,
}

#[derive(Debug, Serialize)]
pub struct UploadedSymbol {
    pub build_id: String,
    pub path: PathBuf,
    pub byte_len: i64,
    pub symbol_count: u32,
}

struct DiscoveredPath {
    path: PathBuf,
    build_id: BuildId,
    has_dwarf: bool,
}

struct PreparedSymbol {
    path: PathBuf,
    build_id: BuildId,
    has_dwarf: bool,
    unpacked_debug_map: bool,
    payload: Vec<u8>,
}

#[derive(Serialize)]
struct CheckCandidate {
    build_id: String,
    byte_len: u64,
    has_dwarf: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    replace: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<String>,
}

#[derive(Serialize)]
struct CheckRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    candidates: Vec<CheckCandidate>,
}

#[derive(Deserialize)]
struct MissingUpload {
    build_id: String,
    upload_id: i64,
    upload_url: String,
    #[serde(default, alias = "upload_headers", rename = "uploadHeaders")]
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct CheckResponse {
    present: Vec<String>,
    missing: Vec<MissingUpload>,
}

#[derive(Serialize)]
struct CommitRequest {
    upload_id: i64,
    build_id: String,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<String>,
}

#[derive(Deserialize)]
struct CommitResponse {
    build_id: String,
    symbol_count: u32,
    byte_len: i64,
}

/// The server and token symbols are sent with: the project upload token
/// in `MICROSCOPE_SYMBOL_TOKEN`, as a build machine holds, or the login.
fn upload_target() -> Result<(Server, String)> {
    let symbol_token = std::env::var("MICROSCOPE_SYMBOL_TOKEN")
        .ok()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty());
    let Some(token) = symbol_token else {
        return super::cloud::signed_in();
    };

    let server_raw = std::env::var(credentials::SERVER_ENV)
        .ok()
        .filter(|server| !server.trim().is_empty())
        .or_else(|| credentials::load().map(|saved| saved.server))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "MICROSCOPE_SYMBOL_TOKEN needs a server: set MICROSCOPE_SERVER, or run `microscope auth login`"
            )
        })?;
    let (server, _) = Server::parse(&server_raw).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((server, token))
}

struct UploadContext<'a> {
    control_agent: &'a ureq::Agent,
    ca_file: Option<&'a Path>,
    server: &'a Server,
    auth_header: &'a str,
    project: Option<&'a str>,
    service: Option<&'a str>,
    git_commit: Option<&'a str>,
    force: bool,
    quiet: bool,
}

fn upload_one_missing(
    ctx: &UploadContext<'_>,
    item: &MissingUpload,
    sym: &PreparedSymbol,
) -> Result<CommitResponse> {
    let put_url = if item.upload_url.starts_with('/') {
        ctx.server.url(&item.upload_url)
    } else {
        item.upload_url.clone()
    };

    let upload_agent =
        super::auth::http_agent_for_url(UPLOAD_TIMEOUT, ctx.ca_file, &put_url, ctx.server)?;
    let has_content_type = item
        .headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("content-type"));
    let mut put_req = upload_agent.put(&put_url);
    if !has_content_type {
        put_req = put_req.header("content-type", "application/octet-stream");
    }
    for (k, v) in &item.headers {
        put_req = put_req.header(k.as_str(), v.as_str());
    }
    let mut put_resp = put_req
        .send(sym.payload.as_slice())
        .with_context(|| format!("failed uploading {} ({})", sym.path.display(), sym.build_id))?;
    let put_status = put_resp.status().as_u16();
    if !(200..300).contains(&put_status) {
        let err_body = put_resp
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .unwrap_or_default();
        bail!(
            "bucket PUT failed for {} ({put_status}): {err_body}",
            sym.build_id
        );
    }

    let sha_hex = sha256_hex(&sym.payload);
    let commit_body = serde_json::to_vec(&CommitRequest {
        upload_id: item.upload_id,
        build_id: item.build_id.clone(),
        sha256: sha_hex,
        service_name: ctx.service.map(str::to_owned),
        git_commit: ctx.git_commit.map(str::to_owned),
    })?;
    let mut commit_resp = ctx
        .control_agent
        .post(ctx.server.url("/api/symbols/v1/commit"))
        .header("content-type", "application/json")
        .header("authorization", ctx.auth_header)
        .send(&commit_body)
        .with_context(|| format!("failed committing {}", sym.build_id))?;
    let commit_status = commit_resp.status().as_u16();
    let commit_text = commit_resp
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_to_string()
        .unwrap_or_default();
    if commit_status != 200 {
        bail!(
            "symbol commit failed for {} ({commit_status}): {commit_text}",
            sym.build_id
        );
    }
    serde_json::from_str(&commit_text).context("unexpected commit response")
}

fn flush_upload_batch(
    ctx: &UploadContext<'_>,
    batch: &mut BTreeMap<String, PreparedSymbol>,
    sent: &mut SymbolsUploaded,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let check_req = CheckRequest {
        project: ctx.project.map(str::to_owned),
        candidates: batch
            .values()
            .map(|item| CheckCandidate {
                build_id: item.build_id.as_str().to_owned(),
                byte_len: item.payload.len() as u64,
                has_dwarf: item.has_dwarf,
                replace: ctx.force,
                service_name: ctx.service.map(str::to_owned),
                git_commit: ctx.git_commit.map(str::to_owned),
            })
            .collect(),
    };
    let check_body = serde_json::to_vec(&check_req)?;
    let mut check_resp = ctx
        .control_agent
        .post(ctx.server.url("/api/symbols/v1/check"))
        .header("content-type", "application/json")
        .header("authorization", ctx.auth_header)
        .send(&check_body)
        .context("could not reach /api/symbols/v1/check")?;
    let status = check_resp.status().as_u16();
    let text = check_resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .unwrap_or_default();
    if status != 200 {
        let server_msg = super::cloud::extract_error(&text);
        if status == 400
            && ctx.project.is_none()
            && server_msg.to_ascii_lowercase().contains("project")
        {
            let projects = ctx
                .auth_header
                .strip_prefix("Bearer ")
                .filter(|tok| !tok.starts_with("msp_"))
                .and_then(|tok| {
                    super::cloud::fetch_projects(ctx.control_agent, ctx.server, tok).ok()
                });
            bail!(
                "{}",
                super::cloud::format_missing_project_error(None, projects.as_deref(), &server_msg)
            );
        }
        bail!("symbol check failed ({status}): {server_msg}");
    }
    let checked: CheckResponse =
        serde_json::from_str(&text).context("unexpected /api/symbols/v1/check response")?;

    sent.skipped += checked.present.len();
    for item in checked.missing {
        let Some(sym) = batch.get(&item.build_id) else {
            continue;
        };
        let committed = upload_one_missing(ctx, &item, sym)?;
        if !ctx.quiet {
            super::print(&format!(
                "uploaded {} ({}, {} bytes, {} symbols)",
                committed.build_id,
                sym.path.display(),
                committed.byte_len,
                committed.symbol_count
            ))?;
        }
        sent.uploaded.push(UploadedSymbol {
            build_id: committed.build_id,
            path: sym.path.clone(),
            byte_len: committed.byte_len,
            symbol_count: committed.symbol_count,
        });
    }
    batch.clear();
    Ok(())
}

/// Uploads the debug symbols of the ELF files at `paths` and in the
/// directories among them. Without a commit in `options`, the current
/// repository's is sent.
pub fn upload(paths: &[PathBuf], options: &SymbolOptions) -> Result<SymbolsUploaded> {
    let (server, token) = upload_target()?;

    let discovered = discover_symbol_paths(paths)?;
    if discovered.is_empty() {
        bail!("no ELF or Mach-O files with build IDs / LC_UUID and debug/symbol tables found");
    }

    let ca_file = super::cloud::ca_file();
    let control_agent = http_agent(CONTROL_TIMEOUT, ca_file.as_deref())?;
    let auth_header = format!("Bearer {}", token.trim());

    let ctx = UploadContext {
        control_agent: &control_agent,
        ca_file: ca_file.as_deref(),
        server: &server,
        auth_header: &auth_header,
        project: options.project.as_deref(),
        service: options.service.as_deref(),
        git_commit: options.git_commit.as_deref(),
        force: options.force,
        quiet: options.quiet,
    };

    let mut sent = SymbolsUploaded::default();
    let mut batch: BTreeMap<String, PreparedSymbol> = BTreeMap::new();
    let mut batch_bytes = 0_usize;

    for item in discovered.into_values() {
        let prepared = prepare_discovered_symbol(&item, !options.whole)?;
        if prepared.unpacked_debug_map && !options.quiet {
            eprintln!(
                "warning: {} has unpacked N_OSO debug-map references without embedded DWARF or a sibling .dSYM; \
                 build with `split-debuginfo = \"packed\"` or run `dsymutil {}` and upload the .dSYM for full line/inline info",
                item.path.display(),
                item.path.display(),
            );
        }
        let next_bytes = prepared.payload.len();
        if !batch.is_empty()
            && (batch.len() >= MAX_CHECK_BATCH
                || batch_bytes.saturating_add(next_bytes) > MAX_BATCH_PAYLOAD_BYTES)
        {
            flush_upload_batch(&ctx, &mut batch, &mut sent)?;
            batch_bytes = 0;
        }
        batch_bytes = batch_bytes.saturating_add(next_bytes);
        batch.insert(prepared.build_id.as_str().to_owned(), prepared);
    }
    flush_upload_batch(&ctx, &mut batch, &mut sent)?;

    Ok(sent)
}

fn prepare_discovered_symbol(item: &DiscoveredPath, strip: bool) -> Result<PreparedSymbol> {
    let raw = fs::read(&item.path)
        .with_context(|| format!("failed to read {} during upload", item.path.display()))?;
    let build_id = extract_build_id(&raw).with_context(|| {
        format!(
            "{} no longer contains a valid GNU build ID or Mach-O LC_UUID",
            item.path.display()
        )
    })?;
    if build_id != item.build_id {
        bail!(
            "{} changed on disk (build ID {} != discovered {})",
            item.path.display(),
            build_id,
            item.build_id
        );
    }
    if !has_debug_or_symtab(&raw) {
        bail!(
            "{} no longer contains debug or symbol sections",
            item.path.display()
        );
    }
    let has_dwarf = has_dwarf_sections(&raw);
    let unpacked_debug_map = has_macho_unpacked_debug_map(&raw);
    let is_elf = raw.starts_with(b"\x7fELF");
    let payload = if strip && is_elf {
        strip_to_debug_elf(&raw).with_context(|| {
            format!(
                "failed to strip executable sections from {}; pass --no-strip to upload the unstripped binary",
                item.path.display()
            )
        })?
    } else {
        raw
    };
    Ok(PreparedSymbol {
        path: item.path.clone(),
        build_id,
        has_dwarf,
        unpacked_debug_map,
        payload,
    })
}

fn discover_symbol_paths(paths: &[PathBuf]) -> Result<BTreeMap<String, DiscoveredPath>> {
    let mut files = Vec::new();
    for path in paths {
        collect_files(path, &mut files)?;
        // If the caller named a Mach-O binary directly and a sibling `<bin>.dSYM`
        // bundle exists beside it, include its DWARF payloads automatically so
        // the richer `.dSYM` wins deduplication by matching `LC_UUID`.
        let mut dsym_os = path.as_os_str().to_os_string();
        dsym_os.push(".dSYM");
        let sibling_dsym = PathBuf::from(dsym_os);
        if sibling_dsym.is_dir() {
            let dwarf_dir = sibling_dsym.join("Contents/Resources/DWARF");
            if dwarf_dir.is_dir() {
                collect_files(&dwarf_dir, &mut files)?;
            }
        }
    }

    let mut by_build_id: BTreeMap<String, DiscoveredPath> = BTreeMap::new();
    for path in files {
        let Ok(Some(build_id)) = read_object_build_id_from_file(&path) else {
            continue;
        };
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        if !has_debug_or_symtab(&raw) {
            continue;
        }
        let has_dwarf = has_dwarf_sections(&raw);
        let key = build_id.as_str().to_owned();
        let replace = by_build_id
            .get(&key)
            .is_none_or(|prev| has_dwarf && !prev.has_dwarf);
        if !replace {
            continue;
        }
        by_build_id.insert(
            key,
            DiscoveredPath {
                path,
                build_id,
                has_dwarf,
            },
        );
    }

    Ok(by_build_id)
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(path)
            .with_context(|| format!("cannot read directory {}", path.display()))?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        entries.sort();
        for entry in entries {
            if let Ok(m) = fs::symlink_metadata(&entry) {
                if m.is_file() {
                    out.push(entry);
                } else if m.is_dir() {
                    collect_files(&entry, out)?;
                }
            }
        }
    }
    Ok(())
}

pub fn detect_git_commit() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?;
    let trimmed = sha.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_discovered_symbol_fails_when_file_removed_or_changed() {
        let dir =
            std::env::temp_dir().join(format!("microscope-cli-sym-prep-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let missing = dir.join("gone.elf");
        let bid = BuildId::parse("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
        let err = prepare_discovered_symbol(
            &DiscoveredPath {
                path: missing,
                build_id: bid.clone(),
                has_dwarf: true,
            },
            true,
        )
        .err()
        .expect("removed file must return an error");
        assert!(err.to_string().contains("failed to read"), "{err:#}");

        let changed = dir.join("changed.elf");
        std::fs::write(&changed, b"not an elf").unwrap();
        let err2 = prepare_discovered_symbol(
            &DiscoveredPath {
                path: changed,
                build_id: bid,
                has_dwarf: true,
            },
            true,
        )
        .err()
        .expect("modified non-ELF file must return an error");
        assert!(err2.to_string().contains("GNU build ID"), "{err2:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn discover_symbol_paths_finds_macho_and_prefers_sibling_dsym() {
        let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/macho");
        let dsym_bin = fixture_dir.join("clang-c-o0-dsym");
        assert!(
            dsym_bin.is_file(),
            "missing Mach-O fixture {}; run `just build-test-programs`",
            dsym_bin.display()
        );

        let discovered = discover_symbol_paths(&[dsym_bin]).expect("discover Mach-O + dSYM");
        assert_eq!(discovered.len(), 1);
        let item = discovered.values().next().expect("discovered item");
        assert!(item.has_dwarf, "sibling .dSYM DWARF payload must win");
        assert!(
            item.path.to_string_lossy().contains(".dSYM"),
            "expected .dSYM payload path, got {}",
            item.path.display()
        );

        let prepared = prepare_discovered_symbol(item, true).expect("prepare Mach-O dSYM");
        assert!(prepared.has_dwarf);
        assert!(!prepared.unpacked_debug_map);
        assert!(!prepared.payload.is_empty());

        // Unpacked N_OSO-only binary without sibling .dSYM should be flagged.
        let oso_bin = fixture_dir.join("clang-c-o0");
        if oso_bin.is_file() {
            let oso_discovered =
                discover_symbol_paths(&[oso_bin]).expect("discover unpacked N_OSO Mach-O");
            let oso_item = oso_discovered.values().next().expect("oso item");
            let oso_prepared =
                prepare_discovered_symbol(oso_item, true).expect("prepare unpacked N_OSO");
            assert!(!oso_prepared.has_dwarf);
            assert!(oso_prepared.unpacked_debug_map);
        }
    }
}
