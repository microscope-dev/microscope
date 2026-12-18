use crate::arch::x86_64::SYSCALL_INSTRUCTION;
use std::sync::Arc;

use crate::ThreadId as Pid;

use std::collections::BTreeMap;

use super::classify::is_superseded;
use super::memory::read_logical_memory;
use super::trap::TrapEvent;
use super::{BreakpointSite, ClassifiedStop, Controller, NativeThreadState};
use crate::protocol::{ConditionOwner, DebuggerEvent, StopReason, SyscallStop};
use crate::syscalls::captures::{self, Limits};
use crate::syscalls::specs::{self, Arg};
use crate::syscalls::{Capture, CaptureState, Outcome, ReadAt, SyscallId};
use crate::target::events::{self as info, OP_ENTRY, OP_EXIT, syscall_from_registers};
use crate::target::traits::LiveTraceOps;
use crate::{CatchPhase, Catchpoint, CatchpointId, Condition, Error, Result, VirtualAddress};

pub fn add_catchpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: Option<CatchpointId>,
    calls: Arc<[SyscallId]>,
    phase: CatchPhase,
    condition: Option<Condition>,
) -> Catchpoint {
    let id = id.unwrap_or_else(|| match &ctrl.group {
        Some(membership) => membership.following.next_catchpoint(),
        None => CatchpointId::new(ctrl.traps.next_catchpoint_id),
    });
    ctrl.traps.next_catchpoint_id = ctrl.traps.next_catchpoint_id.max(id.get() + 1);
    let catchpoint = Catchpoint {
        id,
        calls,
        phase,
        condition,
        hit_count: 0,
    };

    ctrl.traps.catchpoints.insert(id, catchpoint.clone());
    super::follow::share(
        ctrl,
        super::follow::Setting::AddCatchpoint(catchpoint.clone()),
    );
    publish_catchpoints_changed(ctrl);
    catchpoint
}
pub fn remove_catchpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: CatchpointId,
) -> Result<Catchpoint> {
    let removed = ctrl
        .traps
        .catchpoints
        .remove(&id)
        .ok_or(Error::CatchpointNotFound(id.get()))?;
    super::follow::share(ctrl, super::follow::Setting::RemoveCatchpoint(id));
    publish_catchpoints_changed(ctrl);
    Ok(removed)
}
fn publish_catchpoints_changed<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::CatchpointsChanged {
        revision: ctrl.revision,
    });
}
pub fn steps_into_call<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let thread = inferior.thread(pid)?;
    if !matches!(thread.call, CallPosition::Outside) {
        return Ok(true);
    }

    let registers = ctrl.ptrace.registers(pid)?;
    if registers.restarts_call() {
        return Ok(true);
    }

    let pc = registers.program_counter().get();
    let read = read_logical_memory(
        &ctrl.ptrace,
        pid,
        &inferior.traps.breakpoints,
        VirtualAddress::new(pc),
        SYSCALL_INSTRUCTION.len(),
    )?;

    Ok(read.bytes == SYSCALL_INSTRUCTION)
}
pub fn handle_syscall_stop<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    use super::{breakpoints, internal_stops, run_control};

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.state = NativeThreadState::Stopped;
    let in_step = std::mem::take(&mut thread.stepping_call);
    let info = ctrl.ptrace.syscall_info(pid);
    let (info, exit) = match info {
        Ok(info) if info.op == OP_ENTRY => (info, false),
        Ok(info) if info.op == OP_EXIT => (info, true),
        other => {
            let metadata = match other {
                Err(crate::target::errno::TargetErrno::ESRCH) => {
                    Err(crate::target::errno::TargetErrno::ESRCH)
                }
                _ => ctrl.ptrace.signal_metadata(pid),
            };

            if is_superseded(&metadata) {
                return run_control::handle_classified_stop(ctrl, pid, ClassifiedStop::Superseded);
            }

            let description = match other {
                Ok(info) => format!("a system-call stop of unknown kind {}", info.op),
                Err(error) => {
                    format!("a system-call stop whose call could not be read: {error}")
                }
            };

            return run_control::begin_visible_stop(
                ctrl,
                pid,
                StopReason::Unclassifiable {
                    description: description.into(),
                },
            );
        }
    };

    let entered = stopped_call(ctrl, pid, &info, exit)?;
    let (call, args) = (entered.call, entered.args);
    let caught: Vec<CatchpointId> = ctrl
        .traps
        .catchpoints
        .values()
        .filter(|catchpoint| catchpoint.catches(call, exit))
        .map(|catchpoint| catchpoint.id)
        .collect();
    if caught.is_empty() {
        return resume_uncaught(ctrl, pid, in_step, exit);
    }

    let returned = exit.then_some(info.value);
    let mut captured = entered.captured;
    if exit {
        captured.extend(capture(ctrl, pid, call, &args, ReadAt::Exit, returned));
        captured.sort_by_key(|capture| capture.arg);
    }

    let path = path_of(call, &captured);
    let captured: Arc<[Capture]> = captured.into();
    let stop = |catchpoints: Arc<[CatchpointId]>| {
        StopReason::Syscall(Box::new(SyscallStop {
            call,
            args,
            returned,
            path: path.clone(),
            captured: Arc::clone(&captured),
            catchpoints,
        }))
    };

    let mut stopping = Vec::new();
    for id in caught {
        let catchpoint = ctrl.traps.catchpoints.get_mut(&id);
        debug_assert!(
            catchpoint.is_some(),
            "catchpoint {id} caught a call at {pid}'s stop but is not listed"
        );
        let Some(catchpoint) = catchpoint else {
            continue;
        };

        catchpoint.hit_count += 1;
        let condition = catchpoint.condition.clone();

        if let Some(condition) = condition
            && breakpoints::judge_condition(
                ctrl,
                pid,
                &condition,
                &stop(Arc::from([id])),
                ConditionOwner::Catchpoint(id),
            ) == Some(false)
        {
            continue;
        }

        stopping.push(id);
    }

    if stopping.is_empty() {
        return resume_uncaught(ctrl, pid, in_step, exit);
    }

    if run_control::repairs(ctrl, pid) {
        ctrl.session
            .inferior_mut()
            .ok_or(Error::NotRunning)?
            .trap_event(pid, TrapEvent::Stepped)?;
        internal_stops::note_step_progress(ctrl, pid);
    }

    run_control::begin_visible_stop(ctrl, pid, stop(stopping.into()))
}
fn resume_uncaught<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    stepping: bool,
    exit: bool,
) -> Result<()> {
    if stepping && (exit || super::run_control::repairs(ctrl, pid)) {
        return super::run_control::handle_classified_stop(
            ctrl,
            pid,
            ClassifiedStop::Trace {
                watch: std::collections::BTreeSet::new(),
            },
        );
    }

    super::run_control::restart_after_internal(ctrl, pid)
}
fn stopped_call<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    info: &info::SyscallInfo,
    exit: bool,
) -> Result<Entered> {
    if !exit {
        let call = info::call_id(info);

        let captured = if ctrl
            .traps
            .catchpoints
            .values()
            .any(|catchpoint| catchpoint.catches(call, false) || catchpoint.catches(call, true))
        {
            capture(ctrl, pid, call, &info.args, ReadAt::Entry, None)
        } else {
            Vec::new()
        };
        let entered = Entered {
            call,
            args: info.args,
            captured,
        };

        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.thread_mut(pid)?.call = CallPosition::Entered(entered.clone());
        return Ok(entered);
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let CallPosition::Entered(entered) = std::mem::take(&mut inferior.thread_mut(pid)?.call) {
        return Ok(entered);
    }

    let registers = ctrl.ptrace.registers(pid)?;
    let (call, args) = syscall_from_registers(info.arch, &registers);
    Ok(Entered {
        call,
        args,
        captured: Vec::new(),
    })
}
pub(super) fn capture<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    call: SyscallId,
    args: &[u64; 6],
    phase: ReadAt,
    returned: Option<i64>,
) -> Vec<Capture> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Vec::new();
    };

    let mut memory = StopMemory {
        ptrace: &ctrl.ptrace,
        pid,
        breakpoints: &inferior.traps.breakpoints,
    };

    captures::capture(
        call,
        args,
        phase,
        returned.map(Outcome::of_return),
        Limits::default(),
        false,
        &mut memory,
    )
}

#[derive(Debug, Clone)]
pub struct Entered {
    call: SyscallId,
    args: [u64; 6],
    captured: Vec<Capture>,
}

/// Per-thread syscall phase so exit stops reuse arguments captured at entry
/// and `PTRACE_EVENT_*` stops inside a syscall don't confuse entry/exit pairing.
#[derive(Debug, Clone, Default)]
pub enum CallPosition {
    #[default]
    Outside,

    Entered(Entered),

    AtEvent,
}

impl CallPosition {
    pub fn at_event(&mut self) {
        if matches!(self, Self::Outside) {
            *self = Self::AtEvent;
        }
    }

    pub fn resume(&mut self, to_call: bool) {
        if !to_call || matches!(self, Self::AtEvent) {
            *self = Self::Outside;
        }
    }
}

struct StopMemory<'a, P> {
    ptrace: &'a P,
    pid: Pid,
    breakpoints: &'a BTreeMap<VirtualAddress, BreakpointSite>,
}

impl<P: LiveTraceOps> captures::Memory for StopMemory<'_, P> {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = read_logical_memory(
            self.ptrace,
            self.pid,
            self.breakpoints,
            VirtualAddress::new(address),
            buffer.len(),
        )
        .map_err(std::io::Error::other)?;
        buffer
            .get_mut(..read.bytes.len())
            .ok_or_else(|| std::io::Error::other("a memory read returned more than it was asked"))?
            .copy_from_slice(&read.bytes);
        Ok(read.bytes.len())
    }
}

fn path_of(call: SyscallId, captured: &[Capture]) -> Option<Arc<str>> {
    let spec = specs::spec(call)?;
    let index = spec.args.iter().position(|arg| matches!(arg, Arg::Path))?;
    let capture = captured
        .iter()
        .find(|capture| usize::from(capture.arg) == index)?;
    if !matches!(capture.state, CaptureState::Complete) {
        return None;
    }

    let bytes = capture.bytes.split(|&byte| byte == 0).next()?;
    Some(String::from_utf8_lossy(bytes).into())
}
