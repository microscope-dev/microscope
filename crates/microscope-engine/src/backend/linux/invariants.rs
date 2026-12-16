//! Debug-build structural invariant checks for `Controller` and `Inferior`.
//!
//! Checks are strided by state size (`invariant_check_stride`) so large binaries and
//! many-thread targets stay fast while small tests check every message.

use std::collections::BTreeSet;

use super::session::Session;
use super::trap::{Lift, Trap};
use super::{BreakpointOwner, Controller, Inferior, NativeThreadState, debug_thread_id};
use crate::backend::linux::native::InspectionOps;

const CHECKED_EVERY_MESSAGE: usize = 256;

impl<P: InspectionOps> Controller<P> {
    pub(super) fn invariant_check_stride(&self) -> u64 {
        let size = self.traps.breakpoints.len()
            + self.modules.loaded.len()
            + self.session.inferior().map_or(0, |inferior| {
                inferior.traps.breakpoints.len()
                    + inferior.threads.len()
                    + inferior.traps.watch.watchpoints.len()
            });
        u64::try_from(size / CHECKED_EVERY_MESSAGE).map_or(u64::MAX, |stride| stride.max(1))
    }

    pub(super) fn check_invariants(&self) {
        self.check_modules();
        self.check_user_breakpoints();
        self.check_session();
        if let Some(inferior) = self.session.inferior() {
            inferior.check_invariants(self.shutdown.is_some());
            self.check_run_phase(inferior);
            self.check_watchpoint_ids(inferior);
            self.check_managed(inferior);
            for (&runtime, installation) in &inferior.runtimes.agents {
                installation.check_invariants(runtime);
            }
        }
    }

    fn check_run_phase(&self, inferior: &Inferior) {
        debug_assert!(
            !inferior.run.is_idle() || self.shutdown.is_some() || self.session.starting(),
            "inferior {} runs no execution, gathers no stop, and has no stop published",
            inferior.tgid
        );
    }

    fn check_managed(&self, inferior: &Inferior) {
        let lists = |breakpoint: &crate::Breakpoint, location: &crate::ManagedLocation| {
            super::breakpoints::managed_locations(breakpoint).any(|listed| listed == location)
        };

        for (location, owners) in inferior.traps.managed.owned() {
            debug_assert!(!owners.is_empty(), "a managed location has no owners");
            for &owner in owners {
                debug_assert!(
                    self.traps
                        .breakpoints
                        .iter()
                        .any(|breakpoint| breakpoint.id == owner
                            && breakpoint.enabled
                            && lists(breakpoint, location)),
                    "breakpoint {owner} owns a managed location it does not list while enabled"
                );
            }
        }

        let sites_live = !self.session.starting()
            && inferior
                .threads
                .iter()
                .all(|(&pid, thread)| inferior.settled(pid, thread));

        if sites_live {
            for breakpoint in self
                .traps
                .breakpoints
                .iter()
                .filter(|breakpoint| breakpoint.enabled)
            {
                for location in super::breakpoints::managed_locations(breakpoint) {
                    debug_assert!(
                        inferior.traps.managed.owns(location, breakpoint.id),
                        "breakpoint {} lists a managed location it does not own",
                        breakpoint.id
                    );
                }
            }
        }
    }

    fn check_modules(&self) {
        let mut images = BTreeSet::new();

        for (&id, module) in &self.modules.loaded {
            debug_assert_eq!(
                module.loaded.id, id,
                "module table key {id:?} holds module {:?}",
                module.loaded.id
            );
            debug_assert!(
                id.get() < self.modules.next_module_id,
                "module {id:?} is not below the next module id {}",
                self.modules.next_module_id
            );
            debug_assert!(
                module.loaded.image.get() < self.modules.next_image_id,
                "module {id:?} has image {:?}, not below the next image id {}",
                module.loaded.image,
                self.modules.next_image_id
            );
            if let Some(window) = module.loaded.window {
                debug_assert!(
                    !window.is_empty(),
                    "module {id:?} has an empty window {window:?}"
                );
                debug_assert!(
                    self.modules
                        .loaded
                        .values()
                        .any(|source| source.loaded.window.is_none()
                            && source.loaded.image == module.loaded.image),
                    "module {id:?} copies image {:?}, which no module binds whole",
                    module.loaded.image
                );
                continue;
            }
            let first = images.insert(module.loaded.image);
            debug_assert!(
                first,
                "image {:?} is bound whole to more than one loaded module",
                module.loaded.image
            );
        }

        debug_assert!(
            self.modules
                .loaded
                .get(&self.modules.main.id)
                .is_some_and(|main| main.loaded.image == self.modules.main.image.id()),
            "main module {:?} is not the executable's image {:?}",
            self.modules.main.id,
            self.modules.main.image.id()
        );
    }

    fn check_user_breakpoints(&self) {
        self.traps.breakpoints.check_invariants();
        let mut ids = BTreeSet::new();

        for breakpoint in &self.traps.breakpoints {
            debug_assert!(
                breakpoint.id.get() < self.traps.next_breakpoint_id,
                "breakpoint {} is not below the next breakpoint id {}",
                breakpoint.id,
                self.traps.next_breakpoint_id
            );
            let first = ids.insert(breakpoint.id);
            debug_assert!(first, "breakpoint {} is listed twice", breakpoint.id);
        }

        for &id in self.traps.catchpoints.keys() {
            debug_assert!(
                id.get() < self.traps.next_catchpoint_id,
                "catchpoint {id} is not below the next catchpoint id {}",
                self.traps.next_catchpoint_id
            );
        }
    }

    fn check_watchpoint_ids(&self, inferior: &Inferior) {
        for &id in inferior.traps.watch.watchpoints.keys() {
            debug_assert!(
                id.get() < self.traps.next_watchpoint_id,
                "watchpoint {id} is not below the next watchpoint id {}",
                self.traps.next_watchpoint_id
            );
        }
    }

    fn check_session(&self) {
        match &self.session {
            Session::Idle { .. } => {}
            Session::Traced(traced) => debug_assert!(
                self.shutdown.is_none() || traced.startup.is_none(),
                "a launch or attach of {} is still starting during shutdown",
                traced.inferior.tgid
            ),
            Session::Draining {
                orphans, deferred, ..
            } => {
                debug_assert!(
                    !orphans.children.is_empty() || !orphans.killed.is_empty(),
                    "orphans of {} are kept with no child left to wait for",
                    orphans.parent
                );
                for pid in &orphans.killed {
                    debug_assert!(
                        !orphans.children.contains_key(pid),
                        "orphan {pid} is both awaiting its first stop and killed"
                    );
                }
                debug_assert!(
                    self.shutdown.is_none() || deferred.is_none(),
                    "a launch or attach is held for orphans of {} during shutdown",
                    orphans.parent
                );
            }
        }
    }
}

impl Inferior {
    fn check_invariants(&self, shutting_down: bool) {
        self.check_sites();
        self.check_traps(shutting_down);
        self.check_threads(shutting_down);
        if !shutting_down {
            self.check_stop();
        }

        self.check_watches();
    }

    fn check_sites(&self) {
        let stack_moves = self.traps.stack_moves.planted();
        let interpreted_moves = self.traps.interpreted_moves.planted();
        let resolvers = self.steps.indirect.planted();
        let inspector_hooks = self.runtimes.inspectors.planted();

        for (owner, planted) in [
            (BreakpointOwner::StackMove, &stack_moves),
            (BreakpointOwner::InterpretedMove, &interpreted_moves),
            (BreakpointOwner::Resolver, &resolvers),
            (BreakpointOwner::InspectorHook, &inspector_hooks),
        ] {
            for address in planted {
                debug_assert!(
                    self.traps
                        .breakpoints
                        .get(address)
                        .is_some_and(|site| site.owners.contains(&owner)),
                    "the site at {address} is recorded for {owner:?}, which does not own it"
                );
            }
        }

        for (&address, site) in &self.traps.breakpoints {
            debug_assert!(
                !site.owners.is_empty(),
                "the site at {address} has no owners"
            );
            for owner in &site.owners {
                match owner {
                    BreakpointOwner::Plan(execution) => {
                        debug_assert!(
                            self.traps
                                .plan_sites
                                .get(execution)
                                .is_some_and(|sites| sites.contains(&address)),
                            "execution {execution} owns the site at {address} \
                             but does not record it"
                        );
                    }
                    BreakpointOwner::Loader => debug_assert_eq!(
                        self.traps.loader_site,
                        Some(address),
                        "the loader owns the site at {address}, not its recorded site"
                    ),
                    BreakpointOwner::Runtime => debug_assert!(
                        self.runtimes.hooks.contains_key(&address),
                        "a runtime hook owns the site at {address}, but none is recorded"
                    ),
                    BreakpointOwner::StackMove => debug_assert!(
                        stack_moves.contains(&address),
                        "a stack mover owns the site at {address}, but none is recorded"
                    ),
                    BreakpointOwner::InterpretedMove => debug_assert!(
                        interpreted_moves.contains(&address),
                        "an interpreted move owns the site at {address}, but none is recorded"
                    ),
                    BreakpointOwner::Resolver => debug_assert!(
                        resolvers.contains(&address),
                        "a resolver owns the site at {address}, but none is recorded"
                    ),
                    BreakpointOwner::InspectorHook => debug_assert!(
                        inspector_hooks.contains(&address),
                        "the inspector's hook owns the site at {address}, but none is recorded"
                    ),
                    BreakpointOwner::User(_) => {}
                }
            }
        }

        if let Some(address) = self.traps.loader_site {
            debug_assert!(
                self.traps
                    .breakpoints
                    .get(&address)
                    .is_some_and(|site| site.owners.contains(&BreakpointOwner::Loader)),
                "the loader's site at {address} has no loader owner"
            );
        }

        for &address in self.runtimes.hooks.keys() {
            debug_assert!(
                self.traps
                    .breakpoints
                    .get(&address)
                    .is_some_and(|site| site.owners.contains(&BreakpointOwner::Runtime)),
                "the runtime hook at {address} has no runtime owner"
            );
        }
    }

    fn check_traps(&self, shutting_down: bool) {
        let mut lifted_for_repair = None;
        for (&address, site) in &self.traps.breakpoints {
            match site.trap {
                Trap::Installed => debug_assert!(
                    !self.vfork_child_runs(),
                    "the trap at {address} is installed while a vfork child runs"
                ),
                Trap::Lifted(Lift::Vfork) => debug_assert!(
                    shutting_down || !self.vfork_windows.is_empty(),
                    "the trap at {address} is lifted with no vfork window open"
                ),
                Trap::Lifted(Lift::Repair) => {
                    let other = lifted_for_repair.replace(address);
                    debug_assert!(
                        other.is_none(),
                        "the traps at {address} and {other:?} are both lifted for repairs"
                    );
                }
            }
        }

        let repairing = self.repairing();
        for (&pid, thread) in &self.threads {
            debug_assert!(
                thread
                    .trap
                    .repairing()
                    .is_none_or(|_| repairing.is_some_and(|(only, _)| only == pid)),
                "threads {pid} and {repairing:?} both step over traps"
            );
            if let Some(address) = thread.trap.owed() {
                debug_assert!(
                    self.traps.breakpoints.contains_key(&address),
                    "thread {pid} stands at a trap at {address}, which has no site"
                );
            }
            if let Some(address) = thread.trap.repairing() {
                debug_assert!(
                    self.traps
                        .breakpoints
                        .get(&address)
                        .is_some_and(|site| site.trap == Trap::Lifted(Lift::Repair)),
                    "thread {pid} steps over the trap at {address}, which is not lifted for it"
                );
            }
        }
    }

    fn check_threads(&self, shutting_down: bool) {
        for (&pid, thread) in &self.threads {
            let id = debug_thread_id(pid);
            debug_assert!(
                !self.tracked.contains_key(&pid),
                "thread {id} is live and also tracked as {:?}",
                self.tracked.get(&pid)
            );
            debug_assert!(
                thread
                    .armed
                    .is_none_or(|armed| armed <= self.traps.watch.generation),
                "thread {id} is armed with watch plan {:?}, past the current plan {}",
                thread.armed,
                self.traps.watch.generation
            );
            if !shutting_down {
                debug_assert!(
                    !matches!(thread.state, NativeThreadState::StopRequested)
                        || self.run.barrier().is_some(),
                    "thread {id} was asked to stop with no stop in progress"
                );
            }
        }

        if !shutting_down && let Some(active) = self.run.execution() {
            for pid in &active.resume_threads {
                debug_assert!(
                    self.threads.contains_key(pid),
                    "execution {} resumes thread {}, which is gone",
                    active.id,
                    debug_thread_id(*pid)
                );
            }
        }

        if let Some(barrier) = self.run.barrier()
            && !shutting_down
        {
            debug_assert!(
                self.threads.contains_key(&barrier.triggering_thread()),
                "the stop in progress was triggered by thread {}, which is gone",
                debug_thread_id(barrier.triggering_thread())
            );
        }

        if !shutting_down {
            debug_assert!(
                !self.threads.is_empty(),
                "inferior {} has no threads",
                self.tgid
            );
        }
    }

    fn check_stop(&self) {
        let Some(stop) = self.run.stop() else {
            return;
        };

        for &pid in stop.presentations.keys() {
            debug_assert!(
                self.threads.contains_key(&pid),
                "stop {} presents thread {}, which is gone",
                stop.id,
                debug_thread_id(pid)
            );
        }

        if let Some(pid) = stop.selected_thread {
            debug_assert!(
                self.threads.contains_key(&pid),
                "stop {} selects thread {}, which is gone",
                stop.id,
                debug_thread_id(pid)
            );
        }
    }

    fn check_watches(&self) {
        let plan = &self.traps.watch.plan;

        for slot in plan.slots().iter().flatten() {
            for id in &slot.owners {
                debug_assert!(
                    self.traps.watch.watchpoints.contains_key(id),
                    "a debug-register slot is owned by watchpoint {id}, which is gone"
                );
            }
        }

        if self.run.barrier().is_some() {
            return;
        }

        for (&id, record) in &self.traps.watch.watchpoints {
            let planned = plan
                .slots()
                .iter()
                .flatten()
                .any(|slot| slot.owners.contains(&id));
            let set_aside = self.traps.stack_moves.sets_aside(record.task)
                || self
                    .traps
                    .interpreted_moves
                    .sets_aside(&record.watchpoint.scope);
            debug_assert_eq!(
                planned,
                record.watchpoint.enabled && !set_aside,
                "watchpoint {id} holds slots: {planned}, but enabled: {}, set aside \
                 while its stack moves: {set_aside}",
                record.watchpoint.enabled
            );
        }
    }
}
