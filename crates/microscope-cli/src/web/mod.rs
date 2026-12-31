//! `microscope web`: serves the web app on localhost and shares one debug
//! session, or local captures, with every page a link opens.

mod assets;
mod auth;
mod bench;
pub mod frame;
mod hub;
mod lsp;
mod navigation;
mod processes;
mod runs;
mod scope;
mod target;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path as RoutePath, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::views::ViewsDir;
use auth::{Origins, Role, Tokens};
use hub::{Frame, FromPage, Hub};
pub use target::Target;

const DEFAULT_PORT: u16 = 7341;

/// The largest message a page may send. Requests are small JSON.
const MAX_MESSAGE: usize = 1024 * 1024;

/// The largest source file served.
const MAX_SOURCE: u64 = 16 * 1024 * 1024;

/// Network binding options for `microscope web`.
#[derive(Clone, Debug, clap::Args)]
pub struct WebBindArgs {
    /// Listen on PORT. By default 7341, or any free port when it is taken.
    #[arg(long, value_name = "PORT", help_heading = "Web UI")]
    pub port: Option<u16>,

    /// Listen on ADDRESS, such as 0.0.0.0 to share with the local network.
    /// Anyone who can reach it and has a link can use the session.
    #[arg(
        long,
        value_name = "ADDRESS",
        default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST),
        help_heading = "Web UI"
    )]
    pub host: IpAddr,

    /// Print the link without opening a browser.
    #[arg(long, help_heading = "Web UI")]
    pub no_open: bool,
}

/// Optional `--web` browser UI flags shared by `run`, `record`, and `debug`.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct WebOptArgs {
    /// Open the browser UI for this session.
    #[arg(long, help_heading = "Web UI")]
    pub web: bool,

    /// Listen on PORT for --web. By default 7341, or any free port when it is taken.
    #[arg(long, value_name = "PORT", requires = "web", help_heading = "Web UI")]
    pub port: Option<u16>,

    /// Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local
    /// network (default: 127.0.0.1).
    #[arg(
        long,
        value_name = "ADDRESS",
        requires = "web",
        help_heading = "Web UI"
    )]
    pub host: Option<IpAddr>,

    /// With --web, print the link without opening a browser.
    #[arg(long, requires = "web", help_heading = "Web UI")]
    pub no_open: bool,
}

impl WebOptArgs {
    #[must_use]
    pub fn serve_options(&self, views_dir: Option<PathBuf>) -> ServeOptions {
        ServeOptions {
            host: self.host.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            port: self.port,
            no_open: self.no_open,
            views_dir,
        }
    }
}

/// Configuration for serving the local web UI.
#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub host: IpAddr,
    pub port: Option<u16>,
    pub no_open: bool,
    pub views_dir: Option<PathBuf>,
}

/// Handle to a background web server started inside another command (e.g. `run --web`).
pub struct RunningServer {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl RunningServer {
    pub async fn stop(mut self) -> Result<()> {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        self.task.await.context("web server task panicked")?
    }
}

/// Opens the web UI to view local runs or recorded `.usprof` captures.
#[derive(clap::Args)]
#[command(after_help = "\
Examples:
  microscope web                           open the latest local run
  microscope web --run                     open the latest local run
  microscope web --run ID|DIR              open a specific local run
  microscope web out.usprof                explore a recorded profile
  microscope web before.usprof after.usprof  compare two profiles
  microscope web --base before.usprof after.usprof

To debug, profile, or observe a program directly in the browser, pass --web:
  microscope run --web -- ./server
  microscope record --web -- ./program
  microscope debug --web -- ./program")]
pub struct WebArgs {
    /// One or two .usprof captures to explore or compare.
    #[arg(value_name = "CAPTURE")]
    pub captures: Vec<PathBuf>,

    /// Compare against this baseline .usprof capture.
    #[arg(long, value_name = "FILE", conflicts_with = "run")]
    pub base: Option<PathBuf>,

    /// Explore a local `microscope run`, running or finished (defaults to the
    /// latest run when no ID or directory is given).
    #[arg(
        long,
        value_name = "ID|DIR",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub run: Option<String>,

    /// Open this dashboard JSON with a local run.
    #[arg(long, value_name = "FILE")]
    pub dashboard: Option<PathBuf>,

    #[command(flatten)]
    pub bind: WebBindArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

struct App {
    shutdown: tokio::sync::watch::Receiver<()>,
    hub: Hub,
    tokens: Tokens,
    origins: Origins,
    port: u16,
    target: Target,
    links: Value,
    views: ViewsDir,
    /// Where a viewer may read source files from.
    root: PathBuf,
    servers: Arc<lsp::Servers>,
    search_slots: Arc<tokio::sync::Semaphore>,
}

impl App {
    fn known_host(&self, headers: &HeaderMap) -> bool {
        text(headers, header::HOST).is_some_and(|host| self.origins.knows(host))
    }

    /// The role a request's cookie grants. Browsers send this server's
    /// `SameSite=Strict` cookie only from its own pages.
    fn role(&self, headers: &HeaderMap) -> Option<Role> {
        if !self.known_host(headers) {
            return None;
        }

        let cookies = text(headers, header::COOKIE)?;
        self.tokens.role(auth::cookie(cookies, self.port)?)
    }

    fn can_read_dashboard(&self, method: &Method, headers: &HeaderMap) -> bool {
        self.role(headers).is_some()
            && ((method != Method::POST && !headers.contains_key(header::ORIGIN))
                || self
                    .origins
                    .allows(text(headers, header::HOST), text(headers, header::ORIGIN)))
    }
}

fn text(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub async fn run(args: &WebArgs) -> Result<()> {
    let target = resolve_viewer_target(args)?;
    serve(
        target,
        ServeOptions {
            host: args.bind.host,
            port: args.bind.port,
            no_open: args.bind.no_open,
            views_dir: None,
        },
    )
    .await
}

fn is_bench_target(path: &Path) -> bool {
    if path.is_dir() {
        return path.join("bench.json").is_file();
    }
    path.is_file()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn resolve_viewer_target(args: &WebArgs) -> Result<Target> {
    if let Some(run_arg) = args.run.as_deref() {
        if !args.captures.is_empty() || args.base.is_some() {
            return Err(anyhow!("--run cannot be combined with .usprof captures"));
        }
        let requested = (!run_arg.is_empty()).then_some(run_arg);
        let dir = crate::telemetry_cli::local_run_dir(requested)?;
        return Ok(Target::run(&dir, args.dashboard.clone())?);
    }

    if args.base.is_some() || !args.captures.is_empty() {
        if args.base.is_none()
            && args.captures.len() == 1
            && let Some(single) = args.captures.first()
            && is_bench_target(single)
        {
            return Ok(Target::bench(single)?);
        }
        if args.dashboard.is_some() {
            return Err(anyhow!("--dashboard applies to a local run, not a capture"));
        }
        return Ok(Target::captures(args.base.clone(), args.captures.clone())?);
    }

    // No arguments: open the latest local run if one exists.
    crate::telemetry_cli::local_run_dir(None).map_or_else(
        |_| {
            Err(anyhow!(
                "no local run found; start one with `microscope run --web -- COMMAND`, open a capture with `microscope web FILE.usprof`, or debug in the browser with `microscope debug --web`"
            ))
        },
        |dir| Ok(Target::run(&dir, args.dashboard.clone())?),
    )
}

/// Starts the web server in a background Tokio task and returns a handle that
/// cleanly shuts it down when stopped.
pub async fn start_background(target: Target, opts: ServeOptions) -> Result<RunningServer> {
    let listener = bind(opts.host, opts.port).await?;
    let address = listener.local_addr().context("the listening address")?;
    let hostname = microscope_engine::backend::hostname();
    let origins = Origins::new(address, hostname.as_deref().map(str::trim));
    let tokens = Tokens::mint().context("failed to mint access tokens")?;
    let link = |role| {
        format!(
            "http://{}{}?token={}",
            origins.primary(),
            target.page(),
            tokens.token(role)
        )
    };
    let (control, view) = (link(Role::Control), link(Role::View));

    let root = std::env::current_dir().context("the working directory")?;
    let views = match &opts.views_dir {
        Some(path) => ViewsDir::open(path)?,
        None => ViewsDir::project(&root),
    };
    let hub = Hub::new(Some(views.clone()));
    let seen = views.fingerprint();
    if let Some((command, arguments)) = load_request(&target)? {
        hub.load(command, arguments).await?;
    }
    if !matches!(
        target,
        Target::Run { .. } | Target::Captures(_) | Target::Bench { .. }
    ) {
        tokio::spawn(watch_views(views.clone(), seen, hub.clone()));
    }

    let (stop_ws, shutdown) = tokio::sync::watch::channel(());
    let app = Arc::new(App {
        shutdown,
        hub: hub.clone(),
        tokens,
        origins,
        port: address.port(),
        target,
        links: json!({"control": control, "view": view}),
        views,
        root,
        servers: Arc::default(),
        search_slots: Arc::new(tokio::sync::Semaphore::new(4)),
    });

    let router = if matches!(app.target, Target::Run { .. }) {
        runs::routes()
    } else if matches!(app.target, Target::Bench { .. }) {
        bench::routes()
    } else {
        Router::new()
            .route("/api/ws", get(socket))
            .route(
                "/api/navigation",
                post(navigation::handle)
                    .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
            )
            .route("/api/captures/{index}", get(capture))
            .route("/api/captures/{index}/upload", post(upload))
            .route("/api/source/{*path}", get(source))
            .route("/api/processes", get(list_processes))
    };
    let router = router
        .route("/visualizer-frame", get(visualizer_frame))
        .route("/api/visualizers", get(visualizers))
        .route("/api/local", get(local))
        .route("/api/features", get(local_features))
        .route("/api/users/me", get(local_account))
        .fallback(page)
        .with_state(app);

    println!("Open {control}");
    println!("View-only link: {view}");
    if !opts.no_open {
        open(&control);
    }

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
                drop(stop_ws);
                hub.shutdown().await;
            })
            .await
            .context("the server failed")
    });

    Ok(RunningServer {
        stop: Some(stop_tx),
        task,
    })
}

/// Serves the web UI until SIGINT/SIGTERM.
pub async fn serve(target: Target, opts: ServeOptions) -> Result<()> {
    let terminated = crate::dap::termination()?;
    let server = start_background(target, opts).await?;
    terminated.await;
    server.stop().await
}

async fn bind(host: IpAddr, port: Option<u16>) -> Result<TcpListener> {
    let address = SocketAddr::new(host, port.unwrap_or(DEFAULT_PORT));
    match TcpListener::bind(address).await {
        Ok(listener) => Ok(listener),
        Err(error) if port.is_none() && error.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(SocketAddr::new(host, 0))
                .await
                .with_context(|| format!("failed to listen on {host}"))
        }
        Err(error) => Err(error).with_context(|| format!("failed to listen on {address}")),
    }
}

fn utf8(text: &std::ffi::OsStr, what: &str) -> Result<String> {
    text.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{what} {} is not UTF-8", text.to_string_lossy()))
}

/// The DAP request that loads the target, if it is something to debug.
fn load_request(target: &Target) -> Result<Option<(&'static str, Value)>> {
    Ok(match target {
        Target::Launcher | Target::Captures(_) | Target::Run { .. } | Target::Bench { .. } => None,
        Target::Launch(launch) => {
            let mut environment = serde_json::Map::new();
            for (name, value) in &launch.environment {
                environment.insert(
                    utf8(name, "the variable")?,
                    utf8(value, "the value")?.into(),
                );
            }

            let mut arguments = json!({
                "program": utf8(launch.program.as_os_str(), "the program")?,
                "args": launch
                    .arguments
                    .iter()
                    .map(|argument| utf8(argument, "the argument"))
                    .collect::<Result<Vec<_>>>()?,
                "env": environment,
                "stopOnEntry": launch.stop_at_entry,
            });
            if let Some(cwd) = &launch.cwd
                && let Some(arguments) = arguments.as_object_mut()
            {
                arguments.insert("cwd".into(), utf8(cwd.as_os_str(), "the directory")?.into());
            }
            Some(("launch", arguments))
        }
        Target::Attach(pid) => Some(("attach", json!({"pid": pid, "stopOnEntry": true}))),
        Target::Core { core, executable } => {
            let mut arguments = json!({"coreFile": utf8(core.as_os_str(), "the core dump")?});
            if let Some(executable) = executable
                && let Some(arguments) = arguments.as_object_mut()
            {
                arguments.insert(
                    "program".into(),
                    utf8(executable.as_os_str(), "the program")?.into(),
                );
            }
            Some(("attach", arguments))
        }
    })
}

fn open(link: &str) {
    if let Err(error) = crate::sys::open_url_in_browser(link) {
        eprintln!("warning: cannot open a browser ({error}); open the link above yourself");
    }
}

fn plain(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message.to_owned(),
    )
        .into_response()
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

const UNKNOWN_HOST: &str = "this server does not answer that host name";

async fn local_features(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }
    json_response(StatusCode::OK, &json!({ "mode": "local" }))
}

async fn local_account(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }
    json_response(StatusCode::OK, &json!(null))
}

async fn local(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }

    let captures = match &app.target {
        Target::Captures(paths) => paths
            .iter()
            .map(|path| {
                path.file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            })
            .collect(),
        _ => Vec::new(),
    };
    json_response(
        StatusCode::OK,
        &json!({
            "mode": "local",
            "version": env!("CARGO_PKG_VERSION"),
            "role": app.role(&headers),
            "target": app.target.label(),
            "page": app.target.page(),
            "captures": captures,
        }),
    )
}

async fn socket(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // A page from elsewhere cannot set Origin, so it cannot drive the debugger.
    let own_page = app
        .origins
        .allows(text(&headers, header::HOST), text(&headers, header::ORIGIN));
    let Some(role) = app.role(&headers).filter(|_| own_page) else {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    };

    upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| serve_page(app, role, socket))
}

async fn serve_page(app: Arc<App>, role: Role, mut socket: WebSocket) {
    let (client, mut frames) = app
        .hub
        .join(role, app.links.clone(), env!("CARGO_PKG_VERSION"));

    loop {
        tokio::select! {
            frame = frames.recv() => {
                let message = match frame {
                    Some(Frame::Text(text)) if role == Role::View => {
                        let root = app.root.clone();
                        // Canonicalization can touch network mounts. Keep it out of the shared hub.
                        match tokio::task::spawn_blocking(move || scope::viewer_frame(text, &root)).await {
                            Ok(Some(filtered)) => Message::Text(filtered.into()),
                            Ok(None) => continue,
                            Err(_) => break,
                        }
                    }
                    Some(Frame::Text(text)) => Message::Text(text.into()),
                    Some(Frame::Binary(bytes)) => Message::Binary(bytes.into()),
                    None => break,
                };
                if socket.send(message).await.is_err() {
                    break;
                }
            }
            message = socket.recv() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Binary(_))) => {
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                };
                match serde_json::from_str::<FromPage>(text.as_str()) {
                    Ok(request) => {
                        // Do not disclose executable lines outside the shared source tree.
                        if role == Role::View
                            && let FromPage::Request { id, command, arguments } = &request
                            && matches!(command.as_str(), "breakpointLocations" | "gotoTargets")
                        {
                            let source = arguments.get("source").cloned().unwrap_or_default();
                            let root = app.root.clone();
                            if !tokio::task::spawn_blocking(move || scope::in_scope(&source, &root))
                                .await.unwrap_or(false)
                            {
                                let reply = hub::failure(*id, command, "refused", "Source unavailable");
                                if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                        app.hub.receive(client, request).await;
                    }
                    Err(error) => {
                        let reply = json!({
                            "type": "event",
                            "event": "microscope/notice",
                            "body": {"level": "error", "message": format!("Microscope ignored a malformed message: {error}")},
                        });
                        if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }

    app.hub.leave(client);
}

async fn watch_views(views: ViewsDir, mut seen: crate::views::Fingerprint, hub: Hub) {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let directory = views.clone();
        let Ok(now) = tokio::task::spawn_blocking(move || directory.fingerprint()).await else {
            return;
        };
        if now != seen {
            seen = now;
            hub.reload_views().await;
        }
    }
}

async fn visualizers(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.can_read_dashboard(&Method::GET, &headers) {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    }
    let Ok(sources) = tokio::task::spawn_blocking(move || app.views.visualizers()).await else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "listing visualizers failed",
        );
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        json_response(StatusCode::OK, &sources),
    )
        .into_response()
}

/// The sandbox page renderers run in. It holds nothing secret and needs no
/// cookie, since it runs in an opaque origin that could not send one.
async fn visualizer_frame(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }
    frame::response()
}

/// Lists processes to attach to. Only a controller may, since attaching is theirs to do.
async fn list_processes(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }
    if app.role(&headers) != Some(Role::Control) {
        return plain(
            StatusCode::FORBIDDEN,
            "only the link that controls the session can attach",
        );
    }
    match tokio::task::spawn_blocking(processes::list).await {
        Ok(Ok(found)) => json_response(StatusCode::OK, &json!({ "processes": found })),
        Ok(Err(error)) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("could not list processes: {error}"),
        ),
        Err(_) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "listing processes failed",
        ),
    }
}

async fn capture(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    RoutePath(index): RoutePath<usize>,
) -> Response {
    if app.role(&headers).is_none() {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    }

    let Target::Captures(paths) = &app.target else {
        return plain(StatusCode::NOT_FOUND, "Microscope is not serving captures");
    };
    let Some(path) = paths.get(index) else {
        return plain(StatusCode::NOT_FOUND, "no capture has that number");
    };

    match tokio::fs::read(path).await {
        Ok(bytes) => file(bytes, "application/octet-stream"),
        Err(error) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("cannot read {}: {error}", path.display()),
        ),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadRequest {
    /// A project name or id; empty when the account can write to one project.
    #[serde(default)]
    project: String,
}

/// Uploads a capture to the cloud with the credentials `microscope auth login`
/// saved. Only the controlling link may, from this server's own page, since
/// it sends data off this machine.
async fn upload(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    RoutePath(index): RoutePath<usize>,
    body: axum::body::Bytes,
) -> Response {
    let own_page = app
        .origins
        .allows(text(&headers, header::HOST), text(&headers, header::ORIGIN));
    if app.role(&headers) != Some(Role::Control) || !own_page {
        return plain(
            StatusCode::FORBIDDEN,
            "only the link that controls Microscope can upload captures",
        );
    }

    let Target::Captures(paths) = &app.target else {
        return plain(StatusCode::NOT_FOUND, "Microscope is not serving captures");
    };
    let Some(path) = paths.get(index).cloned() else {
        return plain(StatusCode::NOT_FOUND, "no capture has that number");
    };
    let request: UploadRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return plain(StatusCode::BAD_REQUEST, &error.to_string()),
    };

    let sent = tokio::task::spawn_blocking(move || {
        let (server, token) = crate::cli::cloud::signed_in()?;
        crate::cli::upload::upload_file(
            &server,
            &token,
            None,
            &path,
            Some(request.project.as_str()),
            None,
            None,
        )
    })
    .await;

    match sent {
        Ok(Ok(result)) => match serde_json::to_value(&result) {
            Ok(body) => json_response(StatusCode::OK, &body),
            Err(error) => plain(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
        },
        Ok(Err(error)) => plain(StatusCode::BAD_GATEWAY, &format!("{error:#}")),
        Err(error) => plain(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

/// A source file by its absolute path. A controller can already run code
/// as the user, so it reads any file; a viewer only reads under the
/// directory `microscope web` started in.
async fn source(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    RoutePath(path): RoutePath<String>,
) -> Response {
    let Some(role) = app.role(&headers) else {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    };

    let path = resolve_source_path(&path, &app.root);
    let real = tokio::fs::canonicalize(&path).await;
    // A viewer gets one answer for every path outside the root, so it cannot
    // probe which files exist there. A missing path is only checked by its
    // text, where `root/../x` would pass, so it must not climb.
    if role == Role::View
        && !match &real {
            Ok(real) => within(real, &app.root).await,
            Err(_) => {
                !path.components().any(|part| part == Component::ParentDir)
                    && within(&path, &app.root).await
            }
        }
    {
        return plain(
            StatusCode::FORBIDDEN,
            "a viewer reads only the sources under the directory Microscope serves",
        );
    }
    let Ok(real) = real else {
        return plain(
            StatusCode::NOT_FOUND,
            &format!("{} does not exist on this machine", path.display()),
        );
    };

    match read_source(&real).await {
        Ok(Some(bytes)) => file(bytes, "text/plain; charset=utf-8"),
        Ok(None) => plain(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the file is too large to show",
        ),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            plain(StatusCode::NOT_FOUND, "not a file")
        }
        Err(error) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("cannot read {}: {error}", path.display()),
        ),
    }
}

/// Resolves a `/api/source/{*path}` request against the local filesystem.
///
/// Captures recorded on Linux may embed `/proc/self/cwd/...` paths; on OSes
/// without `/proc/self/cwd`, resolve those relative to `root` (`microscope web`'s
/// working directory) so cross-OS capture inspection works seamlessly.
fn resolve_source_path(requested: &str, root: &Path) -> PathBuf {
    let path = PathBuf::from(format!("/{requested}"));
    if !crate::sys::HAS_PROC_SELF_CWD
        && let Ok(rel) = path.strip_prefix("/proc/self/cwd")
    {
        return root.join(rel);
    }
    path
}

/// Reads a regular file, or `None` when it holds more than `MAX_SOURCE`
/// bytes. Counts what it reads, since a file can grow after `stat` and
/// /proc files report no size.
async fn read_source(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt as _;

    let file = tokio::fs::File::open(path).await?;
    if !file.metadata().await?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }

    let mut bytes = Vec::new();
    file.take(MAX_SOURCE + 1).read_to_end(&mut bytes).await?;
    Ok((bytes.len() as u64 <= MAX_SOURCE).then_some(bytes))
}

async fn within(path: &Path, root: &Path) -> bool {
    tokio::fs::canonicalize(root)
        .await
        .is_ok_and(|root| path.starts_with(root))
}

fn file(bytes: Vec<u8>, media_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, media_type),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

/// The token a link carries, and the rest of its query.
fn take_token(query: &str) -> (Option<&str>, String) {
    let mut token = None;
    let mut rest = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        match pair.strip_prefix("token=") {
            Some(value) => token = Some(value),
            None => rest.push(pair),
        }
    }
    (token, rest.join("&"))
}

async fn page(State(app): State<Arc<App>>, headers: HeaderMap, uri: Uri) -> Response {
    if !app.known_host(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, UNKNOWN_HOST);
    }

    let path = uri.path();
    if path.starts_with("/api/") {
        return json_response(StatusCode::NOT_FOUND, &json!({"error": "not found"}));
    }

    // A link's token becomes a cookie, and the address bar loses it.
    if let (Some(token), rest) = take_token(uri.query().unwrap_or_default()) {
        let Some(granted) = app.tokens.role(token) else {
            return plain(
                StatusCode::FORBIDDEN,
                "this link's token is wrong, or from an earlier run of Microscope",
            );
        };

        let location = if rest.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{rest}")
        };
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, location)
            .header(
                header::SET_COOKIE,
                auth::set_cookie(app.port, app.tokens.token(granted)),
            )
            .header(header::REFERRER_POLICY, "no-referrer")
            .body(Body::empty())
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "a bad redirect"));
    }

    let Some(asset) = assets::find(path) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };

    let cache = if asset.immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, asset.media_type),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        asset.bytes.into_owned(),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_links_token_is_taken_out_of_its_query() {
        assert_eq!(take_token("token=c-1"), (Some("c-1"), String::new()));
        assert_eq!(
            take_token("frame=0&token=v-2&line=142"),
            (Some("v-2"), "frame=0&line=142".to_owned())
        );
        assert_eq!(take_token("frame=0"), (None, "frame=0".to_owned()));
        assert_eq!(take_token(""), (None, String::new()));
    }

    #[test]
    fn proc_self_cwd_paths_resolve_relative_to_root_off_linux() {
        let root = Path::new("/tmp/project");
        let resolved = resolve_source_path("proc/self/cwd/src/shop.rs", root);
        if cfg!(target_os = "linux") {
            assert_eq!(resolved, Path::new("/proc/self/cwd/src/shop.rs"));
        } else {
            assert_eq!(resolved, Path::new("/tmp/project/src/shop.rs"));
        }
        assert_eq!(
            resolve_source_path("etc/hosts", root),
            Path::new("/etc/hosts")
        );
    }
}
