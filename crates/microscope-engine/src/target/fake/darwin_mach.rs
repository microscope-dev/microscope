//! Darwin arm64 Mach target personality for [`FakeTrace`] and model tests
//! covering every Darwin-specific debugger quirk across breakpoints,
//! watchpoints, stepping, signals, thread lifecycle, fork, exec, and detach.

use super::*;
use crate::arch::SavedTrap;
use crate::arch::aarch64::BREAKPOINT_OPCODE_BYTES;

/// ARM64 `nop` (`0xd503201f`) used as the saved instruction underneath
/// synthetic `DarwinMach` breakpoints.
const ARM64_NOP_BYTES: [u8; 4] = 0xd503_201f_u32.to_le_bytes();

/// ARM64 `brk #0xf000` (`0xd43e0000`, emitted by `__builtin_debugtrap()`).
const ARM64_DEBUGTRAP_WORD: u64 = 0xd43e_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetPersonality {
    #[default]
    LinuxPtrace,
    DarwinMach,
}

impl TargetPersonality {
    #[must_use]
    pub const fn target_description(self) -> crate::TargetDescription {
        match self {
            Self::LinuxPtrace => crate::TargetDescription::X86_64,
            Self::DarwinMach => crate::TargetDescription::AARCH64_MACOS,
        }
    }

    #[must_use]
    pub fn sectionless_executable(self) -> Arc<[u8]> {
        match self {
            Self::LinuxPtrace => sectionless_elf(),
            Self::DarwinMach => {
                // Minimal 32-byte arm64 Mach-O `MH_EXECUTE` header (`MH_MAGIC_64`).
                let mut bytes = Vec::with_capacity(32);
                for word in [
                    0xfeed_facf_u32, // MH_MAGIC_64
                    0x0100_000c,     // CPU_TYPE_ARM64
                    0,               // CPU_SUBTYPE_ARM64_ALL
                    2,               // MH_EXECUTE
                    0,               // ncmds
                    0,               // sizeofcmds
                    0,               // flags
                    0,               // reserved
                ] {
                    bytes.extend_from_slice(&word.to_le_bytes());
                }
                bytes.into()
            }
        }
    }

    #[must_use]
    pub const fn nop_trap(self) -> SavedTrap {
        match self {
            Self::LinuxPtrace => SavedTrap::from_byte(0x90),
            Self::DarwinMach => SavedTrap::from_bytes_4(ARM64_NOP_BYTES),
        }
    }
}

fn darwin_harness(threads: i32) -> WatchHarness {
    watch_harness_with(threads, TargetPersonality::DarwinMach)
}

fn darwin_hit_harness(thread_count: i32, hit_condition: &str) -> WatchHarness {
    let mut harness = darwin_harness(thread_count);
    harness.controller.traps.breakpoints.push(Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(HIT_SITE)),
        locations: Arc::from([ResolvedBreakpointLocation {
            location: crate::BreakpointLocation::Virtual(VirtualAddress::new(HIT_SITE)),
            code_instances: Arc::from([]),
            library: None,
        }]),
        hit_condition: Some(hit_condition.parse().expect("test hit condition")),
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    });
    harness.controller.traps.next_breakpoint_id = 2;
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(HIT_SITE),
        BreakpointSite {
            saved: SavedTrap::from_bytes_4(ARM64_NOP_BYTES),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.store(
        HIT_SITE,
        u64::from(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES)),
    );
    harness.start_continue();
    harness.trace().take_actions();
    harness
}

fn deliver_slotless_watch_fault(
    harness: &mut WatchHarness,
    pid: Pid,
    fault_address: u64,
) -> Result<()> {
    harness.trace().siginfo.borrow_mut().insert(
        pid,
        SignalMetadata {
            code: TRAP_HARDWARE_BREAKPOINT,
            sender: None,
            fault_address: Some(fault_address),
        },
    );
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, Signal::SIGTRAP))
}

#[test]
fn darwin_four_byte_brk_hits_at_pc_and_repairs_declined_hits() {
    let mut harness = darwin_hit_harness(3, "==2");
    let [first, second, third] = harness.threads[..] else {
        panic!("three threads");
    };

    // On AArch64, `brk #0` stops with `pc == HIT_SITE` (not `HIT_SITE + 1`).
    harness
        .hit_at(first, HIT_SITE)
        .expect("declined brk #0 hit");
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&Action::RequestStop(second)),
        "{actions:?}"
    );
    assert!(actions.contains(&Action::RequestStop(third)), "{actions:?}");
    assert!(
        actions.contains(&Action::SetPc {
            pid: first,
            pc: HIT_SITE,
        }),
        "pc stays at HIT_SITE on arm64: {actions:?}"
    );

    harness.settle_requested_stops();
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            Action::RemoveSite(VirtualAddress::new(HIT_SITE)),
            Action::Step(first),
        ]),
        "{actions:?}"
    );
    assert_eq!(
        harness
            .trace()
            .read_word(first, HIT_SITE)
            .expect("read nop")
            & 0xffff_ffff,
        u64::from(u32::from_le_bytes(ARM64_NOP_BYTES)),
        "4-byte arm64 nop restored during repair"
    );

    harness
        .finish_step(first)
        .expect("one-shot MDSCR_EL1.SS repair step");
    assert_eq!(
        harness
            .trace()
            .read_word(first, HIT_SITE)
            .expect("read brk")
            & 0xffff_ffff,
        u64::from(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES)),
        "4-byte arm64 brk #0 reinstalled after repair"
    );
    assert_eq!(harness.published_stops(), 0);
    assert_eq!(harness.hit_count(), 1);

    harness.hit_at(second, HIT_SITE).expect("second brk #0 hit");
    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(site_hit(2)));
    assert_eq!(harness.published_stops(), 1);
}

#[test]
fn darwin_program_debugtrap_and_removed_trap_use_four_byte_arm64_instructions() {
    let mut harness = darwin_harness(1);
    let pid = harness.threads[0];

    // 1. Program-inserted `__builtin_debugtrap()` (`brk #0xf000`) at 0x80.
    harness.store(0x80, ARM64_DEBUGTRAP_WORD);
    harness.start_continue();
    harness.hit_at(pid, 0x80).expect("program debugtrap");
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::ProgramBreakpoint {
            address: Some(VirtualAddress::new(0x80)),
        })
    );

    // 2. Removed 4-byte trap still rewinds/restarts cleanly when a late stop lands at pc == addr.
    let bp = harness.add_breakpoint(0x100);
    assert_eq!(
        harness
            .trace()
            .read_word(pid, 0x100)
            .expect("brk installed")
            & 0xffff_ffff,
        u64::from(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES))
    );
    let _ = harness
        .edit(|reply| Edit::RemoveBreakpoint { id: bp.id, reply })
        .try_recv()
        .expect("removed");
    assert_eq!(
        harness.trace().read_word(pid, 0x100).expect("nop restored") & 0xffff_ffff,
        u64::from(u32::from_le_bytes(ARM64_NOP_BYTES))
    );
    harness.start_continue();
    harness.trace().take_actions();
    harness
        .hit_at(pid, 0x100)
        .expect("stale trap at removed site");
    assert_eq!(
        harness.public_reason(),
        None,
        "removed trap is silent and restarted"
    );
    let actions = harness.trace().take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Continue { pid: p, .. } if *p == pid)),
        "thread resumed past removed trap: {actions:?}"
    );
}

#[test]
fn darwin_slotless_watchpoint_resolves_owners_by_fault_address_without_dr6() {
    let mut harness = darwin_harness(1);
    let pid = harness.threads[0];
    let watched = 0x2000_u64;
    harness.store(watched, 41);
    let wp = harness.add(watched, 8).expect("arm arm64 watchpoint");

    harness.start_continue();
    harness.trace().take_actions();
    // Simulate pre-write step-over having completed the store (41 -> 42) and
    // delivering Mach EXC_BREAKPOINT [0x102, fault_address] with zero DR6 reads.
    harness.store(watched, 42);
    deliver_slotless_watch_fault(&mut harness, pid, watched + 4).expect("slotless watch hit");

    let actions = harness.trace().take_actions();
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            Action::ReadDebugReg { index: 6, .. } | Action::WriteDebugReg { index: 6, .. }
        )),
        "arm64 slotless watchpoints must never read or clear x86 DR6: {actions:?}"
    );
    let Some(StopReason::Watchpoint { hits }) = harness.public_reason() else {
        panic!(
            "expected watchpoint stop, got {:?}",
            harness.public_reason()
        );
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].watchpoint, wp.id);
    assert_eq!(hits[0].previous.as_deref(), Some(&41_u64.to_le_bytes()[..]));
    assert_eq!(hits[0].current.as_deref(), Some(&42_u64.to_le_bytes()[..]));
}

#[test]
fn darwin_batched_multithread_stops_and_darwin_signals_prioritize_breakpoint() {
    let mut harness = darwin_hit_harness(3, ">=1");
    let [first, second, third] = harness.threads[..] else {
        panic!("three threads");
    };

    // Thread `first` hits Darwin SIGURG (16) while thread `second` hits `brk #0`
    // in the same batched Mach exception window; `third` settles with Darwin SIGSTOP (17).
    harness.trace().set_siginfo(first, 0, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(first, Signal::MACOS_SIGURG))
        .expect("darwin SIGURG stop");
    harness
        .hit_at(second, HIT_SITE)
        .expect("coincident brk #0 stop");
    harness.settle_requested_stops();

    assert_eq!(harness.public_reason(), Some(site_hit(1)));
    assert_eq!(harness.published_stops(), 1);
    assert_eq!(harness.thread(third).state, NativeThreadState::Stopped);
}

#[test]
fn darwin_exec_task_port_swap_consumes_darwin_sigstop_and_fork_scrubs_four_byte_traps() {
    let mut harness = darwin_harness(1);
    let pid = harness.threads[0];
    let _bp = harness.add_breakpoint(0x200);
    harness.start_continue();
    crate::control::run_control::request_stops(&mut harness.controller).expect("request stop");
    *harness.trace().clone.borrow_mut() = Some((pid, pid));

    // Exec delivers EVENT_EXEC followed by a stale Darwin SIGSTOP (17) from request_stops.
    harness
        .event(pid, crate::target::events::EVENT_EXEC)
        .expect("exec event");
    harness.published();
    harness.trace().set_siginfo(
        pid,
        crate::target::events::SI_TKILL,
        Some(i32::try_from(std::process::id()).expect("pid fits")),
    );
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, Signal::MACOS_SIGSTOP))
        .expect("consume internal darwin SIGSTOP after exec");
    assert_eq!(
        harness.stopped(),
        None,
        "internal Darwin SIGSTOP is not a user stop"
    );

    // Fork child inherits the 4-byte `brk #0` at 0x300 and must have all 4 bytes scrubbed.
    let mut fork_harness = darwin_harness(1);
    let parent = fork_harness.threads[0];
    let child = Pid::new(6100);
    let _bp2 = fork_harness.add_breakpoint(0x300);
    fork_harness.start_continue();
    *fork_harness.trace().clone.borrow_mut() = Some((child, child));
    fork_harness
        .event(parent, crate::target::events::EVENT_FORK)
        .expect("fork event");
    fork_harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::MACOS_SIGSTOP))
        .expect("forked child initial darwin SIGSTOP");
    let actions = fork_harness.trace().take_actions();
    let expected_nop = u64::from(u32::from_le_bytes(ARM64_NOP_BYTES));
    assert!(
        actions.contains(&Action::WriteWord {
            pid: child,
            address: 0x300,
            value: expected_nop,
        }),
        "unfollowed forked child had all 4 bytes of arm64 brk #0 scrubbed: {actions:?}"
    );
    assert!(
        actions.contains(&Action::Detach {
            pid: child,
            signal: None,
        }),
        "unfollowed forked child was cleanly detached: {actions:?}"
    );
}

#[test]
fn darwin_panic_release_restores_four_byte_brk_and_detaches() {
    let mut harness = darwin_harness(2);
    harness.attached();
    let [first, second] = harness.threads[..] else {
        panic!("two threads");
    };
    let _bp = harness.add_breakpoint(0x400);
    assert_eq!(
        harness
            .trace()
            .read_word(first, 0x400)
            .expect("brk present")
            & 0xffff_ffff,
        u64::from(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES))
    );
    harness.trace().take_actions();

    harness.controller.release_after_panic();
    let actions = harness.trace().take_actions();
    let expected_nop = u64::from(u32::from_le_bytes(ARM64_NOP_BYTES));
    assert!(
        actions.contains(&Action::WriteWord {
            pid: first,
            address: 0x400,
            value: expected_nop,
        }),
        "panic_release restored all 4 bytes of arm64 trap: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Detach { pid, .. } if *pid == first)),
        "{actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Detach { pid, .. } if *pid == second)),
        "{actions:?}"
    );
}

#[test]
fn darwin_discovery_during_a_stop_does_not_acknowledge_the_leaders_stop() {
    let mut harness = darwin_hit_harness(2, ">=1");
    let leader = harness.threads[0];
    let worker = harness.threads[1];
    let child = Pid::new(5099);
    harness.hit_at(worker, HIT_SITE).expect("worker trapped");

    // A new thread appears while the controller is waiting for the leader to stop.
    harness
        .controller
        .process_wait(WaitEvent::ThreadDiscovered(child))
        .expect("discover");
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::MACOS_SIGSTOP))
        .expect("birth stop");
    assert_eq!(harness.published_stops(), 0);
    harness.settle_requested_stops();
    assert_eq!(harness.published_stops(), 1);

    harness.resume().expect("repair worker");
    harness.finish_step(worker).expect("step past the trap");
    let actions = harness.trace().take_actions();
    for tid in [leader, worker, child] {
        assert_eq!(
            actions
                .iter()
                .filter(|action| **action == Action::cont(tid))
                .count(),
            1,
            "{actions:?}"
        );
    }
}

#[test]
fn darwin_vanished_thread_exit() {
    let mut two = darwin_harness(2);
    let [t0, t1] = two.threads[..] else {
        panic!("two threads");
    };
    two.start_continue();
    two.trace().vanished.borrow_mut().insert(t1);
    two.controller.handle_wait(WaitEvent::Exited(t1, 0));
    two.trace().set_siginfo(t0, 0, Some(1));
    two.controller
        .handle_wait(WaitEvent::Stopped(t0, Signal::MACOS_SIGUSR1));
    let snap = two.controller.snapshot();
    assert_eq!(
        snap.threads.len(),
        1,
        "vanished Darwin worker removed cleanly"
    );
    assert_eq!(snap.threads[0].id, debug_thread_id(t0));
}

#[test]
fn darwin_spurious_step_trap_and_signal_only_detach() {
    let mut harness = darwin_harness(1);
    let pid = harness.threads[0];
    harness.attached();
    harness.trace().set_pc(pid, 0x5000);
    harness.start_continue();

    // Deliver Darwin SIGUSR1 (30) then detach passing signal name for macOS.
    harness.trace().set_siginfo(pid, 0, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, Signal::MACOS_SIGUSR1))
        .expect("darwin SIGUSR1 stop");
    assert!(matches!(
        harness.public_reason(),
        Some(StopReason::Exception(info)) if info.code == Signal::MACOS_SIGUSR1.code()
    ));

    let (reply, mut rx) = oneshot::channel();
    let _ = send(&mut harness, Request::Shutdown { reply });
    assert!(matches!(rx.try_recv(), Ok(Ok(()))));
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&Action::Detach {
            pid,
            signal: Some(Signal::MACOS_SIGUSR1),
        }),
        "signal-only detach preserves Darwin SIGUSR1: {actions:?}"
    );
}
