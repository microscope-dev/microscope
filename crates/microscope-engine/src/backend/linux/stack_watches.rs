//! Tracks hardware watchpoints on movable runtime task stacks (such as Go goroutine stacks).
//!
//! Plants internal breakpoints on the runtime's stack-mover entry and its return address:
//! while a watched task's stack is being copied, its watchpoints are temporarily unarmed
//! to avoid false hits and then re-armed at the new stack's equivalent `below_top` offset.

use std::collections::{BTreeMap, BTreeSet};

use nix::unistd::Pid;

use crate::protocol::{
    FrameScopeEvidence, InvalidatedWatchpoint, WatchScope, WatchpointId, WatchpointInvalidation,
};

use crate::unwind::DEFAULT_MAX_FRAMES;
use crate::{AddressRange, Error, Result, RuntimeId, TaskId, VirtualAddress};

use super::activation::{Activation, StackView, TaskStack};
use super::breakpoints::remove_breakpoint_owner_from;
use super::debug_registers;
use super::frames::StackRoot;
use super::native::{InspectionOps, LinuxTraceOps};
use super::{BreakpointOwner, Controller, Edit, Inferior, WatchRecord};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TaskWatch {
    pub(super) task: TaskId,
    pub(super) below_top: u64,
}

#[derive(Debug, Default)]
pub(super) struct StackMoves {
    movers: BTreeMap<VirtualAddress, RuntimeId>,

    moving: Vec<Move>,

    returns: BTreeSet<VirtualAddress>,

    unknown: bool,
}

impl StackMoves {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn forget(&mut self, address: VirtualAddress) {
        self.movers.remove(&address);
        self.returns.remove(&address);
    }

    pub(super) fn planted(&self) -> BTreeSet<VirtualAddress> {
        self.movers.keys().chain(&self.returns).copied().collect()
    }

    pub(super) fn sets_aside(&self, task: Option<TaskWatch>) -> bool {
        task.is_some_and(|watch| {
            self.moving
                .iter()
                .any(|moving| !moving.returned && moving.task == watch.task)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Move {
    thread: Pid,
    task: TaskId,
    returns_to: VirtualAddress,
    stack: u64,

    returned: bool,
}

pub(super) fn task_watch<P: InspectionOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    scope: &WatchScope,
    address: VirtualAddress,
) -> Result<Option<TaskWatch>> {
    let WatchScope::Task { task, .. } = *scope else {
        return Ok(None);
    };

    let bounds = crate::inspect::runtimes::task_stack_bounds(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        task,
    )
    .map_err(|reason| Error::TaskUnavailable { task, reason })?
    .ok_or(Error::UnknownTask(task))?;
    if !bounds.contains(&address.get()) {
        return Err(Error::WatchTargetUnsupported(
            "the object is not on its task's stack".into(),
        ));
    }

    Ok(Some(TaskWatch {
        task,
        below_top: bounds.end - address.get(),
    }))
}
pub(super) fn task_watch_invalidation<P: InspectionOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    record: &WatchRecord,
    task: TaskId,
    activation: u64,
    evidence: &FrameScopeEvidence,
) -> Result<Option<WatchpointInvalidation>> {
    let bounds = match crate::inspect::runtimes::task_stack_bounds(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        task,
    ) {
        Ok(Some(bounds)) => bounds,
        Ok(None) => return Ok(Some(WatchpointInvalidation::ScopeExited)),

        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        Err(reason) => {
            record!("task {task}'s stack is unreadable: {reason}");
            return Ok(Some(WatchpointInvalidation::StackMoved));
        }
    };

    let suspended = inferior
        .traps
        .stack_moves
        .moving
        .iter()
        .any(|moving| moving.task == task);
    if let Some(watch) = record.task
        && !suspended
        && bounds.end.checked_sub(watch.below_top) != Some(record.watchpoint.address.get())
    {
        record!("task {task}'s stack moved unseen to {bounds:#x?}");
        return Ok(Some(WatchpointInvalidation::StackMoved));
    }

    let Some(root) = crate::inspect::runtimes::task_root(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        task,
        inferior.memory_thread(),
    )?
    else {
        return Ok(Some(WatchpointInvalidation::ScopeExited));
    };

    let view = StackView::task(
        root.thread().unwrap_or_else(|| root.reader()),
        TaskStack {
            task,
            low: bounds.start,
            high: bounds.end,
        },
    );
    let live = task_activation_is_live(
        ctrl,
        inferior,
        &root,
        view,
        Activation::on_task(task, activation),
        evidence,
        record.watchpoint.address.get(),
    )?;

    Ok((!live).then_some(WatchpointInvalidation::ScopeExited))
}

fn slot_popped_by_epilogue(registers: &crate::unwind::RegisterFile, watched_address: u64) -> bool {
    registers
        .get(crate::unwind::STACK_POINTER)
        .is_some_and(|sp| watched_address < sp)
}

fn task_activation_is_live<P: InspectionOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    root: &StackRoot,
    view: StackView,
    activation: Activation,
    evidence: &FrameScopeEvidence,
    watched_address: u64,
) -> Result<bool> {
    let Some(module) = ctrl
        .modules
        .loaded
        .get(&evidence.module)
        .filter(|module| module.loaded.image == evidence.image)
    else {
        return Ok(false);
    };

    let stack = crate::inspect::frames::physical_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        root,
        DEFAULT_MAX_FRAMES,
    )?;

    for (index, caller) in stack.frames.iter().enumerate().skip(1) {
        let Some(cfa) = caller.context.cfa else {
            continue;
        };

        let frame = view.activation(cfa);
        if frame == activation {
            // Go task stacks have no red zone; once the epilogue advances RSP past the
            // watched slot (e.g. before `ret` when `runtime.asyncPreempt` fires), the
            // local's scope has ended even though the activation's CFA is still on the stack.
            if stack
                .frames
                .get(index - 1)
                .is_some_and(|owning| slot_popped_by_epilogue(&owning.registers, watched_address))
            {
                return Ok(false);
            }
            let Some(address) = stack
                .lookup_address(index - 1)
                .and_then(|address| module.loaded.image_address(address).ok())
                .filter(|address| module.image.contains_address(*address))
            else {
                return Ok(false);
            };

            let location = module.image.locate(address);
            return Ok(location.physical_instance == Some(evidence.function)
                && evidence.ranges.iter().any(|range| range.contains(address)));
        }

        if activation.is_callee_of(frame) {
            return Ok(false);
        }
    }

    Ok(stack.termination != crate::UnwindTermination::Complete)
}

pub(super) fn sync_stack_movers<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl
        .session
        .inferior()
        .filter(|inferior| !inferior.observer)
    else {
        return Ok(());
    };

    let watched = watched_tasks(inferior);
    let wanted =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter(|runtime| watched.iter().any(|task| task.runtime == runtime.id))
            .filter_map(|runtime| {
                let entry = runtime.model.stack_switching()?.stack_mover()?;
                Some((runtime.module.virtual_address(entry).ok()?, runtime.id))
            })
            .collect::<BTreeMap<_, _>>();
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior
        .traps
        .stack_moves
        .moving
        .retain(|moving| watched.contains(&moving.task) && !moving.returned);

    let returns = inferior
        .traps
        .stack_moves
        .moving
        .iter()
        .map(|moving| moving.returns_to)
        .collect::<BTreeSet<_>>();
    let planted = inferior.traps.stack_moves.planted();
    let needed = wanted
        .keys()
        .chain(&returns)
        .copied()
        .collect::<BTreeSet<_>>();

    for &address in planted.difference(&needed) {
        remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, BreakpointOwner::StackMove)?;
        inferior.traps.stack_moves.forget(address);
    }

    let pid = inferior.memory_thread();
    for &address in needed.difference(&planted) {
        ctrl.ptrace.install_breakpoint(
            pid,
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::StackMove,
        )?;
        match wanted.get(&address) {
            Some(&runtime) => {
                inferior.traps.stack_moves.movers.insert(address, runtime);
            }
            None => {
                inferior.traps.stack_moves.returns.insert(address);
            }
        }
    }

    inferior.traps.stack_moves.movers = wanted;
    inferior.traps.stack_moves.returns = returns;
    Ok(())
}
pub(super) fn note_stack_move<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let moves = &inferior.traps.stack_moves;
    if !moves.movers.contains_key(&address) && !moves.returns.contains(&address) {
        return Ok(());
    }

    let registers = ctrl.ptrace.registers(pid)?;
    if let Some(&runtime) = moves.movers.get(&address) {
        let Some(runtime) =
            crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
                .into_iter()
                .find(|bound| bound.id == runtime)
        else {
            return Ok(());
        };

        let task = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &runtime,
            pid,
            |stop| {
                runtime
                    .model
                    .stack_switching()
                    .ok_or_else(|| std::sync::Arc::<str>::from("the runtime moves no task"))?
                    .moving_task(stop, &registers.register_file())
            },
        );
        let task = match task {
            Ok(number) => TaskId {
                runtime: runtime.id,
                number,
            },
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(reason) => {
                record!("a stack moves whose task is unknown: {reason}");
                let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
                inferior.traps.stack_moves.unknown = true;
                return queue_stack_follow(ctrl);
            }
        };

        if !watched_tasks(inferior).contains(&task) {
            return Ok(());
        }

        let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
        let returns_to = pending.returns_to;
        record!("task {task}'s stack moves on {pid}, returning to {returns_to}");

        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.traps.stack_moves.moving.push(Move {
            thread: pid,
            task,
            returns_to,
            stack: pending.stack,
            returned: false,
        });

        return queue_stack_follow(ctrl);
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(moving) = inferior.traps.stack_moves.moving.iter_mut().find(|moving| {
        moving.thread == pid
            && moving.returns_to == address
            && moving.stack == registers.stack_pointer()
            && !moving.returned
    }) {
        record!("task {}'s stack moved", moving.task);
        moving.returned = true;
        return queue_stack_follow(ctrl);
    }

    Ok(())
}
fn queue_stack_follow<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::internal_stops::queue_internal_edit(ctrl, Edit::FollowStacks)
}
pub(super) fn follow_stacks<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
    #[cfg_attr(
        not(debug_assertions),
        expect(unused_variables, reason = "only recorded")
    )]
    if let Err(error) = try_follow_stacks(ctrl) {
        record!("stack watches could not follow their stacks: {error}");
        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        if let Err(error) = end_task_watches(ctrl, |_| true) {
            record!("stack watches could not be ended: {error}");
        }
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "re-places task watches after a stack move in one pass"
)]
fn try_follow_stacks<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if std::mem::take(&mut inferior.traps.stack_moves.unknown) {
        return end_task_watches(ctrl, |_| true);
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let moving = inferior
        .traps
        .stack_moves
        .moving
        .iter()
        .filter(|moving| !moving.returned)
        .map(|moving| moving.task)
        .collect::<BTreeSet<_>>();
    let view = ctrl.target_view();
    let process = ctrl.process_view(inferior);
    let mut placed = Vec::new();
    let mut lost = Vec::new();
    for (&id, record) in &inferior.traps.watch.watchpoints {
        let Some(watch) = record.task else {
            continue;
        };

        if moving.contains(&watch.task) {
            placed.push((id, None));
            continue;
        }

        match crate::inspect::runtimes::task_stack_bounds(&view, &process, watch.task) {
            Ok(Some(bounds)) => match bounds.end.checked_sub(watch.below_top) {
                Some(address) => placed.push((id, Some(VirtualAddress::new(address)))),
                None => lost.push(id),
            },
            Ok(None) => {}

            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(reason) => {
                record!("task {}'s stack is unreadable: {reason}", watch.task);
                lost.push(id);
            }
        }
    }

    let mut plan = inferior.traps.watch.plan.clone();
    let mut moved = BTreeMap::new();
    for (id, address) in placed {
        let record = inferior
            .traps
            .watch
            .watchpoints
            .get(&id)
            .ok_or_else(|| Error::internal("a stack watch being placed is recorded"))?;
        plan = plan.without_watchpoint(id);
        let Some(address) = address else {
            continue;
        };

        let access = super::watchpoints::slot_access(record.watchpoint.access);

        let placed = debug_registers::split_range(address.get(), record.watchpoint.byte_size)
            .ok()
            .and_then(|chunks| {
                if !record.watchpoint.enabled {
                    return Some((None, chunks));
                }

                plan.with_watchpoint(id, &chunks, access)
                    .ok()
                    .map(|next| (Some(next), chunks))
            });
        match placed {
            Some((next, chunks)) => {
                if let Some(next) = next {
                    plan = next;
                }

                if address != record.watchpoint.address {
                    moved.insert(id, (address, chunks));
                }
            }
            None => lost.push(id),
        }
    }

    super::watchpoints::arm_all_threads(ctrl, plan)?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for (id, (address, chunks)) in &moved {
        let record = inferior
            .traps
            .watch
            .watchpoints
            .get_mut(id)
            .ok_or_else(|| Error::internal("a moved watchpoint exists"))?;
        record!(
            "watchpoint {id} follows its stack from {} to {address}",
            record.watchpoint.address
        );
        record.watchpoint.address = *address;
        record.watchpoint.coverage = chunks
            .iter()
            .map(|chunk| AddressRange {
                start: VirtualAddress::new(chunk.address),
                end: VirtualAddress::new(chunk.end()),
            })
            .collect::<Vec<_>>()
            .into();
    }

    if !moved.is_empty() {
        super::watchpoints::publish_watchpoints_changed(ctrl);
    }

    end_task_watches(ctrl, |id| lost.contains(&id))?;
    sync_stack_movers(ctrl)
}
fn end_task_watches<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    ending: impl Fn(WatchpointId) -> bool,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let invalidated = inferior
        .traps
        .watch
        .watchpoints
        .iter()
        .filter(|(id, record)| record.task.is_some() && ending(**id))
        .map(|(_, record)| InvalidatedWatchpoint {
            watchpoint: record.watchpoint.clone(),
            reason: WatchpointInvalidation::StackMoved,
        })
        .collect::<Vec<_>>();
    super::watchpoints::remove_invalidated_watchpoints(ctrl, invalidated)
}

fn watched_tasks(inferior: &Inferior) -> BTreeSet<TaskId> {
    inferior
        .traps
        .watch
        .watchpoints
        .values()
        .filter_map(|record| match record.watchpoint.scope {
            WatchScope::Task { task, .. } => Some(task),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::slot_popped_by_epilogue;
    use crate::unwind::{RegisterFile, STACK_POINTER};

    #[test]
    fn watched_slot_below_frame_sp_is_popped() {
        let live = RegisterFile::new([(STACK_POINTER, 0x2230_0445_ff78)]);
        assert!(!slot_popped_by_epilogue(&live, 0x2230_0445_ff90));
        assert!(!slot_popped_by_epilogue(&live, 0x2230_0445_ff78));

        let epilogue = RegisterFile::new([(STACK_POINTER, 0x2230_0445_ffa0)]);
        assert!(slot_popped_by_epilogue(&epilogue, 0x2230_0445_ff90));

        let unknown = RegisterFile::new([]);
        assert!(!slot_popped_by_epilogue(&unknown, 0x2230_0445_ff90));
    }
}
