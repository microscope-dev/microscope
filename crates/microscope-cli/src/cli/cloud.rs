use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use microscope_cloud_wire::sha256_hex;
use microscope_cloud_wire::wire::{SanitizerPolicyDirective, Server};
use microscope_data::capture::{Capture, file::write as write_capture};
use microscope_engine::credentials::{self, Credentials};
use microscope_engine::sanitize::{Sanitizer, sanitize_capture};
use serde::{Deserialize, Serialize};

use super::auth::http_agent;

pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Deserialize)]
pub struct OrgRef {
    pub id: i64,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiProject {
    pub id: i64,
    pub name: String,
    pub org: Option<OrgRef>,
    #[serde(default)]
    pub is_unassigned: bool,
}

impl ApiProject {
    #[must_use]
    pub fn org_id(&self) -> Option<i64> {
        self.org.as_ref().map(|o| o.id)
    }
}

#[derive(Debug, Clone)]
pub struct UploadCaptureOptions {
    pub project_id: Option<i64>,
    pub project: Option<String>,
    pub org_id: Option<i64>,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadCaptureResult {
    pub capture_id: i64,
    pub session_id: i64,
    pub url: String,
    pub org_id: i64,
    pub project_id: i64,
    pub project_name: String,
    pub name: String,
    pub byte_len: i64,
    pub expires_at: i64,
    pub redacted_count: u64,
}

#[derive(Serialize)]
struct PolicyRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    org_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyResponse {
    project_id: i64,
    project_name: String,
    max_bytes: usize,
    sanitizer: SanitizerPolicyDirective,
}

#[derive(Serialize)]
struct InitRequest<'a> {
    project_id: i64,
    name: &'a str,
    byte_len: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitResponse {
    upload_id: i64,
    upload_url: String,
    #[serde(default, rename = "uploadHeaders")]
    headers: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize)]
struct CommitRequest<'a> {
    upload_id: i64,
    sha256: &'a str,
    name: &'a str,
}

/// The server and token every command talks to: `MICROSCOPE_SERVER` and
/// `MICROSCOPE_TOKEN`, or what `microscope auth login` saved.
pub fn signed_in() -> Result<(Server, String)> {
    let env_server = std::env::var(credentials::SERVER_ENV).ok();
    let env_token = std::env::var(credentials::TOKEN_ENV).ok();
    let saved = credentials::load();
    signed_in_with(env_server.as_deref(), env_token.as_deref(), saved.as_ref())
}

/// Extra PEM root certificates for the server, from `MICROSCOPE_CA_FILE`.
pub fn ca_file() -> Option<std::path::PathBuf> {
    std::env::var_os("MICROSCOPE_CA_FILE")
        .filter(|path| !path.is_empty())
        .map(Into::into)
}

/// A saved token is sent only to the server it was saved for.
fn signed_in_with(
    env_server: Option<&str>,
    env_token: Option<&str>,
    saved: Option<&Credentials>,
) -> Result<(Server, String)> {
    fn given(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|value| !value.is_empty())
    }

    let server_raw = given(env_server)
        .or_else(|| saved.map(|saved| saved.server.as_str()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "not signed in: run `microscope auth login`, or set MICROSCOPE_SERVER and MICROSCOPE_TOKEN"
            )
        })?;
    let (server, _) = Server::parse(server_raw).map_err(|e| anyhow::anyhow!("{e}"))?;

    let origin = credentials::normalize_origin(server_raw);
    let saved_token = saved
        .filter(|saved| credentials::normalize_origin(&saved.server) == origin)
        .map(|saved| saved.token.as_str());

    let token = given(env_token).or(saved_token).ok_or_else(|| {
        if saved.is_some() {
            anyhow::anyhow!(
                "the saved login is for another server than MICROSCOPE_SERVER; run `microscope auth login --server {server_raw}`, or set MICROSCOPE_TOKEN"
            )
        } else {
            anyhow::anyhow!("not signed in: run `microscope auth login`, or set MICROSCOPE_TOKEN")
        }
    })?;

    Ok((server, token.to_owned()))
}

/// The id of the organization `raw` names, by numeric id or by the name
/// of an organization of the projects the account can read.
pub fn resolve_org_id(projects: &[ApiProject], raw: &str) -> Result<i64> {
    let raw = raw.trim();
    if let Ok(id) = raw.parse::<i64>() {
        return Ok(id);
    }

    let mut ids: Vec<i64> = projects
        .iter()
        .filter_map(|project| project.org.as_ref())
        .filter(|org| {
            org.name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(raw))
        })
        .map(|org| org.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();

    match ids.as_slice() {
        [only] => Ok(*only),
        [] => bail!("no readable organization named {raw:?}"),
        _ => bail!("multiple organizations are named {raw:?}; pass its numeric id"),
    }
}

pub fn fetch_projects(
    agent: &ureq::Agent,
    server: &Server,
    token: &str,
) -> Result<Vec<ApiProject>> {
    let mut resp = agent
        .get(server.url("/api/projects"))
        .header("authorization", &format!("Bearer {token}"))
        .header("accept-encoding", "gzip")
        .call()
        .context("could not fetch projects")?;
    let status = resp.status().as_u16();
    if status != 200 {
        let text = read_body(&mut resp, 1024 * 1024);
        bail!(
            "could not list projects ({status}): {}",
            extract_error(&text)
        );
    }
    let text = read_body_checked(&mut resp, 1024 * 1024)
        .context("could not decode /api/projects response")?;
    serde_json::from_str(&text).context("unexpected /api/projects response")
}

/// The id of the project `name_or_id` names. `org_id` tells apart projects
/// of one name in several organizations.
pub fn resolve_project_id(
    agent: &ureq::Agent,
    server: &Server,
    token: &str,
    org_id: Option<i64>,
    name_or_id: &str,
) -> Result<i64> {
    let name = name_or_id.trim();
    if let Ok(id) = name.parse::<i64>() {
        return Ok(id);
    }

    let matches: Vec<i64> = fetch_projects(agent, server, token)?
        .iter()
        .filter(|project| {
            project.name.eq_ignore_ascii_case(name)
                && org_id.is_none_or(|org| project.org_id() == Some(org))
        })
        .map(|project| project.id)
        .collect();

    match matches.as_slice() {
        [only] => Ok(*only),
        [] => bail!("no readable project named {name:?}"),
        _ => bail!("multiple projects match {name:?}; pass --org or the project's numeric id"),
    }
}

pub fn build_sanitizer(policy: &SanitizerPolicyDirective, project_name: &str) -> Result<Sanitizer> {
    microscope_engine::sanitize::build_project_sanitizer(
        policy,
        project_name,
        b"microscope-workstation-local",
    )
    .map_err(|e| anyhow::anyhow!("server sanitizer policy: {e}"))
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential 4-step upload protocol (policy, init, PUT, commit)"
)]
pub fn upload_capture(
    server: &Server,
    token: &str,
    ca_file: Option<&Path>,
    capture: Capture,
    opts: &UploadCaptureOptions,
) -> Result<UploadCaptureResult> {
    let control = http_agent(CONTROL_TIMEOUT, ca_file)?;

    let policy_body = serde_json::to_vec(&PolicyRequest {
        project_id: opts.project_id,
        project: opts.project.as_deref(),
        org_id: opts.org_id,
    })?;
    let mut policy_resp = control
        .post(server.url("/api/captures/v1/policy"))
        .header("authorization", &format!("Bearer {token}"))
        .header("content-type", "application/json")
        .send(&policy_body)
        .context("could not fetch project sanitizer policy")?;
    let status = policy_resp.status().as_u16();
    let policy_text = read_body(&mut policy_resp, 256 * 1024);
    if status != 200 {
        let server_msg = extract_error(&policy_text);
        if status == 400 && opts.project.is_none() && opts.project_id.is_none() {
            let projects = fetch_projects(&control, server, token).ok();
            bail!(
                "{}",
                format_missing_project_error(opts.org_id, projects.as_deref(), &server_msg)
            );
        }
        bail!("cannot upload to target project ({status}): {server_msg}");
    }
    let policy: PolicyResponse = serde_json::from_str(&policy_text)
        .context("unexpected /api/captures/v1/policy response")?;

    let sanitizer = build_sanitizer(&policy.sanitizer, &policy.project_name)?;
    let cleaned = sanitize_capture(capture, &sanitizer);
    let local_redacted = cleaned.total_fired();

    let mut encoded = Vec::new();
    write_capture(&cleaned.capture, &mut encoded).context("could not encode sanitized capture")?;
    if encoded.len() > policy.max_bytes {
        bail!(
            "capture is {} bytes, exceeding server limit of {} bytes",
            encoded.len(),
            policy.max_bytes
        );
    }

    let sha256 = sha256_hex(&encoded);
    let byte_len = i64::try_from(encoded.len()).context("capture size overflow")?;

    let init_body = serde_json::to_vec(&InitRequest {
        project_id: policy.project_id,
        name: &opts.name,
        byte_len,
    })?;
    let mut init_resp = control
        .post(server.url("/api/captures/v1/init"))
        .header("authorization", &format!("Bearer {token}"))
        .header("content-type", "application/json")
        .send(&init_body)
        .context("could not initialize capture upload")?;
    let status = init_resp.status().as_u16();
    let init_text = read_body(&mut init_resp, 64 * 1024);
    if status != 200 {
        bail!(
            "upload init failed ({status}): {}",
            extract_error(&init_text)
        );
    }
    let init: InitResponse =
        serde_json::from_str(&init_text).context("unexpected /api/captures/v1/init response")?;

    let put_url = if init.upload_url.starts_with('/') {
        server.url(&init.upload_url)
    } else {
        init.upload_url
    };
    let uploader = super::auth::http_agent_for_url(UPLOAD_TIMEOUT, ca_file, &put_url, server)?;
    let has_content_type = init
        .headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("content-type"));
    let mut put_req = uploader.put(&put_url);
    if !has_content_type {
        put_req = put_req.header("content-type", "application/octet-stream");
    }
    for (k, v) in &init.headers {
        put_req = put_req.header(k.as_str(), v.as_str());
    }
    let mut put_resp = put_req
        .send(&encoded[..])
        .context("could not upload capture bytes")?;
    let put_status = put_resp.status().as_u16();
    if !(200..300).contains(&put_status) {
        let put_text = read_body(&mut put_resp, 64 * 1024);
        bail!(
            "capture upload PUT failed ({put_status}): {}",
            extract_error(&put_text)
        );
    }

    let commit_body = serde_json::to_vec(&CommitRequest {
        upload_id: init.upload_id,
        sha256: &sha256,
        name: &opts.name,
    })?;
    let mut commit_resp = control
        .post(server.url("/api/captures/v1/commit"))
        .header("authorization", &format!("Bearer {token}"))
        .header("content-type", "application/json")
        .send(&commit_body)
        .context("could not commit capture upload")?;
    let status = commit_resp.status().as_u16();
    let commit_text = read_body(&mut commit_resp, 64 * 1024);
    if status != 200 && status != 201 {
        bail!(
            "capture commit failed ({status}): {}",
            extract_error(&commit_text)
        );
    }
    let mut result: UploadCaptureResult = serde_json::from_str(&commit_text)
        .context("unexpected /api/captures/v1/commit response")?;
    if result.url.starts_with('/') {
        result.url = server.url(&result.url);
    }
    result.redacted_count = result.redacted_count.max(local_redacted);
    Ok(result)
}

pub fn get_json_authed(
    agent: &ureq::Agent,
    server: &Server,
    token: &str,
    path: &str,
) -> Result<serde_json::Value> {
    let mut resp = agent
        .get(server.url(path))
        .header("authorization", &format!("Bearer {token}"))
        .header("accept-encoding", "gzip")
        .call()
        .with_context(|| format!("request to {path} failed"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        let text = read_body(&mut resp, 32 * 1024 * 1024);
        bail!("{path} failed ({status}): {}", extract_error(&text));
    }
    let text = read_body_checked(&mut resp, 32 * 1024 * 1024)
        .with_context(|| format!("could not decode response from {path}"))?;
    serde_json::from_str(&text).with_context(|| format!("unexpected JSON from {path}"))
}

pub fn post_json_authed(
    agent: &ureq::Agent,
    server: &Server,
    token: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(body)?;
    let mut resp = agent
        .post(server.url(path))
        .header("authorization", &format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept-encoding", "gzip")
        .send(&payload)
        .with_context(|| format!("request to {path} failed"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        let text = read_body(&mut resp, 32 * 1024 * 1024);
        bail!("{path} failed ({status}): {}", extract_error(&text));
    }
    let text = read_body_checked(&mut resp, 32 * 1024 * 1024)
        .with_context(|| format!("could not decode response from {path}"))?;
    serde_json::from_str(&text).with_context(|| format!("unexpected JSON from {path}"))
}

pub fn is_gzip_encoded(resp: &ureq::http::Response<ureq::Body>) -> bool {
    resp.headers()
        .get_all("content-encoding")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|token| {
            let trimmed = token.trim();
            trimmed.eq_ignore_ascii_case("gzip") || trimmed.eq_ignore_ascii_case("x-gzip")
        })
}

fn decode_body_bytes(raw: &[u8], gzip: bool, limit: u64) -> Result<String> {
    use std::io::Read as _;

    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    if !gzip {
        if raw.len() > cap {
            bail!("response body exceeded {limit} byte limit");
        }
        return Ok(String::from_utf8_lossy(raw).into_owned());
    }
    let mut decoder = flate2::read::GzDecoder::new(raw).take(limit.saturating_add(1));
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .context("corrupt gzip response body")?;
    if out.len() > cap {
        bail!("decompressed gzip response exceeded {limit} byte limit");
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub fn read_body_checked(
    resp: &mut ureq::http::Response<ureq::Body>,
    limit: u64,
) -> Result<String> {
    let gzip = is_gzip_encoded(resp);
    let raw = resp
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .context("could not read response body")?;
    decode_body_bytes(&raw, gzip, limit)
}

fn read_body(resp: &mut ureq::http::Response<ureq::Body>, limit: u64) -> String {
    read_body_checked(resp, limit).unwrap_or_default()
}

pub fn format_missing_project_error(
    org_id: Option<i64>,
    projects: Option<&[ApiProject]>,
    server_error: &str,
) -> String {
    let mut visible: Vec<&ApiProject> = projects
        .unwrap_or_default()
        .iter()
        .filter(|p| !p.is_unassigned && org_id.is_none_or(|oid| p.org_id() == Some(oid)))
        .collect();
    if visible.is_empty() {
        return format!(
            "--project is required ({server_error}); pass --project <NAME|ID> or run `microscope profile dimensions` to list projects"
        );
    }

    let mut name_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for project in &visible {
        *name_counts
            .entry(project.name.to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    visible.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut labels = Vec::with_capacity(visible.len());
    for project in visible.iter().take(12) {
        let duplicate = name_counts
            .get(&project.name.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
            > 1;
        if duplicate {
            let org_label = project
                .org
                .as_ref()
                .and_then(|o| o.name.as_deref())
                .map_or_else(|| format!("id {}", project.id), |o| format!("org {o}"));
            labels.push(format!("{} ({org_label})", project.name));
        } else {
            labels.push(project.name.clone());
        }
    }
    let more = if visible.len() > labels.len() {
        format!(", and {} more", visible.len() - labels.len())
    } else {
        String::new()
    };
    format!(
        "--project is required: pass --project <NAME|ID> (available projects: {}{more}; or run `microscope profile dimensions` to list projects)",
        labels.join(", ")
    )
}

pub fn extract_error(text: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
        && let Some(msg) = val.get("error").and_then(serde_json::Value::as_str)
    {
        return msg.to_owned();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty response".to_owned()
    } else {
        trimmed.chars().take(240).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_token_is_sent_only_to_the_server_it_was_saved_for() {
        let saved = Credentials {
            server: "https://app.microscope.dev".to_owned(),
            token: "msu_saved".to_owned(),
            username: None,
            email: None,
        };

        let (_, token) = signed_in_with(None, None, Some(&saved)).unwrap();
        assert_eq!(token, "msu_saved");

        let (_, token) =
            signed_in_with(Some("https://APP.MICROSCOPE.DEV/"), None, Some(&saved)).unwrap();
        assert_eq!(token, "msu_saved");

        let other = signed_in_with(Some("https://other.example.com"), None, Some(&saved));
        assert!(
            other.unwrap_err().to_string().contains("another server"),
            "a saved token must not reach another server"
        );

        let (server, token) = signed_in_with(
            Some("https://other.example.com"),
            Some("msu_env"),
            Some(&saved),
        )
        .unwrap();
        assert_eq!(server.origin(), "https://other.example.com");
        assert_eq!(token, "msu_env");

        assert!(signed_in_with(None, Some("msu_env"), None).is_err());
    }

    #[test]
    fn missing_project_error_names_flag_and_lists_available_projects() {
        let projects = vec![
            ApiProject {
                id: 1,
                name: "Unassigned".to_owned(),
                org: Some(OrgRef {
                    id: 10,
                    name: Some("Acme".to_owned()),
                }),
                is_unassigned: true,
            },
            ApiProject {
                id: 2,
                name: "services".to_owned(),
                org: Some(OrgRef {
                    id: 10,
                    name: Some("Acme".to_owned()),
                }),
                is_unassigned: false,
            },
            ApiProject {
                id: 3,
                name: "checkout".to_owned(),
                org: Some(OrgRef {
                    id: 10,
                    name: Some("Acme".to_owned()),
                }),
                is_unassigned: false,
            },
        ];

        let msg = format_missing_project_error(
            None,
            Some(&projects),
            "project or project_id is required",
        );
        assert!(msg.contains("--project"), "{msg}");
        assert!(msg.contains("checkout, services"), "{msg}");
        assert!(!msg.contains("Unassigned"), "{msg}");
        assert!(msg.contains("microscope profile dimensions"), "{msg}");

        let dup = vec![
            ApiProject {
                id: 2,
                name: "api".to_owned(),
                org: Some(OrgRef {
                    id: 10,
                    name: Some("Acme".to_owned()),
                }),
                is_unassigned: false,
            },
            ApiProject {
                id: 3,
                name: "api".to_owned(),
                org: Some(OrgRef {
                    id: 20,
                    name: Some("Beta".to_owned()),
                }),
                is_unassigned: false,
            },
        ];
        let dup_msg =
            format_missing_project_error(None, Some(&dup), "project or project_id is required");
        assert!(dup_msg.contains("api (org Acme)"), "{dup_msg}");
        assert!(dup_msg.contains("api (org Beta)"), "{dup_msg}");

        let fallback =
            format_missing_project_error(None, None, "project or project_id is required");
        assert!(fallback.contains("--project"), "{fallback}");
        assert!(
            fallback.contains("microscope profile dimensions"),
            "{fallback}"
        );
    }

    #[test]
    fn decode_body_bytes_handles_plain_gzip_corrupt_and_size_limit() {
        use std::io::Write as _;

        let payload = r#"{"ok":true,"data":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        assert_eq!(
            decode_body_bytes(payload.as_bytes(), false, 1024).unwrap(),
            payload
        );
        assert!(decode_body_bytes(payload.as_bytes(), false, 10).is_err());

        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(payload.as_bytes()).expect("gzip write");
        let gz = enc.finish().expect("gzip finish");

        assert_eq!(decode_body_bytes(&gz, true, 1024).unwrap(), payload);
        assert!(
            decode_body_bytes(&gz, true, 10)
                .unwrap_err()
                .to_string()
                .contains("exceeded 10 byte limit")
        );
        assert!(
            decode_body_bytes(b"not-valid-gzip", true, 1024)
                .unwrap_err()
                .to_string()
                .contains("corrupt gzip")
        );
    }
}
