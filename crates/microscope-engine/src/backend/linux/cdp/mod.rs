//! Dedicated-thread Chrome `DevTools` Protocol (`CDP`) `WebSocket` transport with nested
//! `NodeWorker` session tunneling (`sendMessageToWorker` / `receivedMessageFromWorker`).

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use rustix::event::{EventfdFlags, PollFd, PollFlags};
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketFlags, SocketType};
use serde_json::{Value, json};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{HandshakeError, Message, WebSocket};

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
    queue: SyncSender<Outgoing>,
    #[cfg(test)]
    thread: Option<thread::JoinHandle<()>>,
}

struct Shared {
    ended: Mutex<Option<Arc<str>>>,
    closing: AtomicBool,
    next_id: AtomicU64,

    outstanding: AtomicUsize,

    wake: OwnedFd,
}

struct Outgoing {
    id: u64,
    session: Session,

    hops: Vec<(u64, Session)>,
    text: String,
}

impl Connection {
    pub(super) fn open(
        address: SocketAddr,
        path: &str,
        sink: impl FnMut(Incoming) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let wake = rustix::event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        let shared = Arc::new(Shared {
            ended: Mutex::new(None),
            closing: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            outstanding: AtomicUsize::new(0),
            wake,
        });

        let (queue, outgoing) = mpsc::sync_channel(QUEUE_LENGTH);
        let mut transport = Transport {
            sink: Box::new(sink),
            pending: BTreeMap::new(),
            stopped: false,
            answered: false,
        };
        let path = path.to_owned();
        let thread_shared = Arc::clone(&shared);

        let thread = thread::Builder::new().name("cdp".into()).spawn(move || {
            let reason = transport.serve(address, &path, &thread_shared, &outgoing);
            transport.finish(reason, &thread_shared, &outgoing);
        })?;

        #[cfg(not(test))]
        drop(thread);

        Ok(Self {
            shared,
            queue,
            #[cfg(test)]
            thread: Some(thread),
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
            Err(TrySendError::Disconnected(_)) => {
                return Err(CdpError::Closed("the transport thread ended".into()));
            }
        }

        self.shared.wake();
        Ok(RequestId(id))
    }

    pub(super) fn close(&self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.wake();
    }

    #[cfg(test)]
    pub(super) fn last_id(&self) -> u64 {
        self.shared.next_id.load(Ordering::Relaxed) - 1
    }

    #[cfg(test)]
    fn join(&mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            assert!(thread.join().is_ok(), "the transport thread panicked");
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

impl Shared {
    fn wake(&self) {
        let _ = rustix::io::write(&self.wake, &1_u64.to_ne_bytes());
    }

    fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Re-arms `TCP_QUICKACK` after every read so loopback `CDP` request/reply exchanges do not
/// stall on Linux's 40 ms delayed-ACK timer.
struct QuickAck(TcpStream);

impl Read for QuickAck {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buffer)?;
        if read > 0 {
            rustix::net::sockopt::set_tcp_quickack(&self.0, true)?;
        }
        Ok(read)
    }
}

impl Write for QuickAck {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

struct Pending {
    session: Session,

    target: Session,

    owner: u64,
}

struct Transport {
    sink: Box<dyn FnMut(Incoming) -> bool + Send>,
    pending: BTreeMap<u64, Pending>,
    stopped: bool,

    answered: bool,
}

impl Transport {
    fn serve(
        &mut self,
        address: SocketAddr,
        path: &str,
        shared: &Shared,
        outgoing: &Receiver<Outgoing>,
    ) -> Arc<str> {
        let stream = match connect(address, shared) {
            Ok(Some(stream)) => stream,
            Ok(None) => return closed_by_caller(),
            Err(error) => return format!("cannot connect to {address}: {error}").into(),
        };
        let mut socket = match handshake(stream, address, path, shared) {
            Ok(Some(socket)) => socket,
            Ok(None) => return closed_by_caller(),
            Err(reason) => return reason,
        };

        if !self.deliver(Incoming::Connected) {
            return receiver_stopped();
        }

        loop {
            if shared.closing() {
                self.answered = close(&mut socket);
                return closed_by_caller();
            }

            let blocked = match self.write_requests(&mut socket, outgoing) {
                Ok(waiting) => waiting,
                Err(error) => return format!("cannot write a request: {error}").into(),
            };

            let flags = if blocked {
                PollFlags::IN | PollFlags::OUT
            } else {
                PollFlags::IN
            };
            match wait(socket.get_ref().0.as_fd(), flags, shared) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => return format!("cannot poll the inspector socket: {error}").into(),
            }

            loop {
                match socket.read() {
                    Ok(Message::Text(text)) => {
                        if !self.receive(text.as_str(), shared) {
                            return receiver_stopped();
                        }
                    }
                    Ok(Message::Binary(_)) => {
                        let malformed = Incoming::Malformed {
                            session: Session::main(),
                            reason: "a binary frame".into(),
                        };
                        if !self.deliver(malformed) {
                            return receiver_stopped();
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        return match frame {
                            Some(frame) => format!(
                                "the inspector closed the connection: {} {}",
                                frame.code, frame.reason
                            )
                            .into(),
                            None => "the inspector closed the connection".into(),
                        };
                    }

                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                    Err(tungstenite::Error::Io(error))
                        if error.kind() == io::ErrorKind::WouldBlock =>
                    {
                        break;
                    }
                    Err(
                        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                    ) => {
                        return "the inspector closed the connection".into();
                    }
                    Err(error) => {
                        return format!("the inspector connection failed: {error}").into();
                    }
                }
            }
        }
    }

    fn write_requests(
        &mut self,
        socket: &mut WebSocket<impl Read + Write>,
        outgoing: &Receiver<Outgoing>,
    ) -> tungstenite::Result<bool> {
        match socket.flush() {
            Ok(()) => {}
            Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(true);
            }
            Err(error) => return Err(error),
        }
        while let Ok(request) = outgoing.try_recv() {
            self.register(&request);
            match socket.write(Message::text(request.text)) {
                Ok(()) => {}
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(true);
                }
                Err(error) => return Err(error),
            }
        }
        match socket.flush() {
            Ok(()) => Ok(false),
            Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(true)
            }
            Err(error) => Err(error),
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

    fn receive(&mut self, text: &str, shared: &Shared) -> bool {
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
                });
                if let Some(worker) = detached {
                    self.detach_worker(&worker, shared);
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
        self.deliver(incoming)
    }

    fn detach_worker(&mut self, worker: &Session, shared: &Shared) {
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
            });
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

    fn finish(&mut self, reason: Arc<str>, shared: &Shared, outgoing: &Receiver<Outgoing>) {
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
            if !self.deliver(reply) {
                return;
            }
        }
        let answered = self.answered;
        self.deliver(Incoming::Closed { reason, answered });
    }

    fn deliver(&mut self, incoming: Incoming) -> bool {
        if !self.stopped && !(self.sink)(incoming) {
            self.stopped = true;
        }
        !self.stopped
    }
}

fn close(socket: &mut WebSocket<QuickAck>) -> bool {
    let deadline = std::time::Instant::now() + CLOSE_ANSWER;
    match socket.close(None) {
        Ok(()) => {}
        Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return false,
    }

    loop {
        let flags = match socket.flush() {
            Ok(()) => PollFlags::IN,
            Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                PollFlags::IN | PollFlags::OUT
            }
            Err(tungstenite::Error::ConnectionClosed) => return true,
            Err(_) => return false,
        };

        loop {
            match socket.read() {
                Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return true,
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    break;
                }
                Err(_) => return false,
            }
        }

        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        let Ok(left) = rustix::event::Timespec::try_from(left) else {
            return false;
        };
        let mut fds = [PollFd::from_borrowed_fd(socket.get_ref().0.as_fd(), flags)];
        match rustix::event::poll(&mut fds, Some(&left)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

fn closed_by_caller() -> Arc<str> {
    "closed by microscope".into()
}

fn receiver_stopped() -> Arc<str> {
    "the receiver stopped".into()
}

fn connect(address: SocketAddr, shared: &Shared) -> io::Result<Option<TcpStream>> {
    let family = if address.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    let socket = rustix::net::socket_with(
        family,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    match rustix::net::connect(&socket, &address) {
        Ok(()) | Err(Errno::INPROGRESS) => {}
        Err(error) => return Err(error.into()),
    }

    while !wait(socket.as_fd(), PollFlags::OUT, shared)? {
        if shared.closing() {
            return Ok(None);
        }
    }
    rustix::net::sockopt::socket_error(&socket)??;

    let stream = TcpStream::from(socket);
    stream.set_nodelay(true)?;
    Ok(Some(stream))
}

fn handshake(
    stream: TcpStream,
    address: SocketAddr,
    path: &str,
    shared: &Shared,
) -> Result<Option<WebSocket<QuickAck>>, Arc<str>> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let url = format!("ws://{address}{path}");
    let mut attempt = tungstenite::client::client_with_config(url, QuickAck(stream), Some(config));

    loop {
        match attempt {
            Ok((socket, _)) => return Ok(Some(socket)),
            Err(HandshakeError::Failure(error)) => {
                return Err(format!("the WebSocket handshake failed: {error}").into());
            }
            Err(HandshakeError::Interrupted(middle)) => {
                loop {
                    match wait(middle.get_ref().get_ref().0.as_fd(), PollFlags::IN, shared) {
                        Ok(true) => break,
                        Ok(false) if shared.closing() => return Ok(None),
                        Ok(false) => {}
                        Err(error) => {
                            return Err(format!("cannot poll the inspector socket: {error}").into());
                        }
                    }
                }
                attempt = middle.handshake();
            }
        }
    }
}

fn wait(socket: BorrowedFd<'_>, flags: PollFlags, shared: &Shared) -> io::Result<bool> {
    if shared.closing() {
        return Ok(false);
    }
    let mut fds = [
        PollFd::from_borrowed_fd(socket, flags),
        PollFd::new(&shared.wake, PollFlags::IN),
    ];
    loop {
        match rustix::event::poll(&mut fds, None) {
            Ok(_) => break,
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }

    if !fds[1].revents().is_empty() {
        let mut count = [0; 8];

        let _ = rustix::io::read(&shared.wake, &mut count);
    }
    Ok(!fds[0].revents().is_empty())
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
