//! State machine for `StepKind::IntoNewTask`, intercepting runtime task-spawn
//! functions (`go`, `tokio::spawn`, etc.) and following execution into the newly
//! created task's entry point.

use crate::backend::linux::Registers;
use std::collections::{BTreeMap, BTreeSet};

use nix::unistd::Pid;

use crate::protocol::{StepKind, StopReason};
use crate::runtime_model::StartedTask;
use crate::{
    CodeInstanceKind, Error, ImageAddress, Result, RuntimeId, TaskId, TypeReference, VirtualAddress,
};

use super::breakpoints::install_plan_breakpoint;
use super::native::{InspectionOps, LinuxTraceOps};
use super::{ActiveKind, Controller, StepOwner, StepStart};

#[derive(Debug, Clone, Copy)]
pub(super) struct Starter {
    runtime: RuntimeId,

    entry: ImageAddress,

    names_at_entry: bool,
}

#[derive(Debug, Clone)]
pub(super) enum NewTask {
    Watching(BTreeMap<VirtualAddress, Starter>),

    Starting {
        starters: BTreeMap<VirtualAddress, Starter>,
        starter: Starter,
        thread: Pid,
        returns_to: VirtualAddress,
        stack: u64,
    },

    Started {
        entries: BTreeSet<VirtualAddress>,
        statements: bool,
    },

    Entered,
}

impl NewTask {
    pub(super) fn owns(&self, address: VirtualAddress) -> bool {
        match self {
            Self::Watching(starters) => starters.contains_key(&address),
            Self::Starting {
                starters,
                returns_to,
                ..
            } => starters.contains_key(&address) || *returns_to == address,
            Self::Started { entries, .. } => entries.contains(&address),
            Self::Entered => false,
        }
    }
}

pub(super) fn task_starters<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
) -> BTreeMap<VirtualAddress, Starter> {
    let mut starters = BTreeMap::new();
    let Some(inferior) = ctrl.session.inferior() else {
        return starters;
    };

    for runtime in
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
    {
        let Some(tasks) = runtime.model.task_runtime() else {
            continue;
        };
        for starter in tasks.task_starters() {
            if let Ok(address) = runtime.module.virtual_address(starter.entry) {
                starters.insert(
                    address,
                    Starter {
                        runtime: runtime.id,
                        entry: starter.entry,
                        names_at_entry: starter.names_at_entry,
                    },
                );
            }
        }
    }

    starters
}
pub(super) fn reach_new_task<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    let Some(state) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } => start.new_task.clone(),
            _ => None,
        })
    else {
        return Ok(false);
    };

    match state {
        NewTask::Watching(starters) | NewTask::Starting { starters, .. }
            if starters.contains_key(&address) =>
        {
            let starter = *starters
                .get(&address)
                .ok_or_else(|| Error::internal("a starter the guard found is listed"))?;
            if starter.names_at_entry {
                start_at_entry(ctrl, pid, address, starter)?;
            } else {
                enter_starter(ctrl, pid, address, starter, starters)?;
            }
        }

        NewTask::Starting {
            starter,
            thread,
            returns_to,
            stack,
            ..
        } if returns_to == address => {
            if thread == pid && ctrl.ptrace.registers(pid)?.stack_pointer() == stack {
                return_from_starter(ctrl, pid, address, starter)?;
            } else {
                super::internal_stops::repair_when_alone(ctrl, pid, address)?;
            }
        }

        NewTask::Started {
            entries,
            statements,
        } if entries.contains(&address) => {
            if statements {
                arrive_in_new_task(ctrl, pid)?;
            } else {
                enter_new_task(ctrl, pid, address)?;
            }
        }
        _ => return Ok(false),
    }

    Ok(true)
}
fn start_at_entry<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    starter: Starter,
) -> Result<()> {
    let registers = ctrl.ptrace.registers(pid)?;
    match started_task(ctrl, pid, starter, &registers) {
        Ok(Some(task)) => follow_new_task(ctrl, pid, address, starter.runtime, &task),
        Ok(None) => super::internal_stops::repair_when_alone(ctrl, pid, address),
        Err(reason) => lose_new_task(ctrl, pid, format!("the task started is unknown: {reason}")),
    }
}
fn enter_starter<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    starter: Starter,
    starters: BTreeMap<VirtualAddress, Starter>,
) -> Result<()> {
    let registers = ctrl.ptrace.registers(pid)?;
    let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
    let returns_to = pending.returns_to;
    record!("thread {pid} starts a task, returning to {returns_to}");
    let execution = super::stepping::active_execution(ctrl)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    install_plan_breakpoint(&ctrl.ptrace, inferior, returns_to, execution)?;

    if let Some(start) = super::stepping::active_step_mut(ctrl) {
        start.new_task = Some(NewTask::Starting {
            starters,
            starter,
            thread: pid,
            returns_to,
            stack: pending.stack,
        });
    }

    super::internal_stops::repair_when_alone(ctrl, pid, address)
}
fn return_from_starter<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    starter: Starter,
) -> Result<()> {
    let registers = ctrl.ptrace.registers(pid)?;
    match started_task(ctrl, pid, starter, &registers) {
        Ok(Some(task)) => follow_new_task(ctrl, pid, address, starter.runtime, &task),
        Ok(None) => lose_new_task(ctrl, pid, "the task starter returned no task".into()),
        Err(reason) => lose_new_task(ctrl, pid, format!("the task started is unknown: {reason}")),
    }
}
fn started_task<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    starter: Starter,
    registers: &Registers,
) -> std::result::Result<Option<StartedTask>, std::sync::Arc<str>> {
    let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
    crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .into_iter()
        .find(|bound| bound.id == starter.runtime)
        .ok_or_else(|| "its runtime is gone".into())
        .and_then(|bound| {
            crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                pid,
                |stop| {
                    bound.model.task_runtime().map_or(Ok(None), |tasks| {
                        tasks.started_task(stop, starter.entry, &registers.register_file())
                    })
                },
            )
        })
}
fn follow_new_task<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    runtime: RuntimeId,
    started: &StartedTask,
) -> Result<()> {
    let (entries, statements) = match (started.task.entry, started.coroutine) {
        (Some(entry), _) => (BTreeSet::from([entry]), false),
        (None, Some(coroutine)) => (new_task_statements(ctrl, coroutine)?, true),
        (None, None) => (BTreeSet::new(), false),
    };

    if entries.is_empty() {
        return lose_new_task(ctrl, pid, "the task started begins nowhere".into());
    }

    let task = TaskId {
        runtime,
        number: started.task.number,
    };

    record!("the step goes on in task {task}, which begins at {entries:?}");
    let execution = super::stepping::active_execution(ctrl)?;
    super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for entry in &entries {
        install_plan_breakpoint(&ctrl.ptrace, inferior, *entry, execution)?;
    }

    if let Some(ActiveKind::Step { owner, start, .. }) =
        inferior.run.execution_mut().map(|active| &mut active.kind)
    {
        *owner = StepOwner {
            thread: pid,
            task: Some(task),
        };
        **start = StepStart {
            plan_addresses: entries.clone(),
            new_task: Some(NewTask::Started {
                entries,
                statements,
            }),
            ..StepStart::default()
        };
    }

    super::run_control::go_on_without_plan(ctrl, pid, address, None)
}
fn new_task_statements<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    coroutine: TypeReference,
) -> Result<BTreeSet<VirtualAddress>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let mut statements = BTreeSet::new();
    if coroutine.image != inferior.loaded_module.image {
        return Ok(statements);
    }

    for function in ctrl.modules.main.image.coroutine_functions(coroutine.id) {
        for instance in ctrl
            .modules
            .main
            .image
            .instances_for_function(function.id())
        {
            if matches!(instance.kind(), CodeInstanceKind::Inline { .. }) {
                statements.extend(super::awaits::body_statements(ctrl, instance.id())?);
            }
        }
    }

    Ok(super::awaits::without_resume_code(ctrl, statements))
}
fn arrive_in_new_task<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    record!("the step's new task begins on thread {pid}");
    let (execution, kind) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { kind, .. } => Some((active.id, *kind)),
            _ => None,
        })
        .ok_or(Error::NotRunning)?;

    super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    if let Some(start) = super::stepping::active_step_mut(ctrl) {
        start.new_task = Some(NewTask::Entered);
    }

    super::run_control::begin_visible_stop(ctrl, pid, StopReason::Step { kind })
}
fn enter_new_task<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let registers = ctrl.ptrace.registers(pid)?;
    let position = crate::inspect::frames::stack_position(&ctrl.target_view(), pid, &registers);
    let activation = super::stepping::top_activation(ctrl, pid, &registers).ok();
    record!("the step's new task begins on thread {pid}");
    let execution = super::stepping::active_execution(ctrl)?;
    super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    if let Some(start) = super::stepping::active_step_mut(ctrl) {
        *start = StepStart {
            activation,
            stack_pointer: Some(position),
            following: true,
            new_task: Some(NewTask::Entered),
            ..StepStart::default()
        };
    }

    let kind = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { kind, .. } => Some(*kind),
            _ => None,
        })
        .ok_or(Error::NotRunning)?;

    super::run_control::go_on_without_plan(ctrl, pid, address, Some(kind))
}
pub(super) fn requested_step_reason<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    reason: StopReason,
) -> StopReason {
    let Some((running, requested)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                kind, requested, ..
            } => Some((*kind, *requested)),
            _ => None,
        })
    else {
        return reason;
    };

    match reason {
        StopReason::Step { kind } if kind == running => StopReason::Step { kind: requested },
        StopReason::StepIncomplete { kind, description } if kind == running => {
            StopReason::StepIncomplete {
                kind: requested,
                description,
            }
        }
        StopReason::FutureDropped { kind } if kind == running => {
            StopReason::FutureDropped { kind: requested }
        }
        StopReason::TaskEnded { kind, task, ending } if kind == running => StopReason::TaskEnded {
            kind: requested,
            task,
            ending,
        },
        reason => reason,
    }
}
fn lose_new_task<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    description: String,
) -> Result<()> {
    record!("the step lost its new task: {description}");
    super::run_control::begin_visible_stop(
        ctrl,
        pid,
        StopReason::StepIncomplete {
            kind: StepKind::IntoNewTask,
            description: description.into(),
        },
    )
}

pub(super) fn entered_new_task<P: InspectionOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(
                &active.kind,
                ActiveKind::Step { start, .. }
                    if matches!(start.new_task, Some(NewTask::Entered))
            )
        })
}
