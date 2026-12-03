//! Serves one remote debug session for `microscope agent run`: attaches to the process services
//! named, then moves frames between the tunnel and a hub of its own, the same hub `microscope
//! web` uses. Ending the session detaches from the process; it never kills it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use microscope::agent::client::TunnelReply;
use microscope::agent::debug::wire::{Down, MAX_RECORD, Role as WireRole, Up};
use microscope::agent::debug::{Launcher, Session, Tunnel};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::auth::Role;
use super::hub::{Frame, FromPage, Hub};

/// Pages one session serves at once; services allows the same.
const MAX_PAGES: usize = 16;
/// Records waiting to go up before pages wait for the tunnel.
const UP_QUEUE: usize = 1024;
/// Bytes one up post carries at most, so one slow drawing does not hold up the rest for long.
const UP_BATCH: usize = 4 * 1024 * 1024;
/// How many times a failed post is tried before the session gives up on the server.
const UP_TRIES: u32 = 10;
const RETRY: Duration = Duration::from_millis(500);
const CHECK: Duration = Duration::from_millis(200);

/// The launcher `microscope agent run` gets: each session runs on a thread of its own.
pub fn launcher() -> Launcher {
    Arc::new(|session: Session| {
        let id = session.id;
        let spawned = std::thread::Builder::new()
            .name(format!("microscope-debug-{id}"))
            .spawn(move || serve(session));
        if let Err(error) = spawned {
            // The session went with the closure, so the registry is already free again.
            log(&format!("cannot start remote debug session {id}: {error}"));
        }
    })
}

fn log(message: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "microscope agent: {message}");
}

fn serve(session: Session) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("microscope-debug")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let reason = format!("the agent could not start the debugger: {error}");
            let _ = session.up(&[Up::Ended { reason }]);
            return;
        }
    };
    let reason = runtime.block_on(run(&session));
    // A down poll may still be waiting on the server; it ends on its own.
    runtime.shutdown_background();
    log(&format!(
        "remote debug session {} ended: {reason}",
        session.id
    ));
    // Best effort: services ends the session itself when the agent goes quiet.
    let _ = session.up(&[Up::Ended { reason }]);
    // Frees the agent's slot for the next session.
    drop(session);
}

/// Runs the session until it ends, detaches, and says why it ended.
async fn run(session: &Session) -> String {
    let (hub, mut ended) = Hub::remote();
    let pid = session.pid.get();
    // Landing stopped, as a local attach does, lets the controller set breakpoints first.
    if let Err(error) = hub
        .load("attach", json!({"pid": pid, "stopOnEntry": true}))
        .await
    {
        hub.shutdown().await;
        return format!("could not attach to pid {pid}: {error:#}");
    }
    if !matches!(
        tokio::task::spawn_blocking({
            let tunnel = session.tunnel();
            move || tunnel.up(&[Up::Attached])
        })
        .await,
        Ok(TunnelReply::Done(()))
    ) {
        hub.shutdown().await;
        return "the server did not hear that the agent attached".to_owned();
    }

    let (ups, up_queue) = mpsc::channel::<Up>(UP_QUEUE);
    let (downs_tx, mut downs) = mpsc::channel::<Result<Vec<Down>, String>>(4);
    let uploader = tokio::task::spawn_blocking({
        let tunnel = session.tunnel();
        move || upload(&tunnel, up_queue)
    });
    let stop = Arc::new(AtomicBool::new(false));
    tokio::task::spawn_blocking({
        let tunnel = session.tunnel();
        let stop = Arc::clone(&stop);
        move || download(&tunnel, &stop, &downs_tx)
    });

    let mut pages: BTreeMap<u32, u64> = BTreeMap::new();
    let mut check = tokio::time::interval(CHECK);
    let reason = loop {
        tokio::select! {
            got = downs.recv() => match got {
                Some(Ok(batch)) => {
                    if let Some(reason) = apply(&hub, &mut pages, &ups, batch).await {
                        break reason;
                    }
                }
                Some(Err(reason)) => break reason,
                None => break "the tunnel to the server closed".to_owned(),
            },
            changed = ended.changed() => {
                if changed.is_err() || *ended.borrow() {
                    break "the debug session ended, most likely because the program exited".to_owned();
                }
            }
            _ = check.tick() => {
                if session.should_stop() {
                    break "the agent stopped or remote debugging was turned off".to_owned();
                }
                if uploader.is_finished() {
                    break "the agent lost the server".to_owned();
                }
            }
        }
    };

    // Detach first, so the process runs on whatever happens to the tunnel.
    hub.shutdown().await;
    stop.store(true, Ordering::Relaxed);
    drop(downs);
    drop(ups);
    let _ = uploader.await;
    reason
}

/// Applies what services sent. Returns why the session must end, if it must.
async fn apply(
    hub: &Hub,
    pages: &mut BTreeMap<u32, u64>,
    ups: &mpsc::Sender<Up>,
    batch: Vec<Down>,
) -> Option<String> {
    for down in batch {
        match down {
            Down::Join { page, role } => {
                if pages.contains_key(&page) || pages.len() >= MAX_PAGES {
                    continue;
                }
                let role = match role {
                    WireRole::Control => Role::Control,
                    WireRole::View => Role::View,
                };
                let (client, frames) = hub.join(role, Value::Null, env!("CARGO_PKG_VERSION"));
                pages.insert(page, client);
                tokio::spawn(forward(page, frames, ups.clone()));
            }
            Down::Text { page, text } => {
                let Some(&client) = pages.get(&page) else {
                    continue;
                };
                // A malformed request is the page's problem; the hub answers nothing to it.
                if let Ok(request) = serde_json::from_slice::<FromPage>(&text) {
                    hub.receive(client, request).await;
                }
            }
            Down::Leave { page } => {
                if let Some(client) = pages.remove(&page) {
                    hub.leave(client);
                }
            }
            Down::End { reason } => return Some(reason),
        }
    }
    None
}

/// Sends one page's frames up the tunnel until the hub drops the page.
async fn forward(page: u32, mut frames: mpsc::Receiver<Frame>, ups: mpsc::Sender<Up>) {
    while let Some(frame) = frames.recv().await {
        if ups.send(record(page, frame)).await.is_err() {
            return;
        }
    }
}

/// The record one frame goes up as. One too big for the wire becomes a notice instead.
fn record(page: u32, frame: Frame) -> Up {
    match frame {
        Frame::Text(text) if text.len() <= MAX_RECORD => Up::Text {
            page,
            text: text.into_bytes(),
        },
        Frame::Binary(bytes) if bytes.len() <= MAX_RECORD => Up::Binary { page, bytes },
        // The request times out on the page instead of hanging; this says why.
        Frame::Text(_) | Frame::Binary(_) => {
            let notice = json!({"type": "event", "event": "microscope/notice", "body": {
                "level": "error",
                "message": "an answer was too big to send through the server",
            }});
            Up::Text {
                page,
                text: notice.to_string().into_bytes(),
            }
        }
    }
}

/// Posts records in batches until the queue closes or the server is lost.
fn upload(tunnel: &Tunnel, mut queue: mpsc::Receiver<Up>) {
    while let Some(first) = queue.blocking_recv() {
        let mut size = first.size();
        let mut batch = vec![first];
        while size < UP_BATCH {
            match queue.try_recv() {
                Ok(next) => {
                    size = size.saturating_add(next.size());
                    batch.push(next);
                }
                Err(_) => break,
            }
        }
        let mut tries = 0;
        loop {
            match tunnel.up(&batch) {
                TunnelReply::Done(()) => break,
                TunnelReply::Retry(_) if tries < UP_TRIES => {
                    tries += 1;
                    std::thread::sleep(RETRY);
                }
                TunnelReply::Gone | TunnelReply::Retry(_) => return,
            }
        }
    }
}

/// Long-polls for what pages sent until the server forgets the session.
fn download(tunnel: &Tunnel, stop: &AtomicBool, downs: &mpsc::Sender<Result<Vec<Down>, String>>) {
    let mut failures = 0_u32;
    loop {
        if stop.load(Ordering::Relaxed) || downs.is_closed() {
            return;
        }
        let sent = match tunnel.down() {
            TunnelReply::Done(batch) => {
                failures = 0;
                if batch.is_empty() {
                    continue;
                }
                downs.blocking_send(Ok(batch))
            }
            TunnelReply::Gone => {
                let _ = downs.blocking_send(Err("the server ended the session".to_owned()));
                return;
            }
            TunnelReply::Retry(error) => {
                failures += 1;
                if failures > UP_TRIES {
                    let _ = downs.blocking_send(Err(format!("the agent lost the server: {error}")));
                    return;
                }
                std::thread::sleep(RETRY);
                Ok(())
            }
        };
        if sent.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_too_big_for_the_wire_goes_up_as_a_notice() {
        let huge = MAX_RECORD + 1;
        for frame in [Frame::Text("x".repeat(huge)), Frame::Binary(vec![0; huge])] {
            let Up::Text { page: 7, text } = record(7, frame) else {
                panic!("not a text record for page 7");
            };
            let notice: Value = serde_json::from_slice(&text).expect("JSON");
            assert_eq!(notice["event"], "microscope/notice");
            // Encoding asserts the limit, so this would panic for the original frame.
            let _ = microscope::agent::debug::wire::encode_up(&[Up::Text { page: 7, text }]);
        }

        let fits = "y".repeat(MAX_RECORD);
        assert!(
            matches!(record(1, Frame::Text(fits)), Up::Text { text, .. } if text.len() == MAX_RECORD)
        );
    }
}
