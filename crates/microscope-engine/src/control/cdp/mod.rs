//! Async Chrome `DevTools` Protocol (`CDP`) `WebSocket` transport with nested
//! `NodeWorker` session tunneling (`sendMessageToWorker` / `receivedMessageFromWorker`).

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsFd as _;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{Sink as _, SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{self, Message, protocol::WebSocketConfig};

pub(super) const MAX_MESSAGE: usize = 64 << 20;

pub(super) const MAX_SESSION_DEPTH: usize = 8;

const CLOSE_ANSWER: std::time::Duration = std::time::Duration::from_secs(2);

const QUEUE_LENGTH: usize = 256;

const MAX_OUTSTANDING: usize = 4096;

const SEND_TO_WORKER: &str = "NodeWorker.sendMessageToWorker";
const FROM_WORKER: &str = "NodeWorker.receivedMessageFromWorker";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Session(Arc<[Arc<str>]>);

impl Session {
    pub(super) fn main() -> Self {
        Self(Arc::new([]))
    }

    pub(super) fn worker(&self, session_id: &str) -> Self {
        Self(
            self.0
                .iter()
                .cloned()
                .chain(std::iter::once(Arc::from(session_id)))
                .collect(),
        )
    }

    pub(super) fn path(&self) -> &[Arc<str>] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct RequestId(u64);

impl RequestId {
    pub(super) const fn number(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum CdpError {
    #[error("the inspector answered error {code}: {message}")]
    Protocol { code: i64, message: Arc<str> },
    #[error("the inspector connection closed: {0}")]
    Closed(Arc<str>),
    #[error("the inspector sent a malformed message: {0}")]
    Malformed(Arc<str>),
    #[error("{QUEUE_LENGTH} requests are already waiting to be written")]
    QueueFull,
    #[error(
        "the inspector has reached its limit of {MAX_OUTSTANDING} outstanding requests and worker envelopes"
    )]
    OutstandingFull,
    #[error("the session nests more than {MAX_SESSION_DEPTH} workers")]
    TooDeep,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Incoming {
    /// The handshake completed.
    Connected,
    Reply {
        id: RequestId,
        session: Session,
        result: Result<Value, CdpError>,
    },
    Event {
        session: Session,
        method: Arc<str>,
        params: Value,
    },
    /// A message the transport could not take as a reply or an event.
    Malformed { session: Session, reason: Arc<str> },

    /// The transport ended; `answered` is true when the inspector replied to the close frame.
    Closed { reason: Arc<str>, answered: bool },
}

pub(super) struct Connection {
    shared: Arc<Shared>,
    queue: mpsc::Sender<Outgoing>,
    close: watch::Sender<bool>,
    #[cfg(test)]
    done: Option<std::sync::mpsc::Receiver<()>>,
}

struct Shared {
    ended: Mutex<Option<Arc<str>>>,
    next_id: AtomicU64,
    outstanding: AtomicUsize,
}

struct Outgoing {
    id: u64,
    session: Session,
    hops: Vec<(u64, Session)>,
    text: String,
}

fn cdp_runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    match RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("microscope-cdp")
            .build()
            .map_err(|error| error.to_string())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(error) => Err(io::Error::other(error.clone())),
    }
}

fn spawn_handle() -> io::Result<tokio::runtime::Handle> {
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        return Ok(handle);
    }
    Ok(cdp_runtime()?.handle().clone())
}

impl Connection {
    pub(super) fn open<F, Fut>(address: SocketAddr, path: &str, sink: F) -> io::Result<Self>
    where
        F: FnMut(Incoming) -> Fut + Send + 'static,
        Fut: Future<Output = bool> + Send,
    {
        let handle = spawn_handle()?;
        let shared = Arc::new(Shared {
            ended: Mutex::new(None),
            next_id: AtomicU64::new(1),
            outstanding: AtomicUsize::new(0),
        });
        let (queue, mut outgoing) = mpsc::channel(QUEUE_LENGTH);
        let (close, close_rx) = watch::channel(false);
        #[cfg(test)]
        let (done_tx, done) = std::sync::mpsc::sync_channel(1);

        let path = path.to_owned();
        let task_shared = Arc::clone(&shared);
        handle.spawn(async move {
            let mut transport = Transport {
                sink,
                pending: BTreeMap::new(),
                stopped: false,
                answered: false,
            };
            let reason = transport
                .serve(address, &path, &task_shared, &mut outgoing, close_rx)
                .await;
            transport.finish(reason, &task_shared, &mut outgoing).await;
            drop(transport);
            #[cfg(test)]
            let _ = done_tx.send(());
        });

        Ok(Self {
            shared,
            queue,
            close,
            #[cfg(test)]
            done: Some(done),
        })
    }

    pub(super) fn send(
        &self,
        session: &Session,
        method: &str,
        params: Value,
    ) -> Result<RequestId, CdpError> {
        if session.0.len() > MAX_SESSION_DEPTH {
            return Err(CdpError::TooDeep);
        }

        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let mut request = serde_json::Map::new();
        request.insert("id".into(), id.into());
        request.insert("method".into(), method.into());
        request.insert("params".into(), params);
        let mut text = Value::Object(request).to_string();

        let mut hops = Vec::with_capacity(session.0.len());
        for (depth, session_id) in session.0.iter().enumerate().rev() {
            let hop = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
            let params = json!({"sessionId": &**session_id, "message": text});
            text = json!({"id": hop, "method": SEND_TO_WORKER, "params": params}).to_string();
            hops.push((
                hop,
                Session(session.0.iter().take(depth).cloned().collect()),
            ));
        }

        let outgoing = Outgoing {
            id,
            session: session.clone(),
            hops,
            text,
        };

        let ended = lock(&self.shared.ended);
        if let Some(reason) = ended.as_ref() {
            return Err(CdpError::Closed(Arc::clone(reason)));
        }
        let slots = session.0.len() + 1;
        self.shared
            .outstanding
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used + slots <= MAX_OUTSTANDING).then_some(used + slots)
            })
            .map_err(|_| CdpError::OutstandingFull)?;
        let queued = self.queue.try_send(outgoing);
        if queued.is_err() {
            self.shared.outstanding.fetch_sub(slots, Ordering::Relaxed);
        }
        drop(ended);

        match queued {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(CdpError::QueueFull),
            Err(TrySendError::Closed(_)) => {
                return Err(CdpError::Closed("the transport task ended".into()));
            }
        }

        crate::count!("v8_requests", 1);
        Ok(RequestId(id))
    }

    pub(super) fn close(&self) {
        let _ = self.close.send(true);
    }

    #[cfg(test)]
    pub(super) fn last_id(&self) -> u64 {
        self.shared.next_id.load(Ordering::Relaxed) - 1
    }

    #[cfg(test)]
    fn join(&mut self) {
        self.close();
        if let Some(done) = self.done.take() {
            assert!(done.recv().is_ok(), "the transport task panicked");
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Re-arms `TCP_QUICKACK` after every read so loopback `CDP` request/reply exchanges do not
/// stall on Linux's 40 ms delayed-ACK timer.
struct QuickAck(TcpStream);

impl AsyncRead for QuickAck {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let ready = Pin::new(&mut self.0).poll_read(cx, buf);
        if matches!(ready, Poll::Ready(Ok(())))
            && buf.filled().len() > before
            && let Err(error) = crate::backend::set_tcp_quickack(self.0.as_fd())
        {
            return Poll::Ready(Err(error));
        }
        ready
    }
}

impl AsyncWrite for QuickAck {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

struct Pending {
    session: Session,
    target: Session,
    owner: u64,
}

struct Transport<F> {
    sink: F,
    pending: BTreeMap<u64, Pending>,
    stopped: bool,
    answered: bool,
}

impl<F, Fut> Transport<F>
where
    F: FnMut(Incoming) -> Fut,
    Fut: Future<Output = bool>,
{
    async fn serve(
        &mut self,
        address: SocketAddr,
        path: &str,
        shared: &Shared,
        outgoing: &mut mpsc::Receiver<Outgoing>,
        mut close_rx: watch::Receiver<bool>,
    ) -> Arc<str> {
        let stream = tokio::select! {
            biased;
            () = closed_signal(&mut close_rx) => return closed_by_caller(),
            connected = TcpStream::connect(address) => match connected {
                Ok(stream) => stream,
                Err(error) => return format!("cannot connect to {address}: {error}").into(),
            },
        };
        if let Err(error) = stream.set_nodelay(true) {
            return format!("cannot connect to {address}: {error}").into();
        }

        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let url = format!("ws://{address}{path}");
        let socket = tokio::select! {
            biased;
            () = closed_signal(&mut close_rx) => return closed_by_caller(),
            handshake = tokio_tungstenite::client_async_with_config(
                url,
                QuickAck(stream),
                Some(config),
            ) => match handshake {
                Ok((socket, _)) => socket,
                Err(error) => return format!("the WebSocket handshake failed: {error}").into(),
            },
        };

        if !self.deliver(Incoming::Connected).await {
            return receiver_stopped();
        }

        self.serve_socket(socket, shared, outgoing, close_rx).await
    }

    async fn serve_socket<S>(
        &mut self,
        socket: WebSocketStream<S>,
        shared: &Shared,
        outgoing: &mut mpsc::Receiver<Outgoing>,
        mut close_rx: watch::Receiver<bool>,
    ) -> Arc<str>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut writer, mut reader) = socket.split();
        let mut flushing = false;
        let mut outgoing_open = true;
        let mut pending_text: Option<String> = None;

        loop {
            if *close_rx.borrow() {
                self.answered = close_socket(&mut writer, &mut reader).await;
                return closed_by_caller();
            }

            tokio::select! {
                biased;

                () = closed_signal(&mut close_rx) => {
                    self.answered = close_socket(&mut writer, &mut reader).await;
                    return closed_by_caller();
                }

                res = drive_writer(&mut writer, &mut pending_text), if flushing || pending_text.is_some() => {
                    match res {
                        Ok(()) => flushing = false,
                        Err(error) => return format!("cannot write a request: {error}").into(),
                    }
                }

                maybe_req = outgoing.recv(), if outgoing_open && pending_text.is_none() && !flushing => {
                    match maybe_req {
                        Some(req) => {
                            self.register(&req);
                            pending_text = Some(req.text);
                            flushing = true;
                        }
                        None => outgoing_open = false,
                    }
                }

                item = reader.next() => {
                    match item {
                        Some(Ok(Message::Text(text))) => {
                            if !self.receive(text.as_str(), shared).await {
                                return receiver_stopped();
                            }
                        }
                        Some(Ok(Message::Binary(_))) => {
                            let malformed = Incoming::Malformed {
                                session: Session::main(),
                                reason: "a binary frame".into(),
                            };
                            if !self.deliver(malformed).await {
                                return receiver_stopped();
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            return match frame {
                                Some(frame) => format!(
                                    "the inspector closed the connection: {} {}",
                                    frame.code, frame.reason
                                )
                                .into(),
                                None => "the inspector closed the connection".into(),
                            };
                        }
                        Some(Ok(Message::Ping(_))) => {
                            flushing = true;
                        }
                        Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                        Some(Err(
                            tungstenite::Error::ConnectionClosed
                            | tungstenite::Error::AlreadyClosed,
                        ))
                        | None => {
                            return "the inspector closed the connection".into();
                        }
                        Some(Err(error)) => {
                            return format!("the inspector connection failed: {error}").into();
                        }
                    }
                }
            }
        }
    }

    fn register(&mut self, request: &Outgoing) {
        let owner = request.id;
        self.pending.insert(
            owner,
            Pending {
                session: request.session.clone(),
                target: request.session.clone(),
                owner,
            },
        );
        for (hop, session) in &request.hops {
            self.pending.insert(
                *hop,
                Pending {
                    session: session.clone(),
                    target: request.session.clone(),
                    owner,
                },
            );
        }
    }

    async fn receive(&mut self, text: &str, shared: &Shared) -> bool {
        let incoming = match decode(text) {
            Decoded::Event {
                session,
                method,
                params,
            } => {
                let detached = (method.as_ref() == "NodeWorker.detachedFromWorker")
                    .then(|| {
                        params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(|id| session.worker(id))
                    })
                    .flatten();
                self.deliver(Incoming::Event {
                    session,
                    method,
                    params,
                })
                .await;
                if let Some(worker) = detached {
                    self.detach_worker(&worker, shared).await;
                }
                return !self.stopped;
            }
            Decoded::Malformed { session, reason } => Incoming::Malformed { session, reason },
            Decoded::Reply {
                session,
                id,
                result,
            } => match self.reply(session, id, result, shared) {
                Some(incoming) => incoming,
                None => return !self.stopped,
            },
        };
        self.deliver(incoming).await
    }

    async fn detach_worker(&mut self, worker: &Session, shared: &Shared) {
        let mut requests = Vec::new();
        let before = self.pending.len();
        self.pending.retain(|&id, pending| {
            if !pending.target.path().starts_with(worker.path()) {
                return true;
            }
            if pending.owner == id {
                requests.push((id, pending.session.clone()));
            }
            false
        });
        shared
            .outstanding
            .fetch_sub(before - self.pending.len(), Ordering::Relaxed);
        for (id, session) in requests {
            self.deliver(Incoming::Reply {
                id: RequestId(id),
                session,
                result: Err(CdpError::Closed("the worker session detached".into())),
            })
            .await;
        }
    }

    fn reply(
        &mut self,
        session: Session,
        id: u64,
        result: Result<Value, CdpError>,
        shared: &Shared,
    ) -> Option<Incoming> {
        let owner = match self.pending.get(&id) {
            Some(pending) if pending.session == session => pending.owner,
            _ => {
                return Some(Incoming::Malformed {
                    reason: format!("a reply to no outstanding request: id {id}").into(),
                    session,
                });
            }
        };

        self.pending.remove(&id);
        shared.outstanding.fetch_sub(1, Ordering::Relaxed);
        if owner == id {
            return Some(Incoming::Reply {
                id: RequestId(id),
                session,
                result,
            });
        }

        let Err(error) = result else {
            return None;
        };
        let before = self.pending.len();
        let request = self.pending.remove(&owner);
        self.pending.retain(|_, pending| pending.owner != owner);
        shared
            .outstanding
            .fetch_sub(before - self.pending.len(), Ordering::Relaxed);
        let request = request?;
        Some(Incoming::Reply {
            id: RequestId(owner),
            session: request.session,
            result: Err(error),
        })
    }

    async fn finish(
        &mut self,
        reason: Arc<str>,
        shared: &Shared,
        outgoing: &mut mpsc::Receiver<Outgoing>,
    ) {
        lock(&shared.ended).get_or_insert_with(|| Arc::clone(&reason));
        while let Ok(request) = outgoing.try_recv() {
            self.register(&request);
        }

        let pending = std::mem::take(&mut self.pending);
        shared
            .outstanding
            .fetch_sub(pending.len(), Ordering::Relaxed);
        for (id, entry) in pending {
            if entry.owner != id {
                continue;
            }
            let reply = Incoming::Reply {
                id: RequestId(id),
                session: entry.session,
                result: Err(CdpError::Closed(Arc::clone(&reason))),
            };
            if !self.deliver(reply).await {
                return;
            }
        }
        let answered = self.answered;
        self.deliver(Incoming::Closed { reason, answered }).await;
    }

    async fn deliver(&mut self, incoming: Incoming) -> bool {
        if !self.stopped && !(self.sink)(incoming).await {
            self.stopped = true;
        }
        !self.stopped
    }
}

async fn drive_writer<S>(
    writer: &mut SplitSink<WebSocketStream<S>, Message>,
    pending_text: &mut Option<String>,
) -> tungstenite::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if pending_text.is_some() {
        std::future::poll_fn(|cx| Pin::new(&mut *writer).poll_ready(cx)).await?;
        if let Some(text) = pending_text.take() {
            Pin::new(&mut *writer).start_send(Message::text(text))?;
        }
    }
    writer.flush().await
}

async fn closed_signal(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&closed| closed).await;
}

async fn close_socket<S>(
    writer: &mut SplitSink<WebSocketStream<S>, Message>,
    reader: &mut SplitStream<WebSocketStream<S>>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let run = async {
        match writer.send(Message::Close(None)).await {
            Ok(()) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return true;
            }
            Err(_) => return false,
        }
        while let Some(item) = reader.next().await {
            match item {
                Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    };
    tokio::time::timeout(CLOSE_ANSWER, run)
        .await
        .unwrap_or(false)
}

fn closed_by_caller() -> Arc<str> {
    "closed by microscope".into()
}

fn receiver_stopped() -> Arc<str> {
    "the receiver stopped".into()
}

#[derive(Debug)]
enum Decoded {
    Reply {
        session: Session,
        id: u64,
        result: Result<Value, CdpError>,
    },
    Event {
        session: Session,
        method: Arc<str>,
        params: Value,
    },
    Malformed {
        session: Session,
        reason: Arc<str>,
    },
}

fn decode(text: &str) -> Decoded {
    decode_in(text, Session::main())
}

fn decode_in(text: &str, session: Session) -> Decoded {
    let malformed = |session, reason: &str| Decoded::Malformed {
        session,
        reason: reason.into(),
    };

    let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(text) else {
        return malformed(session, "a message that is not a JSON object");
    };

    if let Some(id) = message.get("id") {
        let Some(id) = id.as_u64() else {
            return malformed(session, "a reply whose id is not an unsigned integer");
        };
        let result = match (message.remove("error"), message.remove("result")) {
            (Some(error), _) => match (
                error.get("code").and_then(Value::as_i64),
                error.get("message").and_then(Value::as_str),
            ) {
                (Some(code), Some(text)) => Err(CdpError::Protocol {
                    code,
                    message: text.into(),
                }),
                _ => Err(CdpError::Malformed(
                    "an error reply without an integer code and a message".into(),
                )),
            },
            (None, Some(result)) => Ok(result),
            (None, None) => Err(CdpError::Malformed(
                "a reply with neither a result nor an error".into(),
            )),
        };
        return Decoded::Reply {
            session,
            id,
            result,
        };
    }

    let Some(Value::String(method)) = message.remove("method") else {
        return malformed(session, "a message with neither an id nor a method");
    };
    let params = message.remove("params").unwrap_or(Value::Null);

    if method != FROM_WORKER {
        return Decoded::Event {
            session,
            method: method.into(),
            params,
        };
    }

    let (Some(worker), Some(inner)) = (
        params.get("sessionId").and_then(Value::as_str),
        params.get("message").and_then(Value::as_str),
    ) else {
        return malformed(
            session,
            "a worker message without a sessionId and a message",
        );
    };
    if session.0.len() >= MAX_SESSION_DEPTH {
        return malformed(session, "a worker message nested too deeply");
    }
    let worker = session.worker(worker);
    decode_in(inner, worker)
}

#[cfg(test)]
mod tests;
