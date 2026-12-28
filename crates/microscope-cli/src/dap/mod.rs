mod breakpoints;
mod config;
#[doc(hidden)]
pub mod draw;
mod group;
mod handles;
mod inspect;
pub mod launcher;
mod memory;
pub mod output;
#[doc(hidden)]
pub mod protocol;
mod run;
mod session;
mod signals;
mod sources;
mod terminal;
mod threads;
#[doc(hidden)]
pub mod transport;
mod values;
mod watch;

use std::fs::File;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::signal::unix::SignalKind;
use tokio::sync::mpsc;

pub use protocol::{Binary, ErrorBody, Outgoing};
use protocol::{Incoming, MessageError};
#[cfg(test)]
pub(crate) use session::Inbound;
#[cfg(not(test))]
use session::Inbound;
use session::{Client, Session};

/// Serves the Debug Adapter Protocol for one client at a time.
#[derive(clap::Args)]
#[command(after_help = "\
Examples:
  microscope dap
  microscope dap --listen 127.0.0.1:4711 --log dap.log")]
pub struct DapArgs {
    /// Listen on ADDRESS, such as 127.0.0.1:4711, instead of using stdin
    /// and stdout. Clients are served one at a time.
    #[arg(long, value_name = "ADDRESS")]
    listen: Option<SocketAddr>,

    /// Append every message to FILE.
    #[arg(long, value_name = "FILE")]
    log: Option<PathBuf>,

    /// Relay stdin and stdout to the group socket SOCKET, which a child
    /// session's configuration names, for a client that can start a child
    /// session only as a program it runs, as nvim-dap does.
    #[arg(long, value_name = "SOCKET", conflicts_with_all = ["listen", "log"])]
    connect: Option<PathBuf>,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

#[derive(Clone, Default)]
struct Log(Option<Arc<Mutex<File>>>, Option<Arc<str>>);

impl Log {
    fn record(&self, direction: &str, text: &str) {
        if let Some(file) = &self.0
            && let Ok(mut file) = file.lock()
        {
            let _ = match &self.1 {
                Some(label) => writeln!(file, "{label} {direction} {text}"),
                None => writeln!(file, "{direction} {text}"),
            };
        }
    }

    fn labelled(&self, label: String) -> Self {
        Self(self.0.clone(), Some(label.into()))
    }
}

pub async fn run(args: &DapArgs) -> Result<()> {
    if let Some(socket) = &args.connect {
        return relay(socket).await;
    }

    let log = match &args.log {
        Some(path) => Log(
            Some(Arc::new(Mutex::new(
                File::options()
                    .create(true)
                    .append(true)
                    .open(path)
                    .with_context(|| format!("failed to open log {}", path.display()))?,
            ))),
            None,
        ),
        None => Log::default(),
    };

    match args.listen {
        Some(address) => listen(address, log).await,
        None => serve_stdio(log).await,
    }
}

async fn relay(socket: &std::path::Path) -> Result<()> {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .with_context(|| format!("failed to connect to {}", socket.display()))?;
    let (mut read, mut write) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let sent = async {
        tokio::io::copy(&mut stdin, &mut write).await?;
        write.shutdown().await
    };
    let received = async {
        tokio::io::copy(&mut read, &mut stdout).await?;
        stdout.flush().await
    };
    tokio::pin!(sent, received);
    tokio::select! {
        result = &mut received => result,
        result = &mut sent => match result {
            Ok(()) => received.await,
            Err(error) => Err(error),
        },
    }
    .context("failed to relay the session")
}

pub fn termination() -> Result<impl Future<Output = ()>> {
    let signal = crate::termination::first_of([
        SignalKind::terminate(),
        SignalKind::interrupt(),
        SignalKind::hangup(),
    ])
    .context("failed to listen for SIGTERM, SIGINT, and SIGHUP")?;

    Ok(async {
        signal.await;
    })
}

async fn serve_stdio(log: Log) -> Result<()> {
    let stop = termination()?;
    // Reserve the real stdout fd for DAP frames and redirect stdout/stderr into a pipe
    // forwarded as `console` output events so stray prints cannot corrupt the wire stream.
    let protocol_out = nix::unistd::dup(std::io::stdout()).context("failed to duplicate stdout")?;
    let (console_read, console_write) = output::pipe().context("failed to create a pipe")?;
    nix::unistd::dup2_stdout(&console_write).context("failed to redirect stdout")?;
    nix::unistd::dup2_stderr(&console_write).context("failed to redirect stderr")?;
    drop(console_write);
    let writer = tokio::fs::File::from_std(File::from(protocol_out));
    let reader = BufReader::new(tokio::io::stdin());
    serve(reader, writer, Some(console_read), log, stop, None).await;
    Ok(())
}

async fn listen(address: SocketAddr, log: Log) -> Result<()> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to listen on {address}"))?;
    eprintln!("microscope dap listening on {}", listener.local_addr()?);
    let stop = termination()?;
    tokio::pin!(stop);

    loop {
        let (stream, peer) = tokio::select! {
            () = &mut stop => return Ok(()),
            accepted = listener.accept() => accepted.context("failed to accept a client")?,
        };

        log.record("--", &format!("client {peer} connected"));
        let (read, write) = stream.into_split();

        let (stopped, stopping) = tokio::sync::oneshot::channel::<()>();
        let session = serve(
            BufReader::new(read),
            write,
            None,
            log.clone(),
            async {
                let _ = stopping.await;
            },
            None,
        );
        tokio::pin!(session);

        let interrupted = tokio::select! {
            () = &mut session => false,
            () = &mut stop => {
                let _ = stopped.send(());
                session.await;
                true
            }
        };

        log.record("--", &format!("client {peer} disconnected"));
        if interrupted {
            return Ok(());
        }
    }
}

/// A session served to a client in this process, as `microscope web` serves
/// its pages: requests go in and messages come out over channels, with no
/// wire framing, so bulk bytes stay binary.
#[derive(Clone)]
pub struct Embedded {
    requests: mpsc::Sender<Inbound>,
    cancelled: session::Cancelled,
    responses: Arc<Mutex<session::Responses>>,
}

/// The session is gone, so it takes no more requests.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the debug session ended")]
pub struct Ended;

impl Embedded {
    /// Starts a session. It ends when every `Embedded` handle is dropped or
    /// `shutdown` finishes, after which the returned messages close.
    pub fn start(
        shutdown: impl Future<Output = ()> + Send + 'static,
        views: Option<crate::views::ViewsDir>,
    ) -> (Self, mpsc::Receiver<Outgoing>) {
        let (outgoing, messages) = mpsc::channel(256);
        let client = Client::new(outgoing);
        let responses = client.responses();
        let (requests, inbox) = mpsc::channel(64);
        let cancelled = session::Cancelled::default();
        let mut session = Session::new(client, cancelled.clone()).serving(None, Log::default());
        session.views = views;
        tokio::spawn(async move {
            Box::pin(session.run(inbox, shutdown)).await;
        });

        (
            Self {
                requests,
                cancelled,
                responses,
            },
            messages,
        )
    }

    /// Sends request `seq`, whose response names it as its `request_seq`.
    pub async fn request(&self, seq: u64, command: String, arguments: Value) -> Result<(), Ended> {
        self.requests
            .send(Inbound::Request {
                seq: seq.into(),
                command,
                arguments,
            })
            .await
            .map_err(|_| Ended)
    }

    /// Queues request `seq` without waiting, failing if the session has no
    /// room. Used for a fresh session's first request.
    pub fn queue(&self, seq: u64, command: &str, arguments: Value) -> Result<(), Ended> {
        self.requests
            .try_send(Inbound::Request {
                seq: seq.into(),
                command: command.to_owned(),
                arguments,
            })
            .map_err(|_| Ended)
    }

    /// Cancels request `seq`: it answers `cancelled` if the session has not
    /// finished it yet.
    pub fn cancel(&self, seq: u64) {
        if let Ok(mut cancelled) = self.cancelled.lock() {
            cancelled.insert(seq.to_string());
        }
    }

    /// What refuses the requests the session sends its client. It does not
    /// keep the session alive.
    #[must_use]
    pub fn refuser(&self) -> Refuser {
        Refuser(Arc::clone(&self.responses))
    }

    #[cfg(test)]
    pub(crate) fn stalled() -> (Self, mpsc::Receiver<Inbound>) {
        let (requests, inbox) = mpsc::channel(64);
        (
            Self {
                requests,
                cancelled: session::Cancelled::default(),
                responses: Arc::default(),
            },
            inbox,
        )
    }
}

pub struct Refuser(Arc<Mutex<session::Responses>>);

impl Refuser {
    /// Refuses a request the session sent the client, such as
    /// `runInTerminal`, which an embedded client never runs.
    pub fn refuse(&self, ticket: u64) {
        if let Ok(mut responses) = self.0.lock() {
            responses.refuse(ticket);
        }
    }
}

#[doc(hidden)]
pub async fn serve_io<R, W>(reader: R, writer: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve(
        BufReader::new(reader),
        writer,
        None,
        Log::default(),
        std::future::pending(),
        None,
    )
    .await;
}

async fn serve<R, W>(
    reader: R,
    writer: W,
    console: Option<OwnedFd>,
    log: Log,
    shutdown: impl std::future::Future<Output = ()>,
    route: Option<group::Route>,
) where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (outgoing, messages) = mpsc::channel(256);
    let client = Client::new(outgoing);
    let writer = tokio::spawn(write_messages(
        writer,
        messages,
        log.clone(),
        client.responses(),
    ));

    let (inbound, inbox) = mpsc::channel(64);
    let cancelled = session::Cancelled::default();
    let reader = tokio::spawn(read_messages(
        reader,
        inbound,
        log.clone(),
        client.clone(),
        cancelled.clone(),
    ));
    let console = console.and_then(|read| output::spawn(read, "console", client.clone()).ok());

    let session = Session::new(client, cancelled).serving(route, log);
    Box::pin(session.run(inbox, shutdown)).await;

    #[expect(
        clippy::disallowed_methods,
        reason = "the reader only reads messages, which no one takes now"
    )]
    reader.abort();
    if let Some(console) = console {
        console.end().await;
    }

    let _ = reader.await;
    let _ = writer.await;
}

async fn read_messages<R: AsyncBufRead + Unpin>(
    reader: R,
    inbound: mpsc::Sender<Inbound>,
    log: Log,
    client: Client,
    cancelled: session::Cancelled,
) {
    let responses = client.responses();
    read_frames(reader, inbound, log, client, cancelled, &responses).await;
    if let Ok(mut responses) = responses.lock() {
        responses.close();
    }
}

async fn read_frames<R: AsyncBufRead + Unpin>(
    mut reader: R,
    inbound: mpsc::Sender<Inbound>,
    log: Log,
    client: Client,
    cancelled: session::Cancelled,
    responses: &Mutex<session::Responses>,
) {
    loop {
        let frame = match transport::read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(error) => {
                log.record("!!", &error.to_string());
                return;
            }
        };

        // Drop browser-initiated cross-origin connections (e.g. DNS rebinding against TCP).
        if frame.origin {
            log.record("!!", "refused a message with an Origin header");
            return;
        }

        log.record("<-", &String::from_utf8_lossy(&frame.body));
        let message = match protocol::parse(&frame.body) {
            Ok(Incoming::Request {
                seq,
                command,
                arguments,
            }) => {
                // Record cancellations immediately on the reader task so queued or slow
                // requests see them before the session loop drains `inbound`.
                if command == "cancel"
                    && let Some(request) = arguments.get("requestId").filter(|id| !id.is_null())
                    && request
                        .as_u64()
                        .zip(seq.as_u64())
                        .is_none_or(|(request, cancel)| request < cancel)
                    && let Ok(mut cancelled) = cancelled.lock()
                {
                    cancelled.insert(request.to_string());
                }

                Inbound::Request {
                    seq,
                    command,
                    arguments,
                }
            }

            Ok(Incoming::Response {
                request_seq: Some(seq),
                result,
            }) => {
                if let Ok(mut responses) = responses.lock() {
                    responses.settle(seq, result);
                }

                continue;
            }
            Ok(Incoming::Response { .. }) => continue,
            Err(error) => {
                if let Some((seq, command)) = MessageError::request_seq(&frame.body) {
                    Inbound::Malformed {
                        seq,
                        command,
                        message: error.to_string(),
                    }
                } else {
                    let _ = client
                        .important(format!("microscope ignored a malformed message: {error}"))
                        .await;
                    continue;
                }
            }
        };

        if inbound.send(message).await.is_err() {
            return;
        }
    }
}

async fn write_messages<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut messages: mpsc::Receiver<Outgoing>,
    log: Log,
    responses: Arc<Mutex<session::Responses>>,
) {
    let mut seq = 0_u64;

    while let Some(message) = messages.recv().await {
        seq += 1;
        // Register the wire `seq` before writing so a fast reply on the reader task
        // can always find and settle the waiting reverse-request caller.
        if let Outgoing::Request { ticket, .. } = &message
            && let Ok(mut responses) = responses.lock()
        {
            responses.sent(*ticket, seq);
        }

        let body: Value = message.to_json(seq);
        let text = body.to_string();
        log.record("->", &text);
        if transport::write_frame(&mut writer, text.as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}
