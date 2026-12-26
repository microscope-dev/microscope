use microscope::{
    BreakpointOptions, BreakpointSpec, ExceptionStops, ExitStatus, LineNumber, StepKind,
    StopReason, ThreadId,
};

use crate::oracle;
use crate::session::{MATRIX, NodeSession};
use crate::support::node;

const FIXTURE: &str = "workers.js";
const CRUNCH: u32 = 5;
const AFTER: u32 = 6;
const THROWN: u32 = 11;

fn at_crunch() -> (BreakpointSpec, BreakpointOptions) {
    (
        BreakpointSpec::Source {
            path: node::fixture(FIXTURE),
            line: LineNumber::new(u64::from(CRUNCH)).expect("a line"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )
}

async fn where_stopped(session: &NodeSession, name: &str) -> (ThreadId, String) {
    let snapshot = session
        .scenario
        .operation("snapshot", session.scenario.handle().snapshot())
        .await;
    let thread = match snapshot.selected {
        Some(microscope::ExecutionContext::Thread(thread)) => thread,
        other => panic!("{}: selected {other:?}", session.context()),
    };
    let variables = session
        .scenario
        .operation("variables", session.scenario.handle().variables())
        .await;
    let value = variables
        .variables
        .iter()
        .find(|variable| &*variable.name == name)
        .map_or_else(
            || "absent".to_owned(),
            |variable| match &variable.state {
                microscope::VariableState::Available {
                    presentation: Some(presentation),
                    ..
                } => presentation.summary.to_string(),
                other => format!("{other:?}"),
            },
        );
    (thread, value)
}

async fn main_thread(session: &NodeSession) -> ThreadId {
    let snapshot = session
        .scenario
        .operation("snapshot", session.scenario.handle().snapshot())
        .await;
    match snapshot.inferior {
        microscope::InferiorState::Stopped { process_id, .. } => ThreadId::new(process_id.get()),
        other => panic!("{}: not stopped: {other:?}", session.context()),
    }
}

pub async fn worker_lies(entry: &str) -> Vec<String> {
    let mut lies = Vec::new();
    let (mut session, reason, _events) =
        NodeSession::launch_to_stop(entry, FIXTURE, vec![at_crunch()]).await;
    let context = session.context();
    let main = main_thread(&session).await;
    let pause = oracle::selected(&session.scenario).await;
    let (thread, n) = where_stopped(&session, "n").await;
    if !matches!(reason, StopReason::Breakpoint { address: None, .. })
        || pause.line != CRUNCH
        || thread == main
        || n != "6"
    {
        lies.push(format!(
            "{context}: {reason:?} at {pause} on {thread:?} (main {main:?}), n = {n}"
        ));
    }
    let reason = session.scenario.step_to_stop(StepKind::OverSource).await;
    let pause = oracle::selected(&session.scenario).await;
    let (stepped, squared) = where_stopped(&session, "squared").await;
    if !matches!(reason, StopReason::Step { .. })
        || pause.line != AFTER
        || stepped != thread
        || squared != "36"
    {
        lies.push(format!(
            "{context}: the step ended {reason:?} at {pause} on {stepped:?}, squared = {squared}"
        ));
    }
    let reason = session.scenario.resume_to_stop().await;
    if reason != StopReason::Exited(ExitStatus::Code(0)) || !session.output().contains("RESULT 37")
    {
        lies.push(format!("{context}: ended {reason:?}\n{}", session.output()));
    }
    session.shutdown().await;
    lies
}

#[tokio::test]
async fn a_worker_stops_and_steps_on_its_own_thread() {
    let mut lies = Vec::new();
    for entry in MATRIX {
        lies.extend(worker_lies(entry).await);
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

pub async fn check_pauses_at_once(entry: &str) {
    let session = NodeSession::unlaunched_with(entry, FIXTURE, &["both"]);
    let (mut session, mut reason, _events) = session.run_to_stop(vec![at_crunch()]).await;
    let context = session.context();
    let main = main_thread(&session).await;
    let mut seen = Vec::new();
    while let StopReason::Breakpoint { address: None, .. } = reason {
        let (thread, n) = where_stopped(&session, "n").await;
        seen.push((thread == main, n));
        assert!(seen.len() <= 5, "{context}: too many stops");
        reason = session.scenario.resume_to_stop().await;
    }
    seen.sort();
    let expected = [
        (false, "6"),
        (false, "7"),
        (false, "8"),
        (false, "9"),
        (true, "2"),
    ]
    .map(|(main, n)| (main, n.to_owned()));
    assert_eq!(seen, expected, "{context}: (main, n), then {reason:?}");
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)), "{context}");
    session.shutdown().await;
}

#[tokio::test]
async fn isolates_pausing_at_once_stop_each_on_its_thread() {
    for entry in MATRIX {
        check_pauses_at_once(entry).await;
    }
}

#[tokio::test]
async fn an_exception_in_a_worker_stops_on_its_thread() {
    let mut lies = Vec::new();
    for entry in MATRIX {
        let session = NodeSession::unlaunched(entry, FIXTURE);
        let stops = ExceptionStops::NONE
            .with("javascript-thrown", true)
            .expect("a filter");
        session
            .scenario
            .operation(
                "choose exceptions",
                session.scenario.handle().set_exception_stops(stops),
            )
            .await;
        let (session, reason, _events) = session.run_to_stop(Vec::new()).await;
        let context = session.context();
        let main = main_thread(&session).await;
        let pause = oracle::selected(&session.scenario).await;
        let (thread, _) = where_stopped(&session, "n").await;
        if !matches!(reason, StopReason::LanguageException(_))
            || pause.function != "risky"
            || pause.line != THROWN
            || thread == main
        {
            lies.push(format!("{context}: {reason:?} at {pause} on {thread:?}"));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

/// The first worker waits at the line where the second one stops, so both have the same stack.
#[tokio::test]
async fn a_worker_stops_on_its_own_thread_when_another_has_the_same_stack() {
    let scratch = crate::support::ScratchDir::new("node-worker-identity");
    let worker = scratch.path().join("worker.js");
    std::fs::write(
        &worker,
        r"
const { workerData: { n, flags }, parentPort } = require('worker_threads');
const { wait } = Atomics;
function crunch(n) {
  const woken = wait(flags, 0, n === 6 ? 0 : 1);
  return woken;
}
parentPort.postMessage(require('fs').readlinkSync('/proc/thread-self').split('/').pop());
crunch(n);
",
    )
    .expect("write the worker");
    let main = scratch.path().join("main.js");
    std::fs::write(
        &main,
        r"
const { Worker } = require('worker_threads');
const fs = require('fs');
const flags = new Int32Array(new SharedArrayBuffer(4));
const start = (n, started) => new Worker(`${__dirname}/worker.js`, { workerData: { n, flags } })
  .once('message', (tid) => { console.log('WORKER', n, tid); started(tid); });
start(6, function parked(tid) {
  if (!fs.readFileSync(`/proc/self/task/${tid}/syscall`, 'utf8').startsWith('202 ')) {
    setImmediate(parked, tid);
    return;
  }
  start(9, () => {}).on('exit', () => {
    Atomics.store(flags, 0, 1);
    Atomics.notify(flags, 0);
  });
});
",
    )
    .expect("write the main script");
    for entry in MATRIX {
        let breakpoint = (
            BreakpointSpec::Source {
                path: worker.clone(),
                line: LineNumber::new(5).expect("a line"),
            },
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        );
        let (mut session, mut reason, _) =
            NodeSession::unlaunched_with_node(entry, &main.display().to_string(), &[])
                .run_to_stop(vec![breakpoint])
                .await;
        let mut seen = Vec::new();
        while matches!(reason, StopReason::Breakpoint { .. }) && seen.len() < 3 {
            let (thread, n) = where_stopped(&session, "n").await;
            seen.push(format!("WORKER {n} {thread}"));
            reason = session.scenario.resume_to_stop().await;
        }
        let output = session.output();
        let ran = output.lines().filter(|line| line.starts_with("WORKER "));
        assert_eq!(seen, ran.collect::<Vec<_>>(), "{entry}: {reason:?}");
        assert_eq!(seen.len(), 2, "{entry}");
        assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
        session.shutdown().await;
    }
}

#[tokio::test]
async fn worker_only_breakpoint_stays_bound_after_worker_exits() {
    let scratch = crate::support::ScratchDir::new("node-worker-ever-resolved");
    let worker = scratch.path().join("in.js");
    std::fs::write(&worker, "let x = 1;\nx++;\nconsole.log(x);\n").expect("write in.js");
    let main = scratch.path().join("w.js");
    std::fs::write(
        &main,
        "new (require('worker_threads').Worker)(__dirname + '/in.js');\n",
    )
    .expect("write w.js");

    let breakpoint = (
        BreakpointSpec::Source {
            path: std::path::PathBuf::from("in.js"),
            line: LineNumber::new(2).expect("line 2"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    );
    let (mut session, reason, _) =
        NodeSession::unlaunched_with_node("26", &main.display().to_string(), &[])
            .run_to_stop(vec![breakpoint])
            .await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected breakpoint stop in worker, got {reason:?}"
    );
    let reason = session.scenario.resume_to_stop().await;
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));

    let snapshot = session
        .scenario
        .operation("snapshot", session.scenario.handle().snapshot())
        .await;
    let bp = &snapshot.breakpoints[0];
    assert!(
        bp.pending_locations.is_empty(),
        "breakpoint that stopped in worker must not report never bound after exit: {bp:?}"
    );
    session.shutdown().await;
}
