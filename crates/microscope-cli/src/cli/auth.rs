use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};
use microscope_cloud_wire::wire::Server;
use microscope_engine::credentials::{self, Credentials};
use serde::{Deserialize, Serialize};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SERVER: &str = "https://microscope.dev";

const AUTH_EXAMPLES: &str = "\
Examples:
  microscope auth login
  microscope auth login --server https://microscope.example.com --no-browser
  microscope auth status --json
  microscope auth logout

Every command that talks to a server uses this login, or MICROSCOPE_SERVER
and MICROSCOPE_TOKEN where they are set. MICROSCOPE_CA_FILE names extra PEM
root certificates for the server.";

/// Signs in to a Microscope server, signs out, or shows the account.
#[derive(Args)]
#[command(after_help = AUTH_EXAMPLES)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Sign in to a Microscope server and save the login.
    #[command(
        after_help = "Example:\n  microscope auth login --server https://microscope.example.com"
    )]
    Login(LoginArgs),

    /// Revoke the login's token and forget it.
    #[command(after_help = "Example:\n  microscope auth logout")]
    Logout,

    /// Show the server and account you are signed in to. Makes no network request.
    /// Exits 1 when not signed in.
    #[command(after_help = "Example:\n  microscope auth status --json")]
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub struct LoginArgs {
    /// The server to sign in to. `MICROSCOPE_SERVER`, or
    /// <https://microscope.dev>, by default.
    #[arg(long, value_name = "URL")]
    pub server: Option<String>,

    /// Sign in with this personal API token (msu_...) instead of in a
    /// browser. `MICROSCOPE_TOKEN` does the same and stays out of the
    /// shell's history.
    #[arg(long, value_name = "TOKEN")]
    pub token: Option<String>,

    /// Print the link to approve the login at without opening a browser.
    #[arg(long)]
    pub no_browser: bool,
}

#[derive(Serialize)]
struct StartRequest {
    label: String,
}

#[derive(Deserialize)]
struct StartResponse {
    poll_token: String,
    user_code: String,
    verify_url: String,
    expires_in_secs: u64,
    poll_interval_ms: u64,
}

#[derive(Serialize)]
struct PollRequest<'a> {
    poll_token: &'a str,
}

#[derive(Deserialize)]
struct PollResponse {
    status: String,
    token: Option<String>,
    username: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct MeResponse {
    username: String,
    email: String,
}

pub fn run(args: &AuthArgs) -> ExitCode {
    let result = match &args.command {
        AuthCommand::Login(login_args) => login(login_args).map(|()| true),
        AuthCommand::Logout => logout().map(|()| true),
        AuthCommand::Status { json } => status(*json),
    };

    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => super::failed(&error),
    }
}

/// Reports the login in use, and whether there is one.
fn status(json: bool) -> Result<bool> {
    let signed_in = super::cloud::signed_in().ok();
    let saved = credentials::load().filter(|saved| {
        signed_in.as_ref().is_some_and(|(server, token)| {
            credentials::normalize_origin(&saved.server)
                == credentials::normalize_origin(server.origin())
                && saved.token == *token
        })
    });

    let server = signed_in.as_ref().map(|(server, _)| server.origin());
    let username = saved.as_ref().and_then(|saved| saved.username.as_deref());
    let email = saved.as_ref().and_then(|saved| saved.email.as_deref());

    if json {
        super::print(&serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "signed_in": signed_in.is_some(),
            "server": server,
            "username": username,
            "email": email,
            "source": signed_in.as_ref().map(|_| {
                if saved.is_some() { "login" } else { "environment" }
            }),
        }))?)?;
        return Ok(signed_in.is_some());
    }

    let Some(server) = server else {
        eprintln!("not signed in; run `microscope auth login`");
        return Ok(false);
    };

    super::print(&match (username, email) {
        (Some(user), Some(email)) => format!("{user} <{email}> ({server})"),
        (Some(user), None) => format!("{user} ({server})"),
        _ if saved.is_some() => format!("signed in ({server})"),
        _ => format!("signed in with MICROSCOPE_TOKEN ({server})"),
    })?;
    Ok(true)
}

pub fn http_agent(timeout: Duration, ca_file: Option<&Path>) -> Result<ureq::Agent> {
    let builder = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(format!("microscope-cli/{}", env!("CARGO_PKG_VERSION")))
        .tls_config(microscope_cloud_wire::tls_config(ca_file)?);
    Ok(builder.build().new_agent())
}

pub fn http_agent_for_url(
    timeout: Duration,
    ca_file: Option<&Path>,
    url: &str,
    server: &Server,
) -> Result<ureq::Agent> {
    if !url.starts_with('/') {
        let origin = url.split_once("://").map_or_else(
            || url.to_owned(),
            |(scheme, rest)| {
                let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
                format!("{scheme}://{authority}")
            },
        );
        Server::parse(&origin)
            .with_context(|| format!("refusing insecure upload URL: {origin}"))?;
    }
    let same_origin = url.starts_with('/')
        || credentials::normalize_origin(url)
            .starts_with(&credentials::normalize_origin(server.origin()));
    http_agent(timeout, same_origin.then_some(ca_file).flatten())
}

fn login(args: &LoginArgs) -> Result<()> {
    let env_server = std::env::var(credentials::SERVER_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty());
    let server_raw = args
        .server
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .or(env_server.as_deref())
        .unwrap_or(DEFAULT_SERVER);
    let (server, _) = Server::parse(server_raw).map_err(|e| anyhow::anyhow!("{e}"))?;
    let agent = http_agent(LOGIN_TIMEOUT, super::cloud::ca_file().as_deref())?;

    let env_token = std::env::var(credentials::TOKEN_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty());
    let env_token_for_origin = match env_server.as_deref() {
        Some(env_srv)
            if credentials::normalize_origin(env_srv)
                != credentials::normalize_origin(server_raw) =>
        {
            None
        }
        _ => env_token.as_deref(),
    };
    if let Some(token) = args
        .token
        .as_deref()
        .or(env_token_for_origin)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return login_with_token(&agent, &server, token);
    }

    login_via_browser(&agent, &server, args.no_browser)
}

fn login_with_token(agent: &ureq::Agent, server: &Server, token: &str) -> Result<()> {
    let mut resp = agent
        .get(server.url("/api/cli/whoami"))
        .header("authorization", &format!("Bearer {token}"))
        .call()
        .context("could not reach server to verify token")?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .unwrap_or_default();
    if status != 200 {
        bail!("server rejected token ({status}): {text}");
    }
    let me: MeResponse =
        serde_json::from_str(&text).context("unexpected /api/cli/whoami response")?;
    let path = credentials::save(&Credentials {
        server: server.origin().to_owned(),
        token: token.to_owned(),
        username: Some(me.username.clone()),
        email: Some(me.email.clone()),
    })?;
    println!(
        "Logged in as {} <{}> on {} (saved to {})",
        me.username,
        me.email,
        server.origin(),
        path.display()
    );
    Ok(())
}

fn resolve_verify_url(server: &Server, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        bail!("server returned an invalid login verification URL");
    }
    if trimmed.starts_with('/') {
        return Ok(server.url(trimmed));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        bail!("refusing non-HTTP login verification URL: {trimmed}");
    };
    if !matches!(scheme, "https" | "http") {
        bail!("refusing non-HTTP login verification URL scheme: {scheme}");
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let origin = format!("{scheme}://{authority}");
    Server::parse(&origin)
        .with_context(|| format!("refusing insecure login verification URL: {origin}"))?;
    Ok(trimmed.to_owned())
}

fn login_via_browser(agent: &ureq::Agent, server: &Server, no_browser: bool) -> Result<()> {
    let hostname =
        microscope_engine::backend::hostname().unwrap_or_else(|| "workstation".to_owned());
    let start_body = serde_json::to_vec(&StartRequest { label: hostname })?;
    let mut start_resp = agent
        .post(server.url("/api/cli/login/start"))
        .header("content-type", "application/json")
        .send(&start_body)
        .context("could not start CLI login")?;
    let status = start_resp.status().as_u16();
    let start_text = start_resp
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .unwrap_or_default();
    if status != 200 && status != 201 {
        bail!("server refused login start ({status}): {start_text}");
    }
    let started: StartResponse =
        serde_json::from_str(&start_text).context("unexpected login start response")?;

    let verify_url = resolve_verify_url(server, &started.verify_url)?;
    eprintln!("Open this URL in your browser to approve CLI sign-in:");
    eprintln!("  {verify_url}");
    eprintln!("Confirmation code: {}", started.user_code);

    if !no_browser {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener)
            .arg(&verify_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    let deadline = Instant::now() + Duration::from_secs(started.expires_in_secs.clamp(30, 900));
    let interval = Duration::from_millis(started.poll_interval_ms.clamp(250, 5_000));
    let poll_body = serde_json::to_vec(&PollRequest {
        poll_token: &started.poll_token,
    })?;

    loop {
        if Instant::now() >= deadline {
            bail!("login timed out before approval");
        }
        std::thread::sleep(interval);

        let Ok(mut resp) = agent
            .post(server.url("/api/cli/login/poll"))
            .header("content-type", "application/json")
            .send(&poll_body)
        else {
            continue;
        };
        let poll_status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .unwrap_or_default();
        if poll_status != 200 {
            bail!("login poll failed ({poll_status}): {body}");
        }
        let polled: PollResponse =
            serde_json::from_str(&body).context("unexpected login poll response")?;
        match polled.status.as_str() {
            "pending" => {}
            "approved" => {
                let Some(token) = polled.token else {
                    bail!("server approved login without issuing a token");
                };
                let path = credentials::save(&Credentials {
                    server: server.origin().to_owned(),
                    token,
                    username: polled.username.clone(),
                    email: polled.email.clone(),
                })?;
                println!(
                    "Logged in as {} on {} (saved to {})",
                    polled.username.as_deref().unwrap_or("user"),
                    server.origin(),
                    path.display()
                );
                return Ok(());
            }
            "expired" => bail!("login request expired before approval"),
            other => bail!("unexpected login status {other:?}"),
        }
    }
}

fn logout() -> Result<()> {
    let ca_file = super::cloud::ca_file();
    let env_creds = match (
        std::env::var(credentials::SERVER_ENV),
        std::env::var(credentials::TOKEN_ENV),
    ) {
        (Ok(server), Ok(token)) if !server.trim().is_empty() && !token.trim().is_empty() => Some((
            server.trim().trim_end_matches('/').to_owned(),
            token.trim().to_owned(),
        )),
        _ => None,
    };

    if let Some((env_server, env_token)) = env_creds {
        if let Ok((server, _)) = Server::parse(&env_server)
            && let Ok(agent) = http_agent(LOGIN_TIMEOUT, ca_file.as_deref())
        {
            let _ = agent
                .post(server.url("/api/cli/logout"))
                .header("authorization", &format!("Bearer {env_token}"))
                .send(&[][..]);
        }
        println!("Revoked token from MICROSCOPE_TOKEN (saved credentials file left unchanged).");
        return Ok(());
    }

    if let Some(creds) = credentials::load()
        && let Ok((server, _)) = Server::parse(&creds.server)
        && let Ok(agent) = http_agent(LOGIN_TIMEOUT, ca_file.as_deref())
    {
        let _ = agent
            .post(server.url("/api/cli/logout"))
            .header("authorization", &format!("Bearer {}", creds.token))
            .send(&[][..]);
    }
    if credentials::clear()? {
        println!("Signed out.");
    } else {
        println!("Not signed in.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_url_rejects_flag_injection_and_non_http_schemes() {
        let (server, _) = Server::parse("https://microscope.example.com").expect("server");
        assert_eq!(
            resolve_verify_url(&server, "/cli/approve?code=ABCD").expect("relative"),
            "https://microscope.example.com/cli/approve?code=ABCD"
        );
        assert_eq!(
            resolve_verify_url(&server, "https://auth.microscope.example.com/verify")
                .expect("https"),
            "https://auth.microscope.example.com/verify"
        );
        assert_eq!(
            resolve_verify_url(&server, "http://127.0.0.1:3000/verify").expect("localhost http"),
            "http://127.0.0.1:3000/verify"
        );

        for rejected in [
            "",
            "-aCalculator",
            "--args",
            "file:///System/Applications/Calculator.app",
            "smb://attacker.example/share",
            "javascript:alert(1)",
            "http://remote.example.com/verify",
            "https://microscope.example.com/verify\n--evil",
        ] {
            assert!(
                resolve_verify_url(&server, rejected).is_err(),
                "expected {rejected:?} to be rejected"
            );
        }
    }
}
