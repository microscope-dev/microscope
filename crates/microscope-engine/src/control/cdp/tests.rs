use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use tungstenite::WebSocket;

use super::*;

const DEADLINE: Duration = Duration::from_secs(10);

type Server = WebSocket<TcpStream>;

fn serve(script: impl FnOnce(TcpStream) + Send + 'static) -> (SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("local address");
    let thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        script(stream);
    });
    (address, thread)
}

fn accept(stream: TcpStream) -> Server {
    tungstenite::accept(stream).expect("server handshake")
}

fn request(server: &mut Server) -> Value {
    loop {
        if let Message::Text(text) = server.read().expect("a request") {
            return serde_json::from_str(text.as_str()).expect("a JSON request");
        }
    }
}

fn reply(server: &mut Server, message: &Value) {
    server
        .send(Message::text(message.to_string()))
        .expect("send");
}

fn tunnel(session: &str, message: &Value) -> Value {
    json!({"method": FROM_WORKER, "params": {"sessionId": session, "message": message.to_string()}})
}

fn untunnel(request: &Value, session: &str) -> Value {
    assert_eq!(request["method"], SEND_TO_WORKER);
    assert_eq!(request["params"]["sessionId"], session);
    let inner = request["params"]["message"]
        .as_str()
        .expect("a tunneled message");
    serde_json::from_str(inner).expect("a JSON tunneled message")
}

fn linger(mut server: Server) {
    while server.read().is_ok() {}
}

struct Client {
    connection: Connection,
    incoming: std_mpsc::Receiver<Incoming>,
}

impl Client {
    fn open(address: SocketAddr) -> Self {
        let (sender, incoming) = std_mpsc::channel();
        let connection = Connection::open(address, "/0f2b5c1e-uuid", move |message| {
            let ok = sender.send(message).is_ok();
            std::future::ready(ok)
        })
        .expect("open");
        Self {
            connection,
            incoming,
        }
    }

    fn next(&self) -> Incoming {
        self.incoming
            .recv_timeout(DEADLINE)
            .expect("an incoming message")
    }

    fn send(&self, session: &Session, method: &str, params: Value) -> RequestId {
        self.connection.send(session, method, params).expect("send")
    }

    fn finish(mut self) {
        self.connection.join();
        assert_eq!(
            self.connection.shared.outstanding.load(Ordering::Relaxed),
            0
        );
        loop {
            match self.incoming.recv_timeout(DEADLINE) {
                Ok(Incoming::Closed { .. } | Incoming::Reply { .. }) => {}
                Ok(other) => panic!("{other:?} after close"),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => panic!("the sink outlived the thread"),
            }
        }
    }
}

fn reply_to(client: &Client) -> (RequestId, Session, Result<Value, CdpError>) {
    match client.next() {
        Incoming::Reply {
            id,
            session,
            result,
        } => (id, session, result),
        other => panic!("expected a reply, got {other:?}"),
    }
}

#[test]
fn requests_before_the_handshake_are_sent_after_it_in_order() {
    let (sent, gate) = std_mpsc::channel::<()>();
    let (address, server) = serve(move |stream| {
        assert!(
            gate.recv_timeout(DEADLINE).is_ok(),
            "open or send waited for the handshake"
        );
        let mut server = accept(stream);
        let mut last = 0;
        for method in ["A.one", "A.two", "A.three"] {
            let request = request(&mut server);
            assert_eq!(request["method"], method);
            let id = request["id"].as_u64().expect("an id");
            assert!(id > last, "ids out of order");
            last = id;
            reply(
                &mut server,
                &json!({"id": id, "result": {"method": method}}),
            );
        }
        linger(server);
    });

    let client = Client::open(address);
    let ids = ["A.one", "A.two", "A.three"]
        .map(|method| client.send(&Session::main(), method, json!({})));
    sent.send(()).expect("the server waits for the sends");

    assert_eq!(client.next(), Incoming::Connected);
    for (id, method) in ids.into_iter().zip(["A.one", "A.two", "A.three"]) {
        assert_eq!(
            reply_to(&client),
            (id, Session::main(), Ok(json!({"method": method})))
        );
    }

    client.finish();
    server.join().expect("server");
}

#[test]
fn nested_worker_requests_are_wrapped_and_unwrapped() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        let outer = request(&mut server);
        let middle = untunnel(&outer, "outer");
        let inner = untunnel(&middle, "inner");
        assert_eq!(inner["method"], "Runtime.evaluate");
        assert_eq!(inner["params"], json!({"expression": "name"}));

        let ids = [&outer, &middle, &inner].map(|message| message["id"].as_u64().expect("an id"));
        assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);

        reply(
            &mut server,
            &json!({"id": inner["id"], "result": {"wrong": true}}),
        );
        reply(&mut server, &json!({"id": outer["id"], "result": {}}));
        reply(
            &mut server,
            &tunnel("outer", &json!({"id": middle["id"], "result": {}})),
        );
        let answer = json!({"id": inner["id"], "result": {"value": "worker"}});
        reply(&mut server, &tunnel("outer", &tunnel("inner", &answer)));
        let paused = json!({"method": "Debugger.paused", "params": {"reason": "other"}});
        reply(&mut server, &tunnel("outer", &tunnel("inner", &paused)));
        linger(server);
    });

    let client = Client::open(address);
    let worker = Session::main().worker("outer").worker("inner");
    let id = client.send(&worker, "Runtime.evaluate", json!({"expression": "name"}));

    assert_eq!(client.next(), Incoming::Connected);
    assert!(matches!(
        client.next(),
        Incoming::Malformed { session, .. } if session == Session::main()
    ));
    assert_eq!(
        reply_to(&client),
        (id, worker.clone(), Ok(json!({"value": "worker"})))
    );
    assert_eq!(
        client.next(),
        Incoming::Event {
            session: worker,
            method: "Debugger.paused".into(),
            params: json!({"reason": "other"}),
        }
    );

    client.finish();
    server.join().expect("server");
}

#[test]
fn a_failed_tunnel_fails_the_request_inside_it() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        let outer = request(&mut server);
        untunnel(&outer, "gone");
        let error = json!({"code": -32602, "message": "No session with given id"});
        reply(&mut server, &json!({"id": outer["id"], "error": error}));
        linger(server);
    });

    let client = Client::open(address);
    let worker = Session::main().worker("gone");
    let id = client.send(&worker, "Runtime.evaluate", json!({}));

    assert_eq!(client.next(), Incoming::Connected);
    let error = CdpError::Protocol {
        code: -32602,
        message: "No session with given id".into(),
    };
    assert_eq!(reply_to(&client), (id, worker, Err(error)));
    assert_eq!(
        client.connection.shared.outstanding.load(Ordering::Relaxed),
        0
    );

    client.finish();
    server.join().expect("server");
}

#[test]
fn a_disconnect_answers_every_outstanding_request() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        for _ in 0..3 {
            request(&mut server);
        }
        drop(server);
    });

    let client = Client::open(address);
    let ids = ["A.one", "A.two", "A.three"]
        .map(|method| client.send(&Session::main(), method, json!({})));
    assert_eq!(client.next(), Incoming::Connected);
    for id in ids {
        let (replied, session, result) = reply_to(&client);
        assert_eq!((replied, session), (id, Session::main()));
        assert!(matches!(result, Err(CdpError::Closed(_))), "{result:?}");
    }
    assert!(matches!(client.next(), Incoming::Closed { .. }));
    assert_eq!(
        client.incoming.recv_timeout(DEADLINE),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        client
            .connection
            .send(&Session::main(), "A.four", json!({})),
        Err(CdpError::Closed(_))
    ));

    client.finish();
    server.join().expect("server");
}

#[test]
fn a_detached_worker_answers_its_requests_and_releases_nested_envelopes() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        let outer = request(&mut server);
        let nested = untunnel(&outer, "gone");
        let _ = untunnel(&nested, "inner");
        let answered = request(&mut server);
        let inner = untunnel(&answered, "gone");

        reply(
            &mut server,
            &tunnel(
                "gone",
                &json!({"id": inner["id"], "result": {"done": true}}),
            ),
        );
        reply(
            &mut server,
            &json!({"method": "NodeWorker.detachedFromWorker", "params": {"sessionId": "gone"}}),
        );
        let live = request(&mut server);
        reply(
            &mut server,
            &json!({"id": live["id"], "result": {"live": true}}),
        );
        linger(server);
    });
    let client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);
    let gone = Session::main().worker("gone");
    let nested = gone.worker("inner");
    let pending = client.send(&nested, "Runtime.evaluate", json!({}));
    let completed = client.send(&gone, "Runtime.evaluate", json!({}));
    assert_eq!(
        reply_to(&client),
        (completed, gone, Ok(json!({"done": true})))
    );
    assert!(
        matches!(client.next(), Incoming::Event { method, .. } if &*method == "NodeWorker.detachedFromWorker")
    );
    let (id, session, result) = reply_to(&client);
    assert_eq!((id, session), (pending, nested));
    assert!(matches!(result, Err(CdpError::Closed(_))), "{result:?}");
    assert_eq!(
        client.connection.shared.outstanding.load(Ordering::Relaxed),
        0
    );
    let live = client.send(&Session::main(), "Runtime.evaluate", json!({}));
    assert_eq!(
        reply_to(&client),
        (live, Session::main(), Ok(json!({"live": true})))
    );
    client.finish();
    server.join().expect("server");
}

#[test]
fn malformed_input_leaves_the_connection_working() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        let request = request(&mut server);
        server.send(Message::text("not json")).expect("send");
        server.send(Message::binary(vec![1, 2, 3])).expect("send");
        reply(&mut server, &json!({"id": 999_999, "result": {}}));
        reply(&mut server, &json!({"neither": "id nor method"}));
        reply(&mut server, &tunnel("worker", &json!({"id": 1})));
        reply(
            &mut server,
            &json!({"id": request["id"], "result": {"value": 1}}),
        );
        linger(server);
    });

    let client = Client::open(address);
    let id = client.send(&Session::main(), "Runtime.evaluate", json!({}));
    assert_eq!(client.next(), Incoming::Connected);
    for _ in 0..5 {
        let next = client.next();
        assert!(matches!(next, Incoming::Malformed { .. }), "{next:?}");
    }
    assert_eq!(
        reply_to(&client),
        (id, Session::main(), Ok(json!({"value": 1})))
    );

    client.finish();
    server.join().expect("server");
}

#[test]
fn close_ends_the_task_and_answers_outstanding_requests() {
    let (address, server) = serve(|stream| linger(accept(stream)));

    let mut client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);
    let id = client.send(&Session::main(), "Runtime.evaluate", json!({}));
    client.connection.close();
    client.connection.close();
    client.connection.join();

    let (replied, _, result) = reply_to(&client);
    assert_eq!(replied, id);
    assert!(matches!(result, Err(CdpError::Closed(_))), "{result:?}");
    assert!(matches!(client.next(), Incoming::Closed { .. }));
    assert_eq!(
        client.incoming.recv_timeout(DEADLINE),
        Err(RecvTimeoutError::Disconnected)
    );

    client.finish();
    server.join().expect("server");
}

#[test]
fn a_close_answered_before_a_late_frame_counts_as_answered() {
    let (address, server) = serve(|stream| {
        let mut server = accept(stream);
        while !matches!(server.read().expect("the close"), Message::Close(_)) {}
        assert!(matches!(
            server.flush(),
            Err(tungstenite::Error::ConnectionClosed)
        ));

        let mut stream = server.into_inner();
        stream
            .write_all(&[0x81, 0x02, b'{', b'}'])
            .expect("a late frame");
        while stream.read(&mut [0; 64]).is_ok_and(|read| read > 0) {}
    });

    let mut client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);
    client.connection.close();
    client.connection.join();

    let Incoming::Closed { answered, .. } = client.next() else {
        panic!("expected the connection to close");
    };
    assert!(answered);
    client.finish();
    server.join().expect("server");
}

#[test]
fn a_full_queue_fails_without_blocking() {
    let (accepted_tx, accepted_rx) = std_mpsc::channel();
    let (address, server) = serve(move |mut stream| {
        let _ = accepted_tx.send(());
        let mut buffer = [0; 4096];
        while stream.read(&mut buffer).is_ok_and(|read| read > 0) {}
    });

    let client = Client::open(address);
    for _ in 0..QUEUE_LENGTH {
        client.send(&Session::main(), "A.queued", json!({}));
    }
    assert_eq!(
        client
            .connection
            .send(&Session::main(), "A.dropped", json!({})),
        Err(CdpError::QueueFull)
    );

    // Wait until the server thread has accepted the TCP connection before
    // closing, otherwise closing while non-blocking connect() is still in
    // SYN_SENT aborts the handshake and leaves `listener.accept()` blocked.
    // The server never replies to the WebSocket upgrade, so no queued request
    // can drain before `close()`.
    accepted_rx
        .recv_timeout(DEADLINE)
        .expect("server accepted connection");

    client.connection.close();
    for _ in 0..QUEUE_LENGTH {
        assert!(matches!(reply_to(&client).2, Err(CdpError::Closed(_))));
    }
    assert!(matches!(client.next(), Incoming::Closed { .. }));

    client.finish();
    server.join().expect("server");
}

struct BackpressureStream {
    blocked: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for BackpressureStream {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncWrite for BackpressureStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.blocked.load(Ordering::Acquire) {
            let waker = cx.waker().clone();
            let wake = Arc::clone(&self.wake);
            tokio::spawn(async move {
                wake.notified().await;
                waker.wake();
            });
            return Poll::Pending;
        }
        lock(&self.bytes).extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn queued_requests_progress_after_write_backpressure() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let wake = Arc::new(tokio::sync::Notify::new());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let stream = BackpressureStream {
            blocked: Arc::clone(&blocked),
            wake: Arc::clone(&wake),
            bytes: Arc::clone(&bytes),
        };
        let socket = WebSocketStream::from_raw_socket(
            stream,
            tungstenite::protocol::Role::Client,
            Some(WebSocketConfig::default().write_buffer_size(0)),
        )
        .await;
        let (sender, mut outgoing) = mpsc::channel(2);
        for id in 1..=2 {
            sender
                .try_send(Outgoing {
                    id,
                    session: Session::main(),
                    hops: Vec::new(),
                    text: json!({"id": id, "method": "A.queued"}).to_string(),
                })
                .expect("queue");
        }
        let shared = Arc::new(Shared {
            ended: Mutex::new(None),
            next_id: AtomicU64::new(3),
            outstanding: AtomicUsize::new(2),
        });
        let (close_tx, close_rx) = watch::channel(false);
        let task_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            let mut transport = Transport {
                sink: |_| std::future::ready(true),
                pending: BTreeMap::new(),
                stopped: false,
                answered: false,
            };
            let _ = transport
                .serve_socket(socket, &task_shared, &mut outgoing, close_rx)
                .await;
        });

        tokio::task::yield_now().await;
        assert!(lock(&bytes).is_empty(), "blocked stream must hold writes");
        blocked.store(false, Ordering::Release);
        wake.notify_waiters();

        let started = std::time::Instant::now();
        while started.elapsed() < DEADLINE {
            let snapshot = lock(&bytes).clone();
            let mut server = WebSocket::from_raw_socket(
                io::Cursor::new(snapshot),
                tungstenite::protocol::Role::Server,
                None,
            );
            let mut seen = Vec::new();
            while let Ok(Message::Text(text)) = server.read() {
                if let Ok(value) = serde_json::from_str::<Value>(text.as_str()) {
                    seen.push(value["id"].as_u64().unwrap_or(0));
                }
            }
            if seen == [1, 2] {
                let _ = close_tx.send(true);
                let _ = task.await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("both queued requests must be written once backpressure clears");
    });
}

#[test]
fn outstanding_requests_are_bounded_after_the_queue_drains() {
    let (received, requests) = std_mpsc::channel();
    let (answer, answers) = std_mpsc::channel();
    let (address, server) = serve(move |stream| {
        let mut server = accept(stream);
        let mut ids = Vec::new();
        for _ in 0..MAX_OUTSTANDING {
            let message = request(&mut server);
            ids.push(message["id"].clone());
            received.send(()).expect("received request");
        }
        answers.recv_timeout(DEADLINE).expect("answer one");
        reply(&mut server, &json!({"id": ids[0], "result": {}}));
        let last = request(&mut server);
        reply(&mut server, &json!({"id": last["id"], "result": {}}));
        linger(server);
    });
    let client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);
    let mut ids = Vec::new();
    for _ in 0..MAX_OUTSTANDING {
        ids.push(client.send(&Session::main(), "A.pending", json!({})));
        requests
            .recv_timeout(DEADLINE)
            .expect("server read request");
    }
    assert_eq!(
        client
            .connection
            .send(&Session::main(), "A.excess", json!({})),
        Err(CdpError::OutstandingFull)
    );
    answer.send(()).expect("allow reply");
    assert_eq!(reply_to(&client).0, ids[0]);
    let last = client.send(&Session::main(), "A.recovered", json!({}));
    assert_eq!(reply_to(&client).0, last);
    client.finish();
    server.join().expect("server");
}

#[test]
fn outstanding_worker_envelopes_are_bounded_until_they_reply() {
    let (received, requests) = std_mpsc::channel();
    let (answer, answers) = std_mpsc::channel();
    let (address, server) = serve(move |stream| {
        let mut server = accept(stream);
        let mut wrappers = Vec::new();
        for _ in 0..MAX_OUTSTANDING - 1 {
            let outer = request(&mut server);
            let inner = untunnel(&outer, "worker");
            wrappers.push(outer["id"].clone());
            reply(
                &mut server,
                &tunnel("worker", &json!({"id": inner["id"], "result": {}})),
            );
            received.send(()).expect("received request");
        }
        answers.recv_timeout(DEADLINE).expect("answer wrapper");
        reply(&mut server, &json!({"id": wrappers[0], "result": {}}));
        let last = request(&mut server);
        reply(&mut server, &json!({"id": last["id"], "result": {}}));
        linger(server);
    });
    let client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);
    let worker = Session::main().worker("worker");

    for _ in 0..MAX_OUTSTANDING - 1 {
        let id = client.send(&worker, "A.pending", json!({}));
        requests
            .recv_timeout(DEADLINE)
            .expect("server read request");
        assert_eq!(reply_to(&client).0, id);
    }
    assert_eq!(
        client.connection.send(&worker, "A.excess", json!({})),
        Err(CdpError::OutstandingFull)
    );

    let main = client.send(&Session::main(), "A.last", json!({}));
    answer.send(()).expect("allow wrapper reply");
    assert_eq!(reply_to(&client).0, main);
    client.finish();
    server.join().expect("server");
}

#[test]
fn a_refused_connection_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("local address");
    drop(listener);

    let client = Client::open(address);
    let Incoming::Closed { reason, .. } = client.next() else {
        panic!("expected Closed");
    };
    assert!(reason.starts_with("cannot connect"), "{reason}");
    client.finish();
}

#[test]
fn sessions_nest_only_so_deep() {
    let (address, server) = serve(|stream| linger(accept(stream)));
    let client = Client::open(address);
    assert_eq!(client.next(), Incoming::Connected);

    let mut session = Session::main();
    for _ in 0..=MAX_SESSION_DEPTH {
        session = session.worker("w");
    }
    assert_eq!(
        client.connection.send(&session, "A.deep", json!({})),
        Err(CdpError::TooDeep)
    );

    let mut message = json!({"method": "Debugger.paused"});
    for _ in 0..=MAX_SESSION_DEPTH {
        message = tunnel("w", &message);
    }
    assert!(matches!(
        decode(&message.to_string()),
        Decoded::Malformed { session, .. } if session.path().len() == MAX_SESSION_DEPTH
    ));

    client.finish();
    server.join().expect("server");
}
