use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::protocol::BreakpointId;
use crate::runtime_model::{Arming, ManagedArm};
use crate::{ManagedLocation, RuntimeId};

use super::Controller;
use crate::target::traits::LiveTraceOps;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ManagedBinding {
    Bound { line: Option<u32> },
    Unbound { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub(super) struct ManagedSites {
    sites: BTreeMap<(ManagedLocation, BreakpointId), u64>,

    bindings: BTreeMap<(RuntimeId, u64), ManagedBinding>,

    next: u64,

    stale: BTreeSet<RuntimeId>,

    pub(super) unarmed: BTreeMap<RuntimeId, Arc<str>>,
}

impl ManagedSites {
    pub(super) fn own(&mut self, location: &ManagedLocation, owner: BreakpointId) {
        let key = (location.clone(), owner);
        if self.sites.contains_key(&key) {
            return;
        }

        self.sites.insert(key, self.next);
        self.next = self.next.saturating_add(1);
        self.stale.insert(location.runtime);
    }

    pub(super) fn release(&mut self, location: &ManagedLocation, owner: BreakpointId) {
        if let Some(number) = self.sites.remove(&(location.clone(), owner)) {
            self.bindings.remove(&(location.runtime, number));
            self.stale.insert(location.runtime);
        }
    }

    pub(super) fn set_binding(
        &mut self,
        runtime: RuntimeId,
        number: u64,
        binding: ManagedBinding,
    ) -> bool {
        let key = (runtime, number);
        if self.bindings.get(&key) == Some(&binding) {
            return false;
        }
        self.bindings.insert(key, binding);
        true
    }

    pub(super) fn binding(&self, runtime: RuntimeId, number: u64) -> Option<&ManagedBinding> {
        self.bindings.get(&(runtime, number))
    }

    pub(super) fn site(
        &self,
        runtime: RuntimeId,
        number: u64,
    ) -> Option<(&ManagedLocation, BreakpointId)> {
        self.sites
            .iter()
            .find(|((location, _), site)| location.runtime == runtime && **site == number)
            .map(|((location, owner), _)| (location, *owner))
    }

    pub(super) fn number(&self, location: &ManagedLocation, owner: BreakpointId) -> Option<u64> {
        self.sites.get(&(location.clone(), owner)).copied()
    }

    pub(super) fn arms(
        &self,
        runtime: RuntimeId,
        breakpoints: &[crate::protocol::Breakpoint],
    ) -> Vec<ManagedArm> {
        self.sites
            .iter()
            .filter(|((location, _), _)| location.runtime == runtime)
            .map(|((location, owner), &number)| {
                let bp = breakpoints.iter().find(|bp| bp.id == *owner);
                ManagedArm {
                    number,
                    place: location.place.clone(),
                    condition: bp
                        .and_then(|bp| bp.condition.as_ref())
                        .map(|c| Arc::from(c.text())),
                    hit_condition: bp.and_then(|bp| bp.hit_condition).map(|hc| {
                        let comparison = match hc.comparison() {
                            crate::protocol::HitComparison::Equal => {
                                crate::runtime_model::ManagedHitComparison::Equal
                            }
                            crate::protocol::HitComparison::NotEqual => {
                                crate::runtime_model::ManagedHitComparison::NotEqual
                            }
                            crate::protocol::HitComparison::Less => {
                                crate::runtime_model::ManagedHitComparison::Less
                            }
                            crate::protocol::HitComparison::LessOrEqual => {
                                crate::runtime_model::ManagedHitComparison::LessOrEqual
                            }
                            crate::protocol::HitComparison::Greater => {
                                crate::runtime_model::ManagedHitComparison::Greater
                            }
                            crate::protocol::HitComparison::GreaterOrEqual => {
                                crate::runtime_model::ManagedHitComparison::GreaterOrEqual
                            }
                            crate::protocol::HitComparison::Multiple => {
                                crate::runtime_model::ManagedHitComparison::Multiple
                            }
                        };
                        crate::runtime_model::ManagedHitCondition {
                            comparison,
                            target: hc.count(),
                        }
                    }),
                    log_message: bp
                        .and_then(|bp| bp.log_message.as_ref())
                        .map(|m| Arc::from(m.raw_text())),
                    hit_count: bp.map_or(0, |bp| bp.hit_count),
                }
            })
            .collect()
    }

    pub(super) fn take_stale(&mut self) -> BTreeSet<RuntimeId> {
        std::mem::take(&mut self.stale)
    }

    pub(super) fn mark_stale(&mut self, runtime: RuntimeId) {
        self.stale.insert(runtime);
    }

    pub(super) fn is_stale(&self, runtime: RuntimeId) -> bool {
        self.stale.contains(&runtime)
    }

    pub(super) fn owns(&self, location: &ManagedLocation, owner: BreakpointId) -> bool {
        self.sites.contains_key(&(location.clone(), owner))
    }

    pub(super) fn owned(&self) -> impl Iterator<Item = (&ManagedLocation, BreakpointId)> {
        self.sites
            .keys()
            .map(|(location, owner)| (location, *owner))
    }
}

#[must_use]
pub(super) fn sync_runtime_arming<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> bool {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return false;
    };
    let mut changed = false;

    for runtime in inferior.traps.managed.take_stale() {
        let previous = arming_problem(ctrl, runtime);
        let _ = arm_runtime(ctrl, runtime);
        changed |= previous != arming_problem(ctrl, runtime);
    }
    changed
}
pub(super) fn arm_runtime<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
) -> Result<(), Arc<str>> {
    let result = prepare_runtime_arming(ctrl, runtime);
    if let Some(inferior) = ctrl.session.inferior_mut() {
        match &result {
            Ok(()) => {
                inferior.traps.managed.unarmed.remove(&runtime);
            }
            Err(reason) => {
                record!("runtime {runtime} is not armed: {reason}");
                inferior
                    .traps
                    .managed
                    .unarmed
                    .insert(runtime, Arc::clone(reason));
            }
        }
    }
    let _ = super::libraries::sync_loader_breakpoint(ctrl);

    result
}
fn arming_problem<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId) -> Option<Arc<str>> {
    ctrl.session
        .inferior()?
        .traps
        .managed
        .unarmed
        .get(&runtime)
        .cloned()
}
pub(super) fn with_arming_notification<P: LiveTraceOps, T>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    operation: impl FnOnce(&mut Controller<P>) -> T,
) -> T {
    let previous = arming_problem(ctrl, runtime);
    let result = operation(ctrl);
    if previous != arming_problem(ctrl, runtime) {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    result
}
fn prepare_runtime_arming<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
) -> Result<(), Arc<str>> {
    let inferior = ctrl
        .session
        .inferior()
        .ok_or_else(|| Arc::<str>::from("the process is gone"))?;
    let breakpoints = inferior
        .traps
        .managed
        .arms(runtime, &ctrl.traps.breakpoints);
    let step = inferior
        .steps
        .runtime_step
        .as_ref()
        .filter(|(stepping, _)| *stepping == runtime)
        .map(|(_, step)| step.clone());
    let assignment = inferior
        .steps
        .runtime_assignment
        .as_ref()
        .filter(|(assigning, _)| *assigning == runtime)
        .map(|(_, assignment)| assignment.clone());
    let eval = inferior
        .steps
        .runtime_eval
        .as_ref()
        .filter(|(evaluating, _)| *evaluating == runtime)
        .map(|(_, eval)| eval.clone());

    let Some(bound) =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
    else {
        return if breakpoints.is_empty() && step.is_none() && assignment.is_none() && eval.is_none()
        {
            Ok(())
        } else {
            Err("the runtime is no longer loaded".into())
        };
    };

    let arming = Arming {
        breakpoints: &breakpoints,
        step: step.as_ref(),
        assignment: assignment.as_ref(),
        eval: eval.as_ref(),
        exceptions: ctrl.runtimes.exception_stops.clone().into_runtime(),
    };

    if bound
        .model
        .native_inspector()
        .is_some_and(|inspector| inspector.inspector_hook().is_some())
    {
        return super::inspector::arming::arm_inspector(ctrl, bound.id, &arming);
    }
    if bound.model.agent().is_some() {
        return super::runtime_agents::arm_agent(ctrl, &bound, &arming);
    }

    Err("the runtime reports nothing of its own".into())
}
pub(super) fn rearm_reporting_runtimes<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };

    let reporting =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter(|runtime| {
                runtime
                    .model
                    .agent()
                    .is_some_and(|agent| !agent.internal_hooks().is_empty())
                    || runtime
                        .model
                        .native_inspector()
                        .is_some_and(|inspector| inspector.inspector_hook().is_some())
            })
            .map(|runtime| runtime.id)
            .collect::<Vec<_>>();
    if let Some(inferior) = ctrl.session.inferior_mut() {
        for runtime in reporting {
            inferior.traps.managed.mark_stale(runtime);
        }
    }

    if sync_runtime_arming(ctrl) {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
}
