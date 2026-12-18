//! Proves `Node.js` inspector startup has quiesced via three native breakpoint checkpoints
//! (`after_wait` when the watchdog wakes to post, `before_wait` when it parks again, and the
//! outer `check` return) so teardown cannot race startup postings.

use crate::ThreadId as Pid;

use crate::control::{BreakpointOwner, Controller, Edit};
use crate::target::traits::LiveTraceOps;
use crate::{Error, Result, RuntimeId, VirtualAddress};

#[derive(Debug)]
pub(super) struct Startup {
    sites: [VirtualAddress; 3],
    posting: Option<Pid>,
    posted: bool,
    drain: Option<Drain>,
}

#[derive(Debug, Default)]
struct Drain {
    check: Option<Call>,
    returned: bool,
    verified: bool,
}

#[derive(Debug, Clone, Copy)]
struct Call {
    pid: Pid,
    return_stack: u64,
    returns_to: VirtualAddress,
}

impl Call {
    fn returned(self, pid: Pid, address: VirtualAddress, current_stack: u64) -> bool {
        pid == self.pid && address == self.returns_to && current_stack == self.return_stack
    }
}

impl Startup {
    pub(super) fn sites(&self) -> Vec<VirtualAddress> {
        let mut sites = self.sites[..2].to_vec();
        if let Some(drain) = &self.drain {
            sites.extend_from_slice(&self.sites[2..]);
            sites.extend(drain.check.map(|call| call.returns_to));
        }
        sites
    }

    pub(super) fn begin_drain(&mut self) {
        self.drain = Some(Drain::default());
    }

    fn verified(&self) -> bool {
        self.posted && self.drain.as_ref().is_some_and(|drain| drain.verified)
    }

    fn observe(&mut self, address: VirtualAddress, current_stack: u64, call: Call) -> bool {
        let [before, after, check] = self.sites;
        let pid = call.pid;
        if address == after {
            self.posting = Some(pid);
            self.posted = false;
            if let Some(drain) = self.drain.as_mut() {
                *drain = Drain::default();
            }
            record!("{pid} begins inspector startup postings");
            return false;
        }
        if address == before {
            if self.posting == Some(pid) {
                self.posted = true;
                record!("{pid} completed inspector startup postings");
            }
            return false;
        }
        let Some(drain) = self.drain.as_mut() else {
            return false;
        };
        if drain
            .check
            .is_some_and(|frame| frame.returned(pid, address, current_stack))
        {
            drain.check = None;
            drain.returned = true;
            record!("{pid} completed the outer check-phase native drain");
            true
        } else if address == check && self.posted && drain.check.is_none() && !drain.returned {
            drain.check = Some(call);
            true
        } else {
            false
        }
    }
}

pub(super) fn prepare_inspector_startup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &crate::control::runtimes::BoundRuntime,
) -> Result<()> {
    let addresses = bound
        .model
        .native_inspector()
        .and_then(crate::runtime_model::NativeInspectorRuntime::inspector_startup_hooks)
        .ok_or_else(|| {
            Error::RuntimeAgent("Node's inspector startup quiescence cannot be proven".into())
        })?;
    let sites = addresses
        .map(|address| bound.module.virtual_address(address))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let sites: [VirtualAddress; 3] = sites
        .try_into()
        .map_err(|_| Error::internal("three inspector startup checkpoints"))?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for &site in &sites[..2] {
        ctrl.ptrace.install_breakpoint(
            inferior.memory_thread(),
            &mut inferior.traps.breakpoints,
            site,
            BreakpointOwner::InspectorHook,
        )?;
        inferior.runtimes.inspectors.startup_planted.insert(site);
    }
    inferior.runtimes.inspectors.startup.insert(
        bound.id,
        Startup {
            sites,
            posting: None,
            posted: false,
            drain: None,
        },
    );
    Ok(())
}
pub(super) fn install_inspector_startup_hooks<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for address in inferior
        .runtimes
        .inspectors
        .startup
        .values()
        .flat_map(Startup::sites)
    {
        ctrl.ptrace.install_breakpoint(
            inferior.memory_thread(),
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::InspectorHook,
        )?;
        inferior.runtimes.inspectors.startup_planted.insert(address);
    }
    Ok(())
}
pub(super) fn note_inspector_startup_hook<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some(runtime) = inferior
        .runtimes
        .inspectors
        .startup
        .iter()
        .find_map(|(runtime, startup)| startup.sites().contains(&address).then_some(*runtime))
    else {
        return Ok(false);
    };
    if pid != inferior.main_thread
        && inferior
            .runtimes
            .inspectors
            .startup
            .get(&runtime)
            .is_some_and(|startup| address == startup.sites[2])
    {
        return Ok(true);
    }
    let registers = ctrl.ptrace.registers(pid)?;
    let current_stack = registers.stack_pointer();
    let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
    let call = Call {
        pid,
        return_stack: pending.stack,
        returns_to: pending.returns_to,
    };
    let startup = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .runtimes
        .inspectors
        .startup
        .get_mut(&runtime)
        .ok_or(Error::NotRunning)?;
    if startup.observe(address, current_stack, call) {
        super::super::internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
    }
    Ok(true)
}
pub(super) fn inspector_startup_verified<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        inferior
            .runtimes
            .inspectors
            .startup
            .get(&runtime)
            .is_none_or(Startup::verified)
    })
}
pub(super) fn verify_inspector_startup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    agent: VirtualAddress,
) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(startup) = inferior.runtimes.inspectors.startup.get(&runtime) else {
        return Ok(true);
    };
    if !startup.posted || !startup.drain.as_ref().is_some_and(|drain| drain.returned) {
        return Ok(false);
    }
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or(Error::NotRunning)?;
    let pending = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        inferior.memory_thread(),
        |stop| {
            bound
                .model
                .native_inspector()
                .ok_or_else(|| {
                    std::sync::Arc::<str>::from(
                        "the runtime cannot prove inspector startup quiescence",
                    )
                })?
                .inspector_startup_pending(stop, agent)
        },
    )
    .map_err(Error::RuntimeAgent)?;
    let drain = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .runtimes
        .inspectors
        .startup
        .get_mut(&runtime)
        .and_then(|startup| startup.drain.as_mut())
        .ok_or(Error::NotRunning)?;
    drain.verified = !pending;
    drain.returned = !pending;
    if !pending {
        record!("inspector startup async is clear after the outer interrupt drain");
    }
    Ok(!pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup() -> Startup {
        Startup {
            sites: [1, 2, 3].map(VirtualAddress::new),
            posting: None,
            posted: false,
            drain: Some(Drain::default()),
        }
    }

    fn call(pid: i32, stack: u64) -> Call {
        Call {
            pid: Pid::new(u64::from(pid.unsigned_abs())),
            return_stack: stack + 8,
            returns_to: VirtualAddress::new(4),
        }
    }

    #[test]
    fn startup_needs_a_completed_posting_cycle_before_a_whole_outer_check() {
        let mut startup = startup();
        assert!(!startup.observe(VirtualAddress::new(1), 200, call(10, 200)));
        assert!(
            !startup.posted,
            "the watchdog's initial wait is not completion"
        );
        assert!(!startup.observe(VirtualAddress::new(3), 100, call(11, 100)));
        startup.observe(VirtualAddress::new(2), 200, call(10, 200));
        startup.observe(VirtualAddress::new(1), 200, call(12, 200));
        assert!(
            !startup.posted,
            "a different thread cannot complete the posting"
        );
        startup.observe(VirtualAddress::new(1), 200, call(10, 200));
        assert!(startup.posted);
        assert!(startup.observe(VirtualAddress::new(3), 100, call(11, 100)));
        assert!(!startup.observe(VirtualAddress::new(3), 80, call(11, 80)));
        assert!(!startup.observe(VirtualAddress::new(4), 88, call(11, 88)));
        assert!(!startup.observe(VirtualAddress::new(4), 108, call(12, 108)));
        assert!(!startup.drain.as_ref().unwrap().returned);
        assert!(startup.observe(VirtualAddress::new(4), 108, call(11, 108)));
        assert!(startup.drain.as_ref().unwrap().returned);
        assert!(
            !startup.verified(),
            "the pending flag still needs an all-stop read"
        );
        startup.drain.as_mut().unwrap().verified = true;
        assert!(startup.verified());
        startup.observe(VirtualAddress::new(2), 200, call(10, 200));
        assert!(
            !startup.verified(),
            "a new posting invalidates the drain proof"
        );
        startup.observe(VirtualAddress::new(1), 200, call(10, 200));
        assert!(startup.posted);
        assert!(!startup.verified());
    }
}
