use std::collections::BTreeSet;

use super::signals::Signal;
use crate::ThreadId as Pid;
use crate::target::errno::TargetErrno as Errno;

use crate::VirtualAddress;
use crate::control::debug_registers;
use crate::protocol::{StopReason, WatchpointId};

use super::trap::Trap;
use super::{
    ClassifiedStop, Controller, ExpectedStop, NativeThreadState, PendingSignal, RawStopRecord,
    SignalMetadata, TRAP_HARDWARE_BREAKPOINT, TRAP_UNKNOWN,
};
use crate::arch::SavedTrap;
use crate::target::traits::LiveTraceOps;

pub(super) fn classify_stop<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    signal: Signal,
) -> ClassifiedStop {
    let status = format!("Stopped({pid}, {signal})");
    let siginfo = ctrl.ptrace.signal_metadata(pid);
    let thread = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid));
    let stepping = thread.is_some_and(|thread| {
        thread.trap.repairing().is_some()
            || matches!(thread.expected, ExpectedStop::UserStep { .. })
    });
    let starting = thread.is_some_and(|thread| matches!(thread.state, NativeThreadState::Starting));
    let target_os = ctrl.ptrace.target().os;
    let debugger_requested = signal == Signal::sigstop(target_os)
        && thread.is_some_and(|thread| thread.debugger_stop_pending)
        && siginfo.as_ref().is_ok_and(|metadata| {
            metadata.code == crate::target::events::SI_TKILL
                && metadata.sender == Some(ctrl.ptrace.tracer_process())
        });
    let expected_trace =
        signal == Signal::SIGTRAP && siginfo.as_ref().is_ok_and(is_single_step_trap) && stepping;
    let watch = if signal == Signal::SIGTRAP {
        watch_status(ctrl, pid, siginfo.as_ref().ok())
    } else {
        WatchStatus::Absent
    };

    let code = siginfo.as_ref().ok().map(|metadata| metadata.code);
    let trap = signal == Signal::SIGTRAP
        && !expected_trace
        && code == Some(crate::target::events::SI_KERNEL);
    let breakpoint = trap.then(|| normalize_breakpoint_pc(ctrl, pid)).flatten();
    let removed = trap && breakpoint.is_none() && rewind_removed_trap(ctrl, pid);
    let carried = trap
        && breakpoint.is_none()
        && !removed
        && (rewind_carried_trap(ctrl, pid) || super::code_copies::rewind_copied_trap(ctrl, pid));
    let program_trap = (trap && breakpoint.is_none() && !removed && !carried)
        .then(|| program_trap(ctrl, pid))
        .flatten();

    match classify_stop_evidence_for(
        target_os,
        signal,
        status,
        siginfo,
        stepping,
        starting,
        debugger_requested,
        breakpoint,
        removed || carried,
        program_trap,
        watch,
    ) {
        ClassifiedStop::RemovedTrap if carried => ClassifiedStop::CarriedTrap,
        ClassifiedStop::Unclassifiable(_) if is_superseded(&ctrl.ptrace.signal_metadata(pid)) => {
            ClassifiedStop::Superseded
        }
        stop => stop,
    }
}
fn watch_status<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    siginfo: Option<&SignalMetadata>,
) -> WatchStatus {
    let Some(inferior) = ctrl.session.inferior() else {
        return WatchStatus::Absent;
    };

    let code = siginfo.map(|metadata| metadata.code);
    let consult = code == Some(TRAP_HARDWARE_BREAKPOINT)
        || (code == Some(crate::target::events::TRAP_TRACE)
            && !inferior.traps.watch.plan.is_empty());
    if !consult {
        return WatchStatus::Absent;
    }

    if ctrl.ptrace.target().architecture == crate::Architecture::Aarch64 {
        let Some(fault_address) = siginfo.and_then(|metadata| metadata.fault_address) else {
            return WatchStatus::Absent;
        };
        let owners = inferior.traps.watch.plan.owners_for_address(fault_address);
        return if owners.is_empty() {
            WatchStatus::Unknown(format!(
                "hardware watchpoint fault at {fault_address:#x} matches no armed watchpoint"
            ))
        } else {
            WatchStatus::Hits(owners)
        };
    }

    let status = match ctrl
        .ptrace
        .read_debug_register(pid, debug_registers::STATUS_REGISTER)
    {
        Ok(status) => status,
        Err(error) => return WatchStatus::Unknown(format!("reading DR6 failed: {error}")),
    };

    let _ = ctrl.ptrace.write_debug_register(
        pid,
        debug_registers::STATUS_REGISTER,
        debug_registers::STATUS_IDLE,
    );

    if !debug_registers::status_has_hits(status) {
        return WatchStatus::Absent;
    }

    match inferior.traps.watch.plan.owners_for_status(status) {
        Ok(owners) => WatchStatus::Hits(owners),
        Err(unknown) => WatchStatus::Unknown(format!(
            "DR6 {:#x} reports a hit in a slot no watchpoint owns",
            unknown.status
        )),
    }
}
fn normalize_breakpoint_pc<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Option<VirtualAddress> {
    let mut registers = ctrl.ptrace.registers(pid).ok()?;
    let address = registers.breakpoint_address()?;
    let installed = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.traps.breakpoints.get(&address))
        .is_some_and(|site| site.trap == Trap::Installed);
    if !installed {
        return None;
    }

    if super::language_exceptions::is_nop_companion_hook(ctrl, address) {
        // The displaced instruction is a `nop`, so leave PC past the trap
        // (`ret` on x86_64/aarch64). Resuming needs no trap lift or step-over,
        // and if the debugger is killed while stopped the target executes `ret`
        // cleanly without re-hitting the trap.
        let arch = ctrl.ptrace.target().architecture;
        let next_pc = address.checked_add(SavedTrap::trap_for(arch).len_u64())?;
        if registers.program_counter() != next_pc {
            registers.set_program_counter(next_pc);
            ctrl.ptrace.set_registers(pid, registers).ok()?;
        }
        return Some(address);
    }

    registers.set_program_counter(address);
    ctrl.ptrace.set_registers(pid, registers).ok()?;
    Some(address)
}
fn rewind_removed_trap<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    let arch = ctrl.ptrace.target().architecture;
    let rewind = || {
        let inferior = ctrl.session.inferior()?;
        let mut registers = ctrl.ptrace.registers(pid).ok()?;
        let address = registers.breakpoint_address()?;
        let original = *inferior.traps.former_sites.get(&address)?;
        if original.is_trap(arch) || inferior.traps.breakpoints.contains_key(&address) {
            return None;
        }

        registers.set_program_counter(address);
        ctrl.ptrace.set_registers(pid, registers).ok()
    };

    rewind().is_some()
}
fn program_trap<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Option<VirtualAddress> {
    let arch = ctrl.ptrace.target().architecture;
    let address = ctrl.ptrace.registers(pid).ok()?.breakpoint_address()?;
    let ours = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.traps.breakpoints.get(&address))
        .is_some_and(|site| site.trap == Trap::Installed && !site.saved.is_trap(arch));
    if ours {
        return None;
    }

    let expected_len = SavedTrap::trap_for(arch).len_usize();
    let bytes =
        super::breakpoints::memory_trap_bytes(&ctrl.ptrace, pid, address.get(), expected_len)
            .ok()??;
    SavedTrap::is_program_trap_bytes(arch, bytes.as_slice()).then_some(address)
}
fn rewind_carried_trap<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    let arch = ctrl.ptrace.target().architecture;
    let rewind = || {
        let inferior = ctrl.session.inferior()?;
        let mut registers = ctrl.ptrace.registers(pid).ok()?;
        let address = registers.breakpoint_address()?;
        let moved = super::modules::moved_code_now(ctrl, inferior.memory_thread()).ok()?;
        let carried = moved.iter().any(|code| {
            let Some(source) = code.source(address) else {
                return false;
            };

            inferior
                .traps
                .breakpoints
                .get(&source)
                .is_some_and(|site| site.trap == Trap::Installed && !site.saved.is_trap(arch))
        });
        if !carried {
            return None;
        }

        registers.set_program_counter(address);
        ctrl.ptrace.set_registers(pid, registers).ok()
    };

    rewind().is_some()
}

pub(super) const fn visible_stop_priority(reason: &StopReason) -> u8 {
    match reason {
        StopReason::Attach | StopReason::Entry | StopReason::Pause | StopReason::Jump => 0,
        StopReason::Exception(_) => 1,
        StopReason::LanguageException(_)
        | StopReason::RuntimeEvent { .. }
        | StopReason::ProgramBreakpoint { .. }
        | StopReason::Breakpoint { .. }
        | StopReason::Watchpoint { .. }
        | StopReason::Syscall(_)
        | StopReason::WatchpointInvalidated { .. }
        | StopReason::WatchpointArmFailed { .. }
        | StopReason::Step { .. }
        | StopReason::StepIncomplete { .. }
        | StopReason::TaskEnded { .. }
        | StopReason::FutureDropped { .. }
        | StopReason::Assignment
        | StopReason::ThreadExited { .. } => 2,
        StopReason::Exec { .. } => 3,
        StopReason::Unclassifiable { .. } => 4,
        StopReason::Exited(_) | StopReason::CoreDump { .. } => 5,
    }
}

pub(super) fn is_stopping_signal_for(os: crate::TargetOs, signal: Signal) -> bool {
    signal == Signal::sigstop(os)
        || signal == Signal::sigtstp(os)
        || signal == Signal::sigttin(os)
        || signal == Signal::sigttou(os)
}

#[derive(Debug)]
pub(crate) enum WatchStatus {
    Absent,

    Hits(BTreeSet<WatchpointId>),

    Unknown(String),
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "the pure classifier receives every piece of native stop evidence explicitly"
)]
pub(crate) fn classify_stop_evidence(
    signal: Signal,
    status: String,
    siginfo: std::result::Result<SignalMetadata, Errno>,
    stepping: bool,
    starting: bool,
    debugger_requested: bool,
    breakpoint: Option<VirtualAddress>,
    removed: bool,
    program_trap: Option<VirtualAddress>,
    watch: WatchStatus,
) -> ClassifiedStop {
    classify_stop_evidence_for(
        crate::TargetOs::Linux,
        signal,
        status,
        siginfo,
        stepping,
        starting,
        debugger_requested,
        breakpoint,
        removed,
        program_trap,
        watch,
    )
}

#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "the pure classifier receives every piece of native stop evidence explicitly"
)]
pub(crate) fn classify_stop_evidence_for(
    os: crate::TargetOs,
    signal: Signal,
    status: String,
    siginfo: std::result::Result<SignalMetadata, Errno>,
    stepping: bool,
    starting: bool,
    debugger_requested: bool,
    breakpoint: Option<VirtualAddress>,
    removed: bool,
    program_trap: Option<VirtualAddress>,
    watch: WatchStatus,
) -> ClassifiedStop {
    if is_superseded(&siginfo) {
        return ClassifiedStop::Superseded;
    }

    if signal == Signal::sigstop(os) && starting {
        return ClassifiedStop::ThreadStart;
    }

    if debugger_requested {
        return ClassifiedStop::DebuggerRequested;
    }

    if signal == Signal::SIGTRAP
        && siginfo
            .as_ref()
            .is_ok_and(|metadata| metadata.code == TRAP_HARDWARE_BREAKPOINT)
    {
        return match watch {
            WatchStatus::Hits(owners) if !owners.is_empty() => ClassifiedStop::Watch(owners),
            WatchStatus::Unknown(description) => ClassifiedStop::Unclassifiable(RawStopRecord {
                status: format!("{status}; {description}"),
                siginfo,
            }),
            WatchStatus::Hits(_) | WatchStatus::Absent => {
                ClassifiedStop::Unclassifiable(RawStopRecord {
                    status: format!("{status}; hardware breakpoint trap without a reported slot"),
                    siginfo,
                })
            }
        };
    }

    if signal == Signal::SIGTRAP && siginfo.as_ref().is_ok_and(is_single_step_trap) && stepping {
        return match watch {
            WatchStatus::Unknown(description) => ClassifiedStop::Unclassifiable(RawStopRecord {
                status: format!("{status}; {description}"),
                siginfo,
            }),
            WatchStatus::Hits(watch) => ClassifiedStop::Trace { watch },
            WatchStatus::Absent => ClassifiedStop::Trace {
                watch: BTreeSet::new(),
            },
        };
    }

    if let Some(address) = breakpoint {
        return ClassifiedStop::Breakpoint(address);
    }

    if removed {
        return ClassifiedStop::RemovedTrap;
    }

    if let Some(address) = program_trap {
        return ClassifiedStop::ProgramTrap(address);
    }

    match siginfo {
        Ok(metadata) if signal != Signal::SIGTRAP || metadata.code <= 0 => {
            ClassifiedStop::SignalDelivery(PendingSignal {
                signal,
                code: metadata.code,
                sender: metadata.sender,
                fault_address: metadata.fault_address,
            })
        }
        // Under PTRACE_SEIZE, PTRACE_GETSIGINFO returning EINVAL on a stopping signal identifies a group-stop.
        Err(Errno::EINVAL) if is_stopping_signal_for(os, signal) => {
            ClassifiedStop::GroupStop(signal)
        }
        outcome => ClassifiedStop::Unclassifiable(RawStopRecord {
            status,
            siginfo: outcome,
        }),
    }
}

/// `ESRCH` or a `PTRACE_EVENT_EXIT` `si_code` means `SIGKILL` or exit superseded this stop
/// before we could inspect it.
pub(super) fn is_superseded(siginfo: &std::result::Result<SignalMetadata, Errno>) -> bool {
    const EXIT_EVENT: i32 =
        crate::target::signals::Signal::SIGTRAP.number() | (crate::target::events::EVENT_EXIT << 8);
    match siginfo {
        Ok(metadata) => metadata.code == EXIT_EVENT,
        Err(errno) => *errno == Errno::ESRCH,
    }
}

/// Linux `x86_64` reports single-step completion with `TRAP_TRACE`, `TRAP_BRKPT`, or
/// `TRAP_UNKNOWN` (5) depending on whether the stepped instruction entered a syscall or signal.
pub(super) const fn is_single_step_trap(metadata: &SignalMetadata) -> bool {
    matches!(
        metadata.code,
        crate::target::events::TRAP_TRACE | crate::target::events::TRAP_BRKPT | TRAP_UNKNOWN
    )
}

pub(super) fn format_raw_stop(raw: &RawStopRecord) -> String {
    match raw.siginfo {
        Ok(metadata) => format!(
            "{}; siginfo code={} sender={:?}",
            raw.status, metadata.code, metadata.sender
        ),
        Err(error) => format!("{}; PTRACE_GETSIGINFO failed: {error}", raw.status),
    }
}
