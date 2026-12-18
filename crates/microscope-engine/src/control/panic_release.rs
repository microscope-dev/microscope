//! Emergency tracee cleanup executed after a controller or waiter panic.
//!
//! Stops live threads and forked children, drains queued `SIGTRAP`/`SIGSTOP`, restores every
//! `0xCC` trap byte, rewinds `RIP` over hit traps, clears `DR7`, and detaches (or kills owned
//! inferiors) so tracees are not left deadlocked or crashing on orphaned breakpoints.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::ThreadId as Pid;
use tokio::sync::mpsc::error::TryRecvError;

use super::debug_registers::CONTROL_REGISTER;
use super::memory::holding_word;
use super::session::{Orphans, Session, Shutdown};
use super::{
    BREAKPOINT_OPCODE, Controller, ControllerMessage, Ending, Inferior, Signal, Tracked, WaitEvent,
    Waiter,
};
use crate::target::traits::LiveTraceOps;

use crate::VirtualAddress;

const STOP_WAIT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Seen {
    stopped: BTreeSet<Pid>,

    gone: BTreeSet<Pid>,

    signals: BTreeMap<Pid, Signal>,

    trapped: BTreeSet<Pid>,

    debugger_stops: BTreeSet<Pid>,

    delivered: BTreeSet<Pid>,
}

impl Seen {
    fn note(&mut self, status: &WaitEvent) {
        let pid = status.pid();
        match *status {
            WaitEvent::Exited(..) | WaitEvent::Signaled(..) => {
                self.stopped.remove(&pid);
                self.gone.insert(pid);
            }
            WaitEvent::Stopped(_, Signal::SIGTRAP) => {
                self.stopped.insert(pid);
                self.trapped.insert(pid);
            }
            WaitEvent::Stopped(_, signal) => {
                self.stopped.insert(pid);
                self.signals.insert(pid, signal);
            }
            WaitEvent::PtraceEvent(..) | WaitEvent::PtraceSyscall(_) => {
                self.stopped.insert(pid);
            }
            WaitEvent::Continued(_) => {}
        }
    }
}

pub(crate) fn release_after_panic<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    ctrl.shutdown.get_or_insert_with(Shutdown::default);

    let mut inferior = match std::mem::replace(&mut ctrl.session, Session::idle()) {
        Session::Traced(traced) => traced.inferior,
        Session::Draining { orphans, .. } => {
            release_orphans_after_panic(ctrl, orphans);
            return;
        }
        Session::Idle { .. } => return,
    };

    let tgid = inferior.tgid;
    let (unannounced_children, unannounced_threads): (Vec<Pid>, Vec<Pid>) =
        (inferior.tracked.iter())
            .filter(|(_, record)| matches!(record, Tracked::EarlyStop(_)))
            .map(|(&pid, _)| pid)
            .partition(|&pid| {
                ctrl.ptrace
                    .thread_group_id(pid)
                    .is_ok_and(|group| group != tgid)
            });
    let threads: Vec<Pid> = (inferior.threads.keys().copied())
        .chain(unannounced_threads)
        .collect();
    let children: Vec<Pid> = (inferior.tracked.iter())
        .filter(|(_, record)| matches!(record, Tracked::ForkChild { .. }))
        .map(|(&pid, _)| pid)
        .chain(unannounced_children)
        .collect();
    let sites = inferior.inherited_sites();

    if inferior.origin.owned() && ctrl.ending == Ending::Kill {
        record!("killing {} after a panic", tgid);
        let _ = ctrl.ptrace.kill(tgid, Signal::SIGKILL);
        let seen = stop_for_release(
            ctrl,
            inferior.waiter.take(),
            &[],
            &children,
            None,
            BTreeSet::new(),
            |_| false,
        );
        settle_children_after_panic(ctrl, &inferior, children, &seen, &sites);
        return;
    }

    record!("releasing {} after a panic", tgid);
    let seen = release_threads_after_panic(ctrl, &mut inferior, &threads, &children, &sites);
    settle_children_after_panic(ctrl, &inferior, children, &seen, &sites);
}
fn release_threads_after_panic<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    inferior: &mut Inferior,
    threads: &[Pid],
    children: &[Pid],
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
) -> Seen {
    let tgid = inferior.tgid;

    let seized = inferior.origin.seized();
    let debugger_stops: BTreeSet<Pid> = (inferior.threads.iter())
        .filter(|(_, thread)| !seized && thread.debugger_stop_pending)
        .map(|(&pid, _)| pid)
        .collect();
    let mut seen = stop_for_release(
        ctrl,
        inferior.waiter.take(),
        threads,
        children,
        (!seized).then_some(tgid),
        debugger_stops,
        |pid| {
            inferior
                .threads
                .get(&pid)
                .is_some_and(|thread| inferior.exited_leader(pid, thread))
        },
    );

    let sigstop = Signal::sigstop(ctrl.ptrace.target().os);
    let signal_for = |pid: Pid, seen: &Seen| {
        let thread = inferior.threads.get(&pid);
        seen.signals
            .get(&pid)
            .copied()
            .filter(|&signal| signal != sigstop || !seen.debugger_stops.contains(&pid))
            .or_else(|| {
                thread
                    .filter(|_| !seen.delivered.contains(&pid))
                    .and_then(|thread| thread.pending_signal.or(thread.held_signal))
                    .map(|pending| pending.signal)
            })
            .filter(|&signal| ctrl.traps.signals.get(signal).pass)
    };

    drain_queued_traps_for_release(ctrl, threads, &mut seen);

    let live = |pid: &Pid, seen: &Seen| seen.stopped.contains(pid) && !seen.gone.contains(pid);
    let stopped: Vec<Pid> = threads
        .iter()
        .copied()
        .filter(|pid| live(pid, &seen))
        .collect();
    if let Some(&memory) = stopped.first() {
        restore_every_trap(ctrl, memory, sites);
    }

    let traps: BTreeSet<VirtualAddress> = sites
        .iter()
        .filter(|&&(_, original)| original.first_byte() != BREAKPOINT_OPCODE)
        .map(|&(address, _)| address)
        .collect();
    for &pid in &stopped {
        if seen.trapped.contains(&pid) {
            rewind_over_trap(ctrl, pid, &traps);
        }

        let _ = ctrl.ptrace.write_debug_register(pid, CONTROL_REGISTER, 0);
    }

    drain_debugger_stops_for_release(ctrl, &stopped, &mut seen, signal_for);

    let released: Vec<Pid> = stopped.into_iter().filter(|pid| live(pid, &seen)).collect();
    for &pid in &released {
        let _ = ctrl.ptrace.detach(pid, signal_for(pid, &seen));
    }

    record!(
        "released {} after a panic: {} of {} threads stopped",
        tgid,
        released.len(),
        threads.len()
    );
    seen
}
fn settle_children_after_panic<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    inferior: &Inferior,
    children: Vec<Pid>,
    seen: &Seen,
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
) {
    let live = |pid: &Pid| seen.stopped.contains(pid) && !seen.gone.contains(pid);
    for child in children.into_iter().filter(live) {
        let (child_sites, vfork) = match inferior.tracked.get(&child) {
            Some(Tracked::ForkChild { sites, vfork }) => (sites.as_slice(), *vfork),
            _ => (sites, false),
        };
        super::lifecycle::scrub_and_settle(ctrl, inferior.tgid, child, child_sites, vfork);
    }
}
fn release_orphans_after_panic<P: LiveTraceOps>(ctrl: &mut Controller<P>, mut orphans: Orphans) {
    record!(
        "releasing the fork children of {} after a panic",
        orphans.parent
    );
    let children: Vec<Pid> = orphans.children.keys().copied().collect();
    let seen = stop_for_release(
        ctrl,
        orphans.waiter.take(),
        &[],
        &children,
        None,
        BTreeSet::new(),
        |_| false,
    );
    for child in children {
        if seen.stopped.contains(&child)
            && !seen.gone.contains(&child)
            && let Some(sites) = orphans.children.get(&child)
        {
            super::lifecycle::scrub_and_settle(ctrl, orphans.parent, child, sites, false);
        }
    }
}
fn stop_for_release<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    mut waiter: Option<Waiter>,
    threads: &[Pid],
    children: &[Pid],
    signaled: Option<crate::ProcessId>,
    debugger_stops: BTreeSet<Pid>,
    zombie: impl Fn(Pid) -> bool,
) -> Seen {
    let mut seen = Seen {
        debugger_stops,
        ..Seen::default()
    };

    for message in ctrl.inbox.pending.borrow_mut().drain(..) {
        if let ControllerMessage::Wait(status) = message {
            seen.note(&status);
        }
    }

    let take_queued = |seen: &mut Seen| {
        while let Ok(message) = ctrl.inbox.messages.borrow_mut().try_recv() {
            if let ControllerMessage::Wait(status) = message {
                seen.note(&status);
            }
        }
    };

    let waiter_failed = waiter.as_ref().is_some_and(Waiter::failed);
    if waiter_failed && let Some(waiter) = waiter.take() {
        let _ = waiter.stop_and_join(|| take_queued(&mut seen));
    }

    let mut awaited = BTreeSet::new();
    for &pid in threads.iter().chain(children) {
        if zombie(pid) {
            continue;
        }

        if ctrl.ptrace.registers(pid).is_ok() {
            seen.stopped.insert(pid);
        } else if !seen.gone.contains(&pid) {
            match signaled {
                Some(process) if threads.contains(&pid) => {
                    let _ = ctrl.ptrace.request_stop(process, pid);
                    seen.debugger_stops.insert(pid);
                }
                _ => {
                    let _ = ctrl.ptrace.interrupt(pid);
                }
            }
            awaited.insert(pid);
        }
    }

    let deadline = Instant::now() + STOP_WAIT;
    while awaited
        .iter()
        .any(|pid| !seen.stopped.contains(pid) && !seen.gone.contains(pid))
        && Instant::now() < deadline
    {
        if waiter_failed {
            for &pid in &awaited {
                while let Some(status) = ctrl.ptrace.poll_status(pid) {
                    seen.note(&status);
                }
            }
        }

        match ctrl.inbox.messages.borrow_mut().try_recv() {
            Ok(ControllerMessage::Wait(status)) => seen.note(&status),
            Ok(
                ControllerMessage::Request(_)
                | ControllerMessage::AgentTimeout
                | ControllerMessage::Inspector(_),
            ) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
            Err(TryRecvError::Disconnected) => break,
        }
    }

    if let Some(waiter) = waiter.take() {
        let _ = waiter.stop_and_join(|| take_queued(&mut seen));
    }

    take_queued(&mut seen);

    for &pid in threads.iter().chain(children) {
        while let Some(status) = ctrl.ptrace.poll_status(pid) {
            seen.note(&status);
        }
    }

    seen
}
fn drain_queued_traps_for_release<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    threads: &[Pid],
    seen: &mut Seen,
) {
    let queued: Vec<Pid> = threads
        .iter()
        .copied()
        .filter(|pid| {
            seen.stopped.contains(pid) && !seen.gone.contains(pid) && !seen.trapped.contains(pid)
        })
        .filter(|&pid| {
            ctrl.ptrace
                .queued_signal(pid, Signal::SIGTRAP)
                .unwrap_or(false)
        })
        .collect();

    let resumed: Vec<Pid> = queued
        .into_iter()
        .filter(|&pid| ctrl.ptrace.continue_execution(pid, None).is_ok())
        .collect();
    await_stops(ctrl, &resumed, seen);
}
fn drain_debugger_stops_for_release<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    threads: &[Pid],
    seen: &mut Seen,
    signal_for: impl Fn(Pid, &Seen) -> Option<Signal>,
) {
    let queued: Vec<Pid> = threads
        .iter()
        .copied()
        .filter(|pid| seen.debugger_stops.contains(pid) && !seen.gone.contains(pid))
        .filter(|&pid| {
            ctrl.ptrace
                .queued_signal(pid, Signal::sigstop(ctrl.ptrace.target().os))
                .unwrap_or(false)
        })
        .collect();

    let mut resumed = Vec::new();
    for pid in queued {
        let signal = signal_for(pid, seen);
        if ctrl.ptrace.continue_execution(pid, signal).is_ok() {
            if signal.is_some() {
                seen.signals.remove(&pid);
                seen.delivered.insert(pid);
            }
            resumed.push(pid);
        }
    }

    await_stops(ctrl, &resumed, seen);
}
fn await_stops<P: LiveTraceOps>(ctrl: &Controller<P>, resumed: &[Pid], seen: &mut Seen) {
    for pid in resumed {
        seen.stopped.remove(pid);
    }

    let deadline = Instant::now() + STOP_WAIT;
    loop {
        while let Ok(message) = ctrl.inbox.messages.borrow_mut().try_recv() {
            if let ControllerMessage::Wait(status) = message {
                seen.note(&status);
            }
        }
        for &pid in resumed {
            while let Some(status) = ctrl.ptrace.poll_status(pid) {
                seen.note(&status);
            }
        }

        let waiting = resumed
            .iter()
            .any(|pid| !seen.stopped.contains(pid) && !seen.gone.contains(pid));
        if !waiting || Instant::now() >= deadline {
            return;
        }

        std::thread::sleep(Duration::from_millis(1));
    }
}
fn restore_every_trap<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
) {
    for &(address, original) in sites {
        let (word_address, offset) = holding_word(address.get());
        let Ok(word) = ctrl.ptrace.read_memory_word(pid, word_address) else {
            continue;
        };

        let mut bytes = word.to_ne_bytes();
        let byte = offset.of(&mut bytes);
        if *byte == BREAKPOINT_OPCODE {
            *byte = original.first_byte();
            let _ = ctrl
                .ptrace
                .write_word(pid, word_address, u64::from_ne_bytes(bytes));
        }
    }
}
fn rewind_over_trap<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    traps: &BTreeSet<VirtualAddress>,
) {
    let Ok(metadata) = ctrl.ptrace.signal_metadata(pid) else {
        return;
    };

    if metadata.code != crate::target::events::SI_KERNEL {
        return;
    }

    let Ok(mut registers) = ctrl.ptrace.registers(pid) else {
        return;
    };

    let Some(address) = registers.breakpoint_address() else {
        return;
    };

    if traps.contains(&address) {
        registers.set_program_counter(address);
        let _ = ctrl.ptrace.set_registers(pid, registers);
    }
}
