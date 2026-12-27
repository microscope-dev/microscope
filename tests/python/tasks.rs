use std::collections::BTreeMap;

use microscope::{
    ExecutionContext, FrameKind, StackFrameId, StopContext, TaskSnapshot, TaskState,
    ThreadActivity, ThreadId, UnwindTermination,
};

use crate::expressions::{Outcome, outcome};
use crate::locals::{Stop, presented};
use crate::session::PythonSession;

const ASYNCIO: [&str; 4] = ["3.14", "3.14t", "3.15", "3.15t"];

#[derive(Debug, Default)]
struct Reported<'t> {
    state: &'t str,
    detail: &'t str,
    awaited_by: &'t str,
    frames: Vec<(&'t str, &'t str, &'t str)>,
    locals: BTreeMap<usize, Vec<(&'t str, &'t str)>>,
}

fn reported(truth: &[Vec<String>]) -> BTreeMap<&str, Reported<'_>> {
    let mut tasks: BTreeMap<&str, Reported<'_>> = BTreeMap::new();
    for fields in truth {
        match fields[0].as_str() {
            "task" => {
                let task = tasks.entry(fields[1].as_str()).or_default();
                task.state = &fields[2];
                task.detail = &fields[3];
                task.awaited_by = &fields[4];
            }
            "task-frame" => {
                let task = tasks.entry(fields[1].as_str()).or_default();
                assert_eq!(fields[2], task.frames.len().to_string(), "frames in order");
                task.frames.push((&fields[3], &fields[4], &fields[5]));
            }
            "task-local" => {
                let depth = fields[2].parse().expect("a depth");
                tasks
                    .entry(fields[1].as_str())
                    .or_default()
                    .locals
                    .entry(depth)
                    .or_default()
                    .push((&fields[3], &fields[4]));
            }
            _ => {}
        }
    }

    tasks
}

fn label<'t>(task: &'t TaskSnapshot, key: &str) -> Option<&'t str> {
    task.labels
        .iter()
        .find(|(name, _)| &**name == key)
        .map(|(_, value)| &**value)
}

const fn state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Running => "running",
        TaskState::Runnable => "runnable",
        TaskState::Blocked => "blocked",
        TaskState::Exited => "exited",
        TaskState::Unknown(_) => "unknown",
    }
}

#[tokio::test]
async fn each_task_is_listed_with_its_coroutines_as_its_stack() {
    for interpreter in ASYNCIO {
        let mut session = PythonSession::launch(interpreter, "tasks.py", &[]).await;
        let truth = session.stop_at("parked").await;
        let printer: u64 = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");

        let snapshot = session.scenario.snapshot().await;
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let mut lies = Vec::new();

        let page = stop
            .scenario
            .operation("tasks", stop.scenario.handle().tasks(None, 256))
            .await;
        if !page.gaps.is_empty() {
            lies.push(format!("the tasks have gaps: {:?}", page.gaps));
        }

        let reported = reported(&truth);
        let mut listed = BTreeMap::new();
        for task in page.tasks.iter() {
            let Some(name) = label(task, "name") else {
                lies.push(format!("a task has no name: {task:?}"));
                continue;
            };

            if listed.insert(name, task).is_some() {
                lies.push(format!("{name} is listed twice"));
            }
        }

        let names: Vec<&str> = listed.keys().copied().collect();
        let expected: Vec<&str> = reported.keys().copied().collect();
        if names != expected {
            lies.push(format!("tasks {names:?} where CPython listed {expected:?}"));
        }

        for (name, truth) in &reported {
            let Some(task) = listed.get(name) else {
                continue;
            };

            let detail = task.detail.as_deref().unwrap_or("-");
            let awaited_by = label(task, "awaited_by").unwrap_or("-");
            let shown = (state_name(&task.state), detail, awaited_by);
            if shown != (truth.state, truth.detail, truth.awaited_by) {
                lies.push(format!(
                    "{name} is {shown:?} where CPython reported {:?}",
                    (truth.state, truth.detail, truth.awaited_by)
                ));
            }

            if truth.state == "running" {
                if task.thread != Some(ThreadId::new(printer)) {
                    lies.push(format!("{name} runs on {:?}, not the printer", task.thread));
                }

                let activity = snapshot
                    .threads
                    .iter()
                    .find(|thread| thread.id == ThreadId::new(printer))
                    .and_then(|thread| thread.activity.clone());
                if !matches!(&activity, Some(ThreadActivity::Task { task: id, .. }) if *id == task.id)
                {
                    lies.push(format!(
                        "the printer's activity is {activity:?}, not {name}"
                    ));
                }

                continue;
            }

            task_stack(&stop, task, name, truth, &mut lies).await;
        }

        if let Some(chained) = listed.get("chained") {
            let mut at = StopContext {
                stop: stop.id,
                execution: ExecutionContext::Task(chained.id),
                frame: StackFrameId::INNERMOST,
            };

            let trace = stop
                .scenario
                .operation("task backtrace", stop.scenario.handle().at(at).backtrace())
                .await;

            match trace.frames.get(1) {
                Some(leaf) => at.frame = leaf.id,
                None => lies.push(format!("chained has no frame of leaf: {trace:#?}")),
            }

            match outcome(&stop, at, "deadline + depth").await {
                Outcome::Error(kind) => {
                    if kind != microscope::ExpressionErrorKind::UnknownName {
                        lies.push(format!("leaf's `deadline + depth` fails as {kind:?}"));
                    }
                }
                other => lies.push(format!("leaf sees middle's `depth`: {other:?}")),
            }

            match outcome(&stop, at, "deadline + 1").await {
                Outcome::Value(value) if value == "3601" => {}
                other => lies.push(format!("leaf's `deadline + 1` is {other:?}")),
            }
        }

        assert!(lies.is_empty(), "{}:\n{}", stop.context, lies.join("\n"));
        session.shutdown().await;
    }
}

async fn task_stack(
    stop: &Stop<'_>,
    task: &TaskSnapshot,
    name: &str,
    truth: &Reported<'_>,
    lies: &mut Vec<String>,
) {
    let at = |frame| StopContext {
        stop: stop.id,
        execution: ExecutionContext::Task(task.id),
        frame,
    };

    let trace = stop
        .scenario
        .operation(
            "task backtrace",
            stop.scenario
                .handle()
                .at(at(StackFrameId::INNERMOST))
                .backtrace(),
        )
        .await;

    let frames: Vec<(String, String, String)> = trace
        .frames
        .iter()
        .map(|frame| {
            if !matches!(frame.kind, FrameKind::Interpreted { .. }) {
                return (format!("{:?}", frame.kind), String::new(), String::new());
            }

            frame.recorded.as_ref().map_or_else(
                || ("<none>".to_owned(), String::new(), String::new()),
                |recorded| {
                    let (path, line) = recorded.place.as_ref().map_or_else(
                        || (String::new(), "-".to_owned()),
                        |place| (place.path.to_string(), place.line.to_string()),
                    );
                    (recorded.function.to_string(), path, line)
                },
            )
        })
        .collect();

    let expected: Vec<(String, String, String)> = truth
        .frames
        .iter()
        .map(|(function, path, line)| {
            (
                (*function).to_owned(),
                (*path).to_owned(),
                (*line).to_owned(),
            )
        })
        .collect();

    if frames != expected {
        lies.push(format!(
            "{name}'s frames are {frames:#?} where CPython gave {expected:#?}"
        ));
    }

    if trace.termination != UnwindTermination::Complete {
        lies.push(format!("{name}'s frames end {:?}", trace.termination));
    }

    for (depth, locals) in &truth.locals {
        let Some(frame) = trace.frames.get(*depth) else {
            continue;
        };

        let variables = stop
            .scenario
            .operation(
                "task frame variables",
                stop.scenario.handle().at(at(frame.id)).variables(),
            )
            .await;

        let shown: Vec<(String, String)> = variables
            .variables
            .iter()
            .map(|variable| {
                (
                    variable.name.to_string(),
                    presented(&variable.state)
                        .map_or_else(|| format!("{:?}", variable.state), str::to_owned),
                )
            })
            .collect();

        let expected: Vec<(String, String)> = locals
            .iter()
            .map(|(local, value)| ((*local).to_owned(), (*value).to_owned()))
            .collect();

        if shown != expected {
            lies.push(format!(
                "{name}'s frame {depth} has {shown:?} where CPython gave {expected:?}"
            ));
        }
    }
}

#[tokio::test]
async fn tasks_on_cpython_312_and_313_explain_that_314_is_required() {
    let scratch = crate::support::ScratchDir::new("python-tasks-312");
    let script = scratch.path().join("parked.py");
    std::fs::write(
        &script,
        "\
import asyncio

async def sleeper():
    await asyncio.sleep(3600)  # sleep-ok: parked

def parked():
    return 1

async def main():
    t = asyncio.create_task(sleeper())
    await asyncio.sleep(0)
    parked()
    t.cancel()

asyncio.run(main())
",
    )
    .expect("write script");

    for interpreter in ["3.12", "3.13"] {
        let mut session = PythonSession::launch(interpreter, "bootstrap.py", &[]).await;
        session.wait_for_output("READY").await;
        session.pause().await;
        let page = session
            .scenario
            .operation("tasks", session.scenario.handle().tasks(None, 256))
            .await;
        assert!(page.tasks.is_empty(), "{interpreter}: {:?}", page.tasks);
        assert!(page.gaps.is_empty(), "{interpreter}: {:?}", page.gaps);
        assert_eq!(
            page.notes.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["asyncio tasks need Python 3.14 or later"],
            "{interpreter}: {:?}",
            page.notes
        );
        session.shutdown().await;

        let output = std::process::Command::new(crate::support::microscope_bin())
            .env_remove(crate::support::python::SYSCONFIGDATA_NAME)
            .args([
                "debug",
                "--batch",
                "-e",
                "break py:parked",
                "-e",
                "run",
                "-e",
                "tasks",
            ])
            .arg(crate::support::python::interpreter(interpreter))
            .arg("--")
            .arg(&script)
            .output()
            .expect("run microscope debug");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("asyncio tasks need Python 3.14 or later"),
            "{interpreter}: expected 3.14 requirement message, got:\n{combined}"
        );
        assert!(
            !combined.contains("the program has no tasks"),
            "{interpreter}: should not say 'the program has no tasks':\n{combined}"
        );
    }
}
