mod movable;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::signals::Signal;
use crate::ThreadId as Pid;
use crate::target::errno::TargetErrno as Errno;

use crate::control::debug_registers;
use crate::debug_info::StorageClass;
use crate::debug_info::VariableRuntimeError;
use crate::protocol::{
    ConditionOwner, DebuggerEvent, FrameScopeEvidence, HitCondition, InvalidatedWatchpoint,
    StopReason, WatchAccess, WatchScope, Watchpoint, WatchpointHit, WatchpointId,
    WatchpointInvalidation, WatchpointOptions, WatchpointSpec,
};
use crate::runtime_model::InterpretedSlot;

use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES, FrameContext};
use crate::{
    AddressRange, Error, ImageAddress, InspectedValue, MemoryReadCompletion, Result, RuntimeId,
    StackFrameId, UnwindTermination, VariableValueSource, VirtualAddress,
};

use super::debug_registers::{DebugRegisterPlan, SlotAccess};
use super::frames::{StackRoot, frame_lookup_address};
use super::memory::read_logical_memory;
use super::runtimes::BoundRuntime;
use super::{
    Controller, Inferior, NativeThreadState, TargetError, WatchRecord, backend_error, debug_pid,
    debug_thread_id, validate_image_current,
};
use crate::target::traits::{ControlOps, LiveTraceOps, TargetRead, is_vanished_tracee};

pub(super) use movable::{
    InterpretedMoves, StackMoves, TaskWatch, follow_interpreted, follow_stacks, note_movable_watch,
    sync_movers,
};

type Observation = (Option<Arc<[u8]>>, Option<Arc<str>>);

pub(super) fn bound_runtime<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    runtime: RuntimeId,
) -> Option<BoundRuntime> {
    crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .into_iter()
        .find(|bound| bound.id == runtime)
}

pub(super) fn coverage_from_chunks(
    chunks: &[debug_registers::Chunk],
) -> Arc<[AddressRange<VirtualAddress>]> {
    chunks
        .iter()
        .map(|chunk| AddressRange {
            start: VirtualAddress::new(chunk.address),
            end: VirtualAddress::new(chunk.end()),
        })
        .collect::<Vec<_>>()
        .into()
}

pub(super) fn plan_watchpoint_rearm(
    plan: &DebugRegisterPlan,
    id: WatchpointId,
    address: VirtualAddress,
    byte_size: u64,
    access: WatchAccess,
    enabled: bool,
) -> Option<(Option<DebugRegisterPlan>, Vec<debug_registers::Chunk>)> {
    let chunks = debug_registers::split_range(address.get(), byte_size).ok()?;
    if !enabled {
        return Some((None, chunks));
    }
    let next = plan
        .with_watchpoint(id, &chunks, slot_access(access))
        .ok()?;
    Some((Some(next), chunks))
}

pub(super) fn apply_relocation(
    record: &mut WatchRecord,
    address: VirtualAddress,
    chunks: &[debug_registers::Chunk],
    code: Option<VirtualAddress>,
) -> bool {
    let moved = address != record.watchpoint.address;
    record.watchpoint.address = address;
    record.watchpoint.coverage = coverage_from_chunks(chunks);
    if let Some(code) = code {
        record.code = Some(code);
    }
    moved
}

pub(super) fn invalidate_matching<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    reason: WatchpointInvalidation,
    predicate: impl Fn(WatchpointId, &WatchRecord) -> bool,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let invalidated = inferior
        .traps
        .watch
        .watchpoints
        .iter()
        .filter(|(id, record)| predicate(**id, record))
        .map(|(_, record)| InvalidatedWatchpoint {
            watchpoint: record.watchpoint.clone(),
            reason,
        })
        .collect::<Vec<_>>();
    remove_invalidated_watchpoints(ctrl, invalidated)
}

pub(super) fn invalidate_entries<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    entries: &[(WatchpointId, WatchpointInvalidation)],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let invalidated = entries
        .iter()
        .filter_map(|(id, reason)| {
            inferior
                .traps
                .watch
                .watchpoints
                .get(id)
                .map(|record| InvalidatedWatchpoint {
                    watchpoint: record.watchpoint.clone(),
                    reason: *reason,
                })
        })
        .collect::<Vec<_>>();
    remove_invalidated_watchpoints(ctrl, invalidated)
}

pub(super) fn refresh_baselines_for<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    ids: impl IntoIterator<Item = WatchpointId>,
) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };
    let observed = ids
        .into_iter()
        .filter_map(|id| {
            inferior
                .traps
                .watch
                .watchpoints
                .get(&id)
                .map(|record| (id, record))
        })
        .map(|(id, record)| observe_record(ctrl, record).map(|observed| (id, observed)))
        .collect::<Result<Vec<_>>>()?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for (id, (bytes, value)) in observed {
        if let Some(record) = inferior.traps.watch.watchpoints.get_mut(&id) {
            record.observed = bytes;
            record.value = value;
        }
    }
    Ok(())
}

fn split_watch_range(
    inferior: &Inferior,
    address: VirtualAddress,
    byte_size: u64,
) -> Result<Vec<debug_registers::Chunk>> {
    debug_registers::split_range(address.get(), byte_size).map_err(|error| {
        watch_range_error(
            address,
            byte_size,
            error,
            inferior.traps.watch.plan.free_slots(),
        )
    })
}

pub fn add_watchpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    spec: WatchpointSpec,
    access: WatchAccess,
    options: WatchpointOptions,
) -> Result<Watchpoint> {
    let slot_access = match access {
        WatchAccess::Change | WatchAccess::Write => SlotAccess::Write,
        WatchAccess::ReadWrite => SlotAccess::ReadWrite,
        WatchAccess::Read => return Err(Error::UnsupportedWatchAccess(access)),
    };

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if !super::internal_stops::sites_live(ctrl) {
        return Err(Error::NotStopped);
    }

    validate_image_current(inferior)?;
    let (expression, address, byte_size, type_info, scope, frame, code) = match spec {
        WatchpointSpec::Target(target) => {
            let target = *target;

            if inferior.run.stop().map(|stop| stop.id) != Some(target.stop_id) {
                return Err(Error::StaleStop);
            }

            (
                Some(target.expression),
                target.address,
                target.byte_size,
                target.type_info,
                target.scope,
                target.frame,
                target.code,
            )
        }
        WatchpointSpec::Location { address, byte_size } => (
            None,
            address,
            byte_size,
            None,
            WatchScope::Location,
            None,
            None,
        ),
    };

    let task = movable::task_watch(ctrl, inferior, &scope, address)?;
    if inferior.traps.interpreted_moves.sets_aside(&scope) {
        return Err(Error::WatchTargetUnsupported(
            "the runtime is collecting on the frame's thread, which moves its objects; \
             watch the variable once the collection finishes"
                .into(),
        ));
    }
    let chunks = split_watch_range(inferior, address, byte_size)?;
    let id = WatchpointId::new(ctrl.traps.next_watchpoint_id);
    let next_id = ctrl
        .traps
        .next_watchpoint_id
        .checked_add(1)
        .ok_or_else(|| backend_error(TargetError::WatchpointIdExhausted))?;
    let plan = (options.enabled && !inferior.traps.stack_moves.sets_aside(task))
        .then(|| planned_with(&inferior.traps.watch.plan, id, &chunks, slot_access))
        .transpose()?;

    let (observed, value) = observe(ctrl, &scope, address, byte_size)?;

    if let Some(plan) = plan {
        arm_all_threads(ctrl, plan)?;
    }

    let watchpoint = Watchpoint {
        id,
        access,
        expression,
        address,
        byte_size,
        type_info,
        scope,
        coverage: coverage_from_chunks(&chunks),
        hit_condition: options.hit_condition,
        condition: options.condition,
        hit_count: 0,
        enabled: options.enabled,
    };

    ctrl.session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .traps
        .watch
        .watchpoints
        .insert(
            id,
            WatchRecord {
                watchpoint: watchpoint.clone(),
                frame,
                observed,
                value,
                code,
                task,
            },
        );
    ctrl.traps.next_watchpoint_id = next_id;
    publish_watchpoints_changed(ctrl);

    if let Err(error) = sync_movers(ctrl) {
        let _ = remove_watchpoint(ctrl, id);
        return Err(error);
    }

    Ok(watchpoint)
}
pub fn set_watchpoint_hit_condition<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: WatchpointId,
    hit_condition: Option<HitCondition>,
) -> Result<Watchpoint> {
    edit_watchpoint(ctrl, id, |watchpoint| {
        watchpoint.hit_condition = hit_condition;
    })
}
pub fn set_watchpoint_condition<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: WatchpointId,
    condition: Option<crate::Condition>,
) -> Result<Watchpoint> {
    edit_watchpoint(ctrl, id, |watchpoint| watchpoint.condition = condition)
}
fn edit_watchpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: WatchpointId,
    edit: impl FnOnce(&mut Watchpoint),
) -> Result<Watchpoint> {
    let record = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.watch.watchpoints.get_mut(&id))
        .ok_or(Error::WatchpointNotFound(id.get()))?;
    edit(&mut record.watchpoint);
    let watchpoint = record.watchpoint.clone();
    publish_watchpoints_changed(ctrl);

    Ok(watchpoint)
}
pub fn stopping_watch_hits<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    owners: BTreeSet<WatchpointId>,
) -> Result<BTreeMap<WatchpointId, u64>> {
    let reason = StopReason::Watchpoint {
        hits: Arc::from([]),
    };

    let mut stopping = BTreeMap::new();

    for id in reportable_watch_hits(ctrl, owners)? {
        let Some(watchpoint) = ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.traps.watch.watchpoints.get_mut(&id))
            .map(|record| &mut record.watchpoint)
        else {
            continue;
        };

        debug_assert!(
            watchpoint.enabled,
            "a hit is reported for watchpoint {id}, which is disabled"
        );
        watchpoint.hit_count = watchpoint.hit_count.saturating_add(1);
        let hit_count = watchpoint.hit_count;
        let condition = watchpoint
            .hit_condition
            .is_none_or(|condition| condition.is_met(hit_count))
            .then(|| watchpoint.condition.clone());
        let stops = match condition {
            None => false,
            Some(None) => true,
            Some(Some(condition)) => super::breakpoints::judge_condition(
                ctrl,
                pid,
                &condition,
                &reason,
                ConditionOwner::Watchpoint(id),
            )
            .unwrap_or(true),
        };

        if stops {
            stopping.insert(id, hit_count);
        } else {
            observe_declined_hit(ctrl, id)?;
        }
    }

    Ok(stopping)
}
fn observe_declined_hit<P: LiveTraceOps>(ctrl: &mut Controller<P>, id: WatchpointId) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    let Some(record) = inferior.traps.watch.watchpoints.get(&id) else {
        return Ok(());
    };

    if inferior
        .threads
        .values()
        .any(|thread| thread.watch_hits.contains_key(&id))
    {
        return Ok(());
    }

    let (observed, value) = observe_record(ctrl, record)?;

    if let Some(record) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.watch.watchpoints.get_mut(&id))
    {
        record.observed = observed;
        record.value = value;
    }

    Ok(())
}
pub fn set_watchpoint_enabled<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: WatchpointId,
    enabled: bool,
) -> Result<Watchpoint> {
    let inferior = ctrl
        .session
        .inferior()
        .ok_or(Error::WatchpointNotFound(id.get()))?;
    let record = inferior
        .traps
        .watch
        .watchpoints
        .get(&id)
        .ok_or(Error::WatchpointNotFound(id.get()))?;
    if record.watchpoint.enabled == enabled {
        return Ok(record.watchpoint.clone());
    }

    if !super::internal_stops::sites_live(ctrl) {
        return Err(Error::NotStopped);
    }

    let watchpoint = &record.watchpoint;
    let (plan, observed) = if enabled {
        let slot_access = slot_access(watchpoint.access);
        let chunks = split_watch_range(inferior, watchpoint.address, watchpoint.byte_size)?;
        let plan = if inferior.traps.watch_set_aside(record) {
            None
        } else {
            Some(planned_with(
                &inferior.traps.watch.plan,
                id,
                &chunks,
                slot_access,
            )?)
        };

        let observed = observe_record(ctrl, record)?;
        (plan, Some(observed))
    } else {
        (Some(inferior.traps.watch.plan.without_watchpoint(id)), None)
    };

    if let Some(plan) = plan {
        arm_all_threads(ctrl, plan)?;
    }

    let record = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.watch.watchpoints.get_mut(&id))
        .ok_or_else(|| Error::internal("armed watchpoint is recorded"))?;
    record.watchpoint.enabled = enabled;
    if let Some((observed, value)) = observed {
        record.observed = observed;
        record.value = value;
    }

    let watchpoint = record.watchpoint.clone();
    publish_watchpoints_changed(ctrl);
    Ok(watchpoint)
}
pub fn remove_watchpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: WatchpointId,
) -> Result<Watchpoint> {
    let inferior = ctrl
        .session
        .inferior()
        .filter(|inferior| inferior.traps.watch.watchpoints.contains_key(&id))
        .ok_or(Error::WatchpointNotFound(id.get()))?;
    let plan = inferior.traps.watch.plan.without_watchpoint(id);
    arm_all_threads(ctrl, plan)?;
    let record = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.watch.watchpoints.remove(&id))
        .ok_or_else(|| Error::internal("removed watchpoint was recorded"))?;
    publish_watchpoints_changed(ctrl);
    sync_movers(ctrl)?;
    Ok(record.watchpoint)
}
pub fn remove_all_watchpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<Arc<[Watchpoint]>> {
    if ctrl
        .session
        .inferior()
        .is_none_or(|inferior| inferior.traps.watch.watchpoints.is_empty())
    {
        return Ok(Arc::from([]));
    }

    arm_all_threads(ctrl, DebugRegisterPlan::default())?;
    let removed = std::mem::take(
        &mut ctrl
            .session
            .inferior_mut()
            .ok_or(Error::NotRunning)?
            .traps
            .watch
            .watchpoints,
    );
    publish_watchpoints_changed(ctrl);
    sync_movers(ctrl)?;

    Ok(removed
        .into_values()
        .map(|record| record.watchpoint)
        .collect::<Vec<_>>()
        .into())
}
pub fn publish_watchpoints_changed<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::WatchpointsChanged {
        revision: ctrl.revision,
    });
}
pub fn arm_all_threads<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    plan: DebugRegisterPlan,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let previous = inferior.traps.watch.plan.clone();
    let generation = inferior.traps.watch.generation;
    let threads = inferior
        .threads
        .iter()
        .filter_map(|(&pid, thread)| {
            (matches!(thread.state, NativeThreadState::Stopped) && thread.armed == Some(generation))
                .then_some(pid)
        })
        .collect::<Vec<_>>();
    let mut programmed = Vec::with_capacity(threads.len());

    for pid in threads {
        match program_debug_registers(&ctrl.ptrace, pid, &plan) {
            Ok(()) => programmed.push(pid),
            Err(ArmFailure::ThreadGone) => {}
            Err(failure) => {
                let cause = arm_error(pid, &failure);

                for &armed in std::iter::once(&pid).chain(programmed.iter().rev()) {
                    match program_debug_registers(&ctrl.ptrace, armed, &previous) {
                        Ok(()) | Err(ArmFailure::ThreadGone) => {}
                        Err(recovery) => {
                            let _ = ctrl.ptrace.kill(inferior.tgid, Signal::SIGKILL);
                            return Err(backend_error(TargetError::WatchpointArmRecovery {
                                cause: cause.to_string(),
                                recovery: arm_error(armed, &recovery).to_string(),
                            }));
                        }
                    }
                }

                return Err(cause);
            }
        }
    }

    inferior.traps.watch.generation += 1;
    inferior.traps.watch.plan = plan;
    let generation = inferior.traps.watch.generation;

    for pid in programmed {
        inferior.thread_mut(pid)?.armed = Some(generation);
    }

    Ok(())
}
pub fn sync_debug_registers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let generation = inferior.traps.watch.generation;
    let stale = inferior
        .threads
        .iter()
        .filter(|(_, thread)| {
            matches!(thread.state, NativeThreadState::Stopped) && thread.armed != Some(generation)
        })
        .map(|(&pid, _)| pid)
        .collect::<Vec<_>>();

    for pid in stale {
        match program_debug_registers(&ctrl.ptrace, pid, &inferior.traps.watch.plan) {
            Ok(()) => {
                inferior.thread_mut(pid)?.armed = Some(generation);
            }
            Err(ArmFailure::ThreadGone) => {}
            Err(failure) => return Err(arm_error(pid, &failure)),
        }
    }

    Ok(())
}
pub fn arm_new_thread<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Option<Error> {
    let inferior = ctrl.session.inferior_mut()?;
    let generation = inferior.traps.watch.generation;

    let result = if inferior.traps.watch.plan.is_empty() {
        Ok(())
    } else {
        program_debug_registers(&ctrl.ptrace, pid, &inferior.traps.watch.plan)
    };

    match result {
        Ok(()) => {
            inferior.threads.get_mut(&pid)?.armed = Some(generation);
            None
        }
        Err(ArmFailure::ThreadGone) => None,
        Err(failure) => Some(arm_error(pid, &failure)),
    }
}
pub fn clear_attached_debug_registers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    debug_assert!(
        inferior.traps.watch.plan.is_empty(),
        "an attached process starts with {} debug-register slots planned",
        inferior.traps.watch.plan.slots().iter().flatten().count()
    );

    let generation = inferior.traps.watch.generation;
    let empty = DebugRegisterPlan::default();

    for (&pid, thread) in &mut inferior.threads {
        match program_debug_registers(&ctrl.ptrace, pid, &empty) {
            Ok(()) => thread.armed = Some(generation),
            Err(ArmFailure::ThreadGone) => {}
            Err(failure) => return Err(arm_error(pid, &failure)),
        }
    }

    Ok(())
}
pub fn disarm_for_detach<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let empty = DebugRegisterPlan::default();
    let mut first_error = None;

    for (&pid, thread) in &inferior.threads {
        if thread.armed.is_none() && inferior.traps.watch.plan.is_empty() {
            continue;
        }

        match program_debug_registers(&ctrl.ptrace, pid, &empty) {
            Ok(()) | Err(ArmFailure::ThreadGone) => {}
            Err(failure) => {
                first_error.get_or_insert_with(|| arm_error(pid, &failure));
            }
        }
    }

    first_error.map_or(Ok(()), Err)
}
pub fn refresh_watch_baselines<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(ids) = ctrl.session.inferior().map(|inferior| {
        inferior
            .traps
            .watch
            .watchpoints
            .keys()
            .copied()
            .collect::<Vec<_>>()
    }) else {
        return Ok(());
    };
    refresh_baselines_for(ctrl, ids)
}
pub fn evaluate_watchpoints<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    if inferior.traps.watch.watchpoints.is_empty()
        && inferior
            .threads
            .values()
            .all(|thread| thread.watch_hits.is_empty())
    {
        return Ok(());
    }

    let _span = crate::span!("stop watchpoints");
    let mut invalid = BTreeMap::new();

    for (&id, record) in &inferior.traps.watch.watchpoints {
        if let Some(reason) = watch_invalidation(ctrl, inferior, record)? {
            invalid.insert(id, reason);
        }
    }

    let hit = inferior
        .threads
        .values()
        .flat_map(|thread| thread.watch_hits.keys().copied())
        .filter(|id| !invalid.contains_key(id))
        .collect::<BTreeSet<_>>();
    let current = hit
        .iter()
        .filter_map(|id| {
            inferior
                .traps
                .watch
                .watchpoints
                .get(id)
                .map(|record| (*id, record))
        })
        .map(|(id, record)| observe_record(ctrl, record).map(|observed| (id, observed)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let invalidated = invalid
        .iter()
        .map(|(id, reason)| {
            let record = inferior
                .traps
                .watch
                .watchpoints
                .get(id)
                .ok_or_else(|| Error::internal("an invalidated watchpoint is recorded"))?;
            Ok(InvalidatedWatchpoint {
                watchpoint: record.watchpoint.clone(),
                reason: *reason,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    for (&pid, thread) in &mut inferior.threads {
        let owners = std::mem::take(&mut thread.watch_hits);
        if owners.is_empty() {
            continue;
        }

        let hits = owners
            .iter()
            .filter_map(|(id, &hit_count)| {
                let record = inferior.traps.watch.watchpoints.get(id)?;
                current.get(id).map(|(bytes, value)| WatchpointHit {
                    watchpoint: *id,
                    thread: debug_thread_id(pid),
                    hit_count,
                    previous: record.observed.clone(),
                    current: bytes.clone(),
                    previous_value: record.value.clone(),
                    current_value: value.clone(),
                })
            })
            .collect::<Vec<_>>();
        let reason = if hits.is_empty() {
            StopReason::WatchpointInvalidated {
                invalidated: invalidated
                    .iter()
                    .filter(|entry| owners.contains_key(&entry.watchpoint.id))
                    .cloned()
                    .collect::<Vec<_>>()
                    .into(),
            }
        } else {
            StopReason::Watchpoint { hits: hits.into() }
        };

        if let Some(barrier) = inferior.run.barrier_mut() {
            barrier.restate_watchpoint(pid, &reason);
        }

        thread.reason = Some(reason);
    }

    for (id, (bytes, value)) in current {
        if let Some(record) = inferior.traps.watch.watchpoints.get_mut(&id) {
            record.observed = bytes;
            record.value = value;
        }
    }

    remove_invalidated_watchpoints(ctrl, invalidated)
}
pub fn remove_invalidated_watchpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    invalidated: Vec<InvalidatedWatchpoint>,
) -> Result<()> {
    if invalidated.is_empty() {
        return Ok(());
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let plan = invalidated
        .iter()
        .fold(inferior.traps.watch.plan.clone(), |plan, entry| {
            plan.without_watchpoint(entry.watchpoint.id)
        });
    arm_all_threads(ctrl, plan)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    for entry in &invalidated {
        inferior
            .traps
            .watch
            .watchpoints
            .remove(&entry.watchpoint.id);
    }

    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::WatchpointsInvalidated {
        revision: ctrl.revision,
        invalidated: invalidated.into(),
    });
    publish_watchpoints_changed(ctrl);
    sync_movers(ctrl)
}
pub fn discard_watchpoints<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    let had_watchpoints = !inferior.traps.watch.watchpoints.is_empty();
    inferior.traps.watch.watchpoints.clear();
    inferior.traps.watch.plan = DebugRegisterPlan::default();
    inferior.traps.watch.generation += 1;

    if had_watchpoints {
        publish_watchpoints_changed(ctrl);
    }
}

pub fn observe_record<P: TargetRead>(
    ctrl: &Controller<P>,
    record: &WatchRecord,
) -> Result<Observation> {
    let watchpoint = &record.watchpoint;
    observe(
        ctrl,
        &watchpoint.scope,
        watchpoint.address,
        watchpoint.byte_size,
    )
}
pub(super) fn observe<P: TargetRead>(
    ctrl: &Controller<P>,
    scope: &WatchScope,
    address: VirtualAddress,
    byte_size: u64,
) -> Result<Observation> {
    let bytes = read_watched_bytes(ctrl, address, byte_size)?;
    let WatchScope::Interpreted { runtime, .. } = scope else {
        return Ok((bytes, None));
    };
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(bound) = bound_runtime(ctrl, inferior, *runtime) else {
        return Ok((bytes, None));
    };
    let Some(word) = bytes
        .as_deref()
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
    else {
        return Ok((bytes, None));
    };

    let object = match bound
        .model
        .interpreted_runtime()
        .ok_or_else(|| Arc::<str>::from("the runtime interprets no frames"))
        .and_then(|interp| interp.interpreted_watched(word))
    {
        Ok(object) => object,
        Err(reason) => return Ok((bytes, Some(reason))),
    };
    let value = object.map_or_else(
        || "unbound".into(),
        |object| {
            let mut budget =
                crate::inspection::InspectionBudget::new(crate::InspectionLimits::default());
            let slot = crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                inferior.memory_thread(),
                |stop| {
                    bound.model.interpreted_runtime().map_or_else(
                        || {
                            crate::runtime_model::InterpretedSlot::Unreadable(
                                "the runtime interprets no objects".into(),
                            )
                        },
                        |interp| interp.interpreted_value(stop, object, &mut budget),
                    )
                },
            );

            match slot {
                InterpretedSlot::Value(value) => value.summary,
                InterpretedSlot::Unbound => "unbound".into(),
                InterpretedSlot::Unreadable(reason) => format!("unreadable: {reason}").into(),
                InterpretedSlot::Number(_) | InterpretedSlot::Limit(_) => {
                    "not read within the inspection's limits".into()
                }
            }
        },
    );
    let object = object.map_or(0, crate::runtime_model::InterpretedHandle::get);

    Ok((Some(Arc::from(object.to_le_bytes())), Some(value)))
}
fn read_watched_bytes<P: TargetRead>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
    byte_size: u64,
) -> Result<Option<Arc<[u8]>>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let size = usize::try_from(byte_size).map_err(|_| Error::AddressOverflow)?;
    let stopped = inferior
        .threads
        .iter()
        .filter(|(_, thread)| matches!(thread.state, NativeThreadState::Stopped));

    for (&pid, _) in stopped {
        match read_logical_memory(
            &ctrl.ptrace,
            pid,
            &inferior.traps.breakpoints,
            address,
            size,
        ) {
            Ok(read) => {
                return Ok(matches!(read.completion, MemoryReadCompletion::Complete)
                    .then(|| read.bytes.into()));
            }
            Err(error) if is_vanished_tracee(&error) => {}
            Err(error) => return Err(error),
        }
    }

    Ok(None)
}
pub fn unchanged_watchpoints<P: TargetRead>(
    ctrl: &Controller<P>,
    owners: impl IntoIterator<Item = WatchpointId>,
) -> Result<BTreeSet<WatchpointId>> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(BTreeSet::new());
    };

    let mut unchanged = BTreeSet::new();

    for id in owners {
        let Some(record) = inferior.traps.watch.watchpoints.get(&id) else {
            continue;
        };

        if record.watchpoint.access == WatchAccess::Change
            && observe_record(ctrl, record)?.0 == record.observed
            && !matches!(
                interpreted_watch_live(ctrl, inferior, record, true)?,
                Some(false)
            )
        {
            unchanged.insert(id);
        }
    }

    Ok(unchanged)
}
pub fn reportable_watch_hits<P: TargetRead>(
    ctrl: &Controller<P>,
    mut owners: BTreeSet<WatchpointId>,
) -> Result<BTreeSet<WatchpointId>> {
    let unchanged = unchanged_watchpoints(ctrl, owners.iter().copied())?;
    owners.retain(|id| !unchanged.contains(id));
    Ok(owners)
}
fn watch_invalidation<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    record: &WatchRecord,
) -> Result<Option<WatchpointInvalidation>> {
    Ok(match &record.watchpoint.scope {
        WatchScope::Location => None,
        WatchScope::Static { module } => (!ctrl.modules.loaded.contains_key(module))
            .then_some(WatchpointInvalidation::ModuleUnloaded),
        WatchScope::ThreadLocal { thread } => (!debug_pid(*thread)
            .is_ok_and(|pid| inferior.threads.contains_key(&pid)))
        .then_some(WatchpointInvalidation::OwnerThreadExited),
        WatchScope::Frame { thread, activation } => {
            let pid = debug_pid(*thread)?;
            if inferior.threads.contains_key(&pid) {
                let evidence = record.frame.as_ref().ok_or_else(|| {
                    Error::internal("frame-scoped watchpoints carry scope evidence")
                })?;
                (!frame_scope_is_live(ctrl, inferior, pid, *activation, evidence)?)
                    .then_some(WatchpointInvalidation::ScopeExited)
            } else {
                Some(WatchpointInvalidation::OwnerThreadExited)
            }
        }
        WatchScope::Task { task, activation } => {
            let evidence = record
                .frame
                .as_ref()
                .ok_or_else(|| Error::internal("frame-scoped watchpoints carry scope evidence"))?;
            movable::task_watch_invalidation(ctrl, inferior, record, *task, *activation, evidence)?
        }
        WatchScope::Interpreted { thread, .. } => {
            if debug_pid(*thread).is_ok_and(|pid| inferior.threads.contains_key(&pid)) {
                let hit = debug_pid(*thread)
                    .ok()
                    .and_then(|pid| inferior.threads.get(&pid))
                    .is_some_and(|owner| owner.watch_hits.contains_key(&record.watchpoint.id));
                matches!(
                    interpreted_watch_live(ctrl, inferior, record, hit)?,
                    Some(false)
                )
                .then_some(WatchpointInvalidation::ScopeExited)
            } else {
                Some(WatchpointInvalidation::OwnerThreadExited)
            }
        }
    })
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub fn interpreted_watch_live<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    record: &WatchRecord,
    hit: bool,
) -> Result<Option<bool>> {
    let WatchScope::Interpreted {
        thread,
        runtime,
        frame,
    } = record.watchpoint.scope
    else {
        return Ok(None);
    };
    let code = record
        .code
        .ok_or_else(|| Error::internal("an interpreted watch carries its frame's code"))?;
    let Ok(pid) = debug_pid(thread) else {
        return Ok(Some(false));
    };
    let Some(bound) = bound_runtime(ctrl, inferior, runtime) else {
        return Ok(Some(false));
    };
    let reader = if inferior.threads.contains_key(&pid) {
        pid
    } else {
        inferior.memory_thread()
    };
    if reader == pid && movable::stack_frame_left(ctrl, inferior, &bound, (pid, hit), frame)? {
        return Ok(Some(false));
    }

    match crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        reader,
        |stop| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| Arc::<str>::from("the runtime interprets no frames"))?
                .interpreted_frame_runs(stop, thread, frame, code, record.watchpoint.address)
        },
    ) {
        Ok(runs) => Ok(Some(runs)),
        Err(reason) => {
            record!(
                "watchpoint {} keeps its frame unread: {reason}",
                record.watchpoint.id
            );
            Ok(None)
        }
    }
}
fn frame_scope_is_live<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    pid: Pid,
    activation: VirtualAddress,
    evidence: &FrameScopeEvidence,
) -> Result<bool> {
    let Some(module) = ctrl
        .modules
        .loaded
        .get(&evidence.module)
        .filter(|module| module.loaded.image == evidence.image)
    else {
        return Ok(false);
    };

    let native = ctrl.ptrace.registers(pid)?;
    let view = ctrl.target_view();
    let process = ctrl.process_view(inferior);
    let runtimes = crate::inspect::runtimes::runtimes(&view, &process);
    let mut provider = crate::inspect::frames::caller_provider(
        &view,
        &process,
        &runtimes,
        pid,
        native.register_file(),
        true,
    );

    let mut context = FrameContext {
        instruction: native.program_counter(),
        cfa: None,
        signal_frame: false,
    };

    let view = crate::inspect::frames::stack_view(&ctrl.target_view(), pid);
    let activation = view.activation(activation);
    let unproven = !activation.has_returned(view.position(native.stack_pointer()));

    for level in 0..DEFAULT_MAX_FRAMES {
        let caller = match provider.caller(&context) {
            CallerResult::Caller(caller) => caller,
            CallerResult::Finished(UnwindTermination::Complete) => return Ok(false),
            CallerResult::Finished(_) => return Ok(unproven),
        };

        let frame = caller.cfa.map(|cfa| view.activation(cfa));
        if frame == Some(activation) {
            let level =
                u32::try_from(level).map_err(|_| Error::internal("frame limit fits u32"))?;
            let Some(image_address) = frame_lookup_address(level, &context)
                .and_then(|address| module.loaded.image_address(address).ok())
                .filter(|address| module.image.contains_address(*address))
            else {
                return Ok(false);
            };

            let location = module.image.locate(image_address);
            return Ok(location.physical_instance == Some(evidence.function)
                && evidence
                    .ranges
                    .iter()
                    .any(|range| range.contains(image_address)));
        }

        if frame.is_some_and(|frame| activation.is_callee_of(frame)) {
            return Ok(false);
        }

        context = caller;
    }

    Ok(unproven)
}
pub fn root_watch_scope<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    pid: Pid,
    frame: StackFrameId,
    module: crate::ModuleId,
    storage: crate::debug_info::ObjectStorage,
    local: Option<ImageAddress>,
) -> Result<(WatchScope, Option<FrameScopeEvidence>)> {
    match storage.class {
        StorageClass::Static => Ok((WatchScope::Static { module }, None)),
        StorageClass::ThreadLocal => Ok((
            WatchScope::ThreadLocal {
                thread: debug_thread_id(pid),
            },
            None,
        )),
        StorageClass::Indirect => Ok((WatchScope::Location, None)),
        StorageClass::NotMemory | StorageClass::Frame { stable: false, .. } => Err(
            Error::WatchTargetUnsupported("the object's location changes within its scope".into()),
        ),
        StorageClass::Frame { moving_stack, .. } => {
            let Some(address) = local else {
                return Err(Error::WatchTargetUnsupported(
                    "a frame-relative global has no owning activation".into(),
                ));
            };

            let image = &ctrl
                .modules
                .loaded
                .get(&module)
                .ok_or(Error::ModuleNotLoaded(module))?
                .image;
            let activation = crate::inspect::frames::resolve_frame(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &StackRoot::of_thread(pid),
                frame,
            )?
            .cfa
            .map_err(|error| {
                let reason: Arc<str> = match error {
                    VariableRuntimeError::Unavailable(reason) => reason.to_string().into(),
                    VariableRuntimeError::Malformed(reason)
                    | VariableRuntimeError::Fatal(reason) => reason,
                };

                Error::WatchTargetUnsupported(
                    format!("the declaring activation is unavailable: {reason}").into(),
                )
            })?;
            let function = image.locate(address).physical_instance.ok_or_else(|| {
                Error::WatchTargetUnsupported(
                    "no function describes the declaring activation".into(),
                )
            })?;
            let evidence = FrameScopeEvidence {
                module,
                image: image.id(),
                function,
                ranges: storage.ranges,
            };

            if !moving_stack {
                let scope = WatchScope::Frame {
                    thread: debug_thread_id(pid),
                    activation,
                };

                return Ok((scope, Some(evidence)));
            }

            let (task, below_top) = crate::inspect::frames::stack_view(&ctrl.target_view(), pid)
                .activation(activation)
                .on_task_stack()
                .ok_or_else(|| {
                    Error::WatchTargetUnsupported(
                        "the language runtime may move this stack, and does not say whose it is"
                            .into(),
                    )
                })?;

            Ok((
                WatchScope::Task {
                    task,
                    activation: below_top,
                },
                Some(evidence),
            ))
        }
    }
}

pub fn watchable_storage(value: &InspectedValue) -> Result<(VirtualAddress, u64)> {
    let source = match &value.state {
        crate::VariableState::Available { source, .. }
        | crate::VariableState::Invalid { source, .. } => source,
        crate::VariableState::Unavailable(reason) => {
            return Err(Error::WatchTargetUnavailable(reason.to_string().into()));
        }
        crate::VariableState::Malformed(reason) => {
            return Err(Error::WatchTargetUnavailable(Arc::clone(
                &reason.description,
            )));
        }
    };

    let address = match source {
        VariableValueSource::Memory(address) => *address,
        VariableValueSource::Register(register) => {
            return Err(Error::WatchTargetNotInMemory(
                format!("the value is held in register {}", register.name).into(),
            ));
        }
        VariableValueSource::Constant => {
            return Err(Error::WatchTargetNotInMemory(
                "the value is a debug-information constant".into(),
            ));
        }
        VariableValueSource::Computed => {
            return Err(Error::WatchTargetNotInMemory(
                "the value is computed, such as a bit-field or an optimized expression".into(),
            ));
        }
        VariableValueSource::ImplicitPointer => {
            return Err(Error::WatchTargetNotInMemory(
                "optimization eliminated the pointer's address".into(),
            ));
        }
        VariableValueSource::Composite => {
            return Err(Error::WatchTargetNotInMemory(
                "the value is split across several places".into(),
            ));
        }
    };

    let byte_size = value
        .type_info
        .as_ref()
        .and_then(|info| info.byte_size)
        .filter(|size| *size > 0)
        .ok_or_else(|| Error::WatchTargetUnsupported("the value's size is unknown".into()))?;

    Ok((address, byte_size))
}

fn planned_with(
    plan: &DebugRegisterPlan,
    id: WatchpointId,
    chunks: &[debug_registers::Chunk],
    access: SlotAccess,
) -> Result<DebugRegisterPlan> {
    plan.with_watchpoint(id, chunks, access)
        .map_err(|error| Error::WatchpointCapacity {
            required: error.required as u64,
            available: error.available as u64,
        })
}

fn watch_range_error(
    address: VirtualAddress,
    byte_size: u64,
    error: debug_registers::RangeError,
    available: usize,
) -> Error {
    let reason = match error {
        debug_registers::RangeError::Empty => "a watchpoint must cover at least one byte",
        debug_registers::RangeError::Overflow => "the range wraps the address space",
        debug_registers::RangeError::OutsideUserSpace => {
            "the range reaches memory the kernel does not let user debuggers watch"
        }
        debug_registers::RangeError::TooLarge { required } => {
            return Error::WatchpointCapacity {
                required,
                available: available as u64,
            };
        }
    };

    Error::InvalidWatchRange {
        address,
        byte_size,
        reason: reason.into(),
    }
}

#[derive(Debug)]
enum ArmFailure {
    ThreadGone,

    Busy,

    Unsupported(String),
    System(Errno),
}

fn arm_failure(error: Errno) -> ArmFailure {
    match error {
        Errno::ESRCH => ArmFailure::ThreadGone,
        Errno::ENOSPC => ArmFailure::Busy,
        Errno::EINVAL | Errno::EIO => {
            ArmFailure::Unsupported(format!("the kernel refused a debug register: {error}"))
        }
        error => ArmFailure::System(error),
    }
}

fn arm_error(pid: Pid, failure: &ArmFailure) -> Error {
    match failure {
        ArmFailure::ThreadGone => Error::NotRunning,
        ArmFailure::Busy => Error::WatchpointHardwareBusy {
            thread: debug_thread_id(pid),
        },
        ArmFailure::Unsupported(description) => {
            Error::HardwareWatchpointsUnavailable(description.as_str().into())
        }
        ArmFailure::System(error) => backend_error(TargetError::System(*error)),
    }
}

fn program_debug_registers(
    ptrace: &dyn ControlOps,
    pid: Pid,
    plan: &DebugRegisterPlan,
) -> std::result::Result<(), ArmFailure> {
    for (register, value) in plan.programming_sequence() {
        ptrace
            .write_debug_register(pid, register, value)
            .map_err(arm_failure)?;
    }

    let expected = std::iter::once((debug_registers::CONTROL_REGISTER, plan.control())).chain(
        plan.slots()
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|slot| (index, slot.chunk.address))),
    );

    for (register, value) in expected {
        let actual = ptrace
            .read_debug_register(pid, register)
            .map_err(arm_failure)?;
        if actual != value {
            return Err(ArmFailure::Unsupported(format!(
                "debug register {register} read back {actual:#x} after writing {value:#x}"
            )));
        }
    }

    Ok(())
}

pub fn slot_access(access: WatchAccess) -> SlotAccess {
    debug_assert_ne!(
        access,
        WatchAccess::Read,
        "a read watch was added, which x86 cannot report"
    );

    match access {
        WatchAccess::ReadWrite => SlotAccess::ReadWrite,
        WatchAccess::Change | WatchAccess::Write | WatchAccess::Read => SlotAccess::Write,
    }
}
