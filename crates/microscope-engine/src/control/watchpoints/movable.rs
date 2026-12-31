//! Unified movable-storage watchpoint tracking for runtime task stacks (Go goroutine
//! stack copies) and interpreted/GC-compacted frames (V8/Python collections and OSR/deopt
//! frame replacement).
//!
//! Both policies share `MoveTracker<K, D>` for entry/return breakpoint lifecycles,
//! temporary watchpoint set-aside while storage moves, and re-arming or invalidation on
//! return.

use std::collections::{BTreeMap, BTreeSet};

use crate::ThreadId as Pid;
use crate::protocol::{FrameScopeEvidence, WatchScope, WatchpointId, WatchpointInvalidation};
use crate::runtime_model::InterpretedPlace;
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES};
use crate::{Error, Result, RuntimeId, TaskId, ThreadId, UnwindTermination, VirtualAddress};

use super::super::activation::{Activation, StackView, TaskStack};
use super::super::breakpoints::remove_breakpoint_owner_from;
use super::super::frames::{StackRoot, unwind_module_for};
use super::super::runtimes::BoundRuntime;
use super::super::{
    BreakpointOwner, Controller, Edit, Inferior, WatchRecord, debug_pid, debug_thread_id,
};
use super::{
    apply_relocation, arm_all_threads, bound_runtime, interpreted_watch_live, invalidate_entries,
    invalidate_matching, plan_watchpoint_rearm, publish_watchpoints_changed, refresh_baselines_for,
};

// ---------------------------------------------------------------------------
// Shared movable-storage lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveMove<K, D = ()> {
    thread: Pid,
    key: K,
    returns_to: VirtualAddress,
    stack: u64,
    data: D,
    returned: bool,
}

#[derive(Debug)]
struct MoveTracker<K, D = ()> {
    entries: BTreeMap<VirtualAddress, RuntimeId>,
    active: Vec<ActiveMove<K, D>>,
    returns: BTreeSet<VirtualAddress>,
}

impl<K, D> Default for MoveTracker<K, D> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            active: Vec::new(),
            returns: BTreeSet::new(),
        }
    }
}

impl<K, D> MoveTracker<K, D> {
    fn forget(&mut self, address: VirtualAddress) {
        self.entries.remove(&address);
        self.returns.remove(&address);
    }

    fn planted_into(&self, out: &mut BTreeSet<VirtualAddress>) {
        out.extend(self.entries.keys().copied());
        out.extend(self.returns.iter().copied());
    }

    fn return_sites(&self) -> BTreeSet<VirtualAddress> {
        self.active.iter().map(|entry| entry.returns_to).collect()
    }

    fn is_active(&self, mut matches: impl FnMut(&ActiveMove<K, D>) -> bool) -> bool {
        self.active
            .iter()
            .any(|entry| !entry.returned && matches(entry))
    }

    fn retain_live(&mut self, mut keep: impl FnMut(&ActiveMove<K, D>) -> bool) {
        self.active.retain(|entry| !entry.returned && keep(entry));
    }

    fn push(&mut self, thread: Pid, key: K, returns_to: VirtualAddress, stack: u64, data: D) {
        self.active.push(ActiveMove {
            thread,
            key,
            returns_to,
            stack,
            data,
            returned: false,
        });
    }

    fn mark_returned(&mut self, pid: Pid, address: VirtualAddress, stack: u64) -> Option<&K> {
        let entry = self.active.iter_mut().find(|entry| {
            entry.thread == pid
                && entry.returns_to == address
                && entry.stack == stack
                && !entry.returned
        })?;
        entry.returned = true;
        Some(&entry.key)
    }
}

fn sync_mover_breakpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    owner: BreakpointOwner,
    planted: &BTreeSet<VirtualAddress>,
    needed: &BTreeSet<VirtualAddress>,
    mut forget: impl FnMut(&mut Inferior, VirtualAddress),
    mut record_planted: impl FnMut(&mut Inferior, VirtualAddress),
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for &address in planted.difference(needed) {
        remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, owner)?;
        forget(inferior, address);
    }
    let pid = inferior.memory_thread();
    for &address in needed.difference(planted) {
        ctrl.ptrace
            .install_breakpoint(pid, &mut inferior.traps.breakpoints, address, owner)?;
        record_planted(inferior, address);
    }
    Ok(())
}

pub(in crate::control) fn sync_movers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    sync_stack_movers(ctrl)?;
    sync_interpreted_movers(ctrl)
}

pub(in crate::control) fn note_movable_watch<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    note_stack_move(ctrl, pid, address)?;
    note_interpreted_move(ctrl, pid, address)
}

// ---------------------------------------------------------------------------
// Movable task stacks (e.g. Go goroutine stacks)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::control) struct TaskWatch {
    pub(in crate::control) task: TaskId,
    pub(in crate::control) below_top: u64,
}

#[derive(Debug, Default)]
pub(in crate::control) struct StackMoves {
    tracker: MoveTracker<TaskId>,
    unknown: bool,
}

impl StackMoves {
    pub(in crate::control) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(in crate::control) fn forget(&mut self, address: VirtualAddress) {
        self.tracker.forget(address);
    }

    pub(in crate::control) fn planted(&self) -> BTreeSet<VirtualAddress> {
        let mut out = BTreeSet::new();
        self.tracker.planted_into(&mut out);
        out
    }

    pub(in crate::control) fn sets_aside(&self, task: Option<TaskWatch>) -> bool {
        task.is_some_and(|watch| self.tracker.is_active(|entry| entry.key == watch.task))
    }
}

pub(super) fn task_watch<P: TargetRead>(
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

pub(super) fn task_watch_invalidation<P: TargetRead>(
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
        .tracker
        .active
        .iter()
        .any(|moving| moving.key == task);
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

fn task_activation_is_live<P: TargetRead>(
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

    Ok(stack.termination != UnwindTermination::Complete)
}

fn sync_stack_movers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
        .tracker
        .retain_live(|moving| watched.contains(&moving.key));

    let returns = inferior.traps.stack_moves.tracker.return_sites();
    let planted = inferior.traps.stack_moves.planted();
    let needed = wanted
        .keys()
        .chain(&returns)
        .copied()
        .collect::<BTreeSet<_>>();

    sync_mover_breakpoints(
        ctrl,
        BreakpointOwner::StackMove,
        &planted,
        &needed,
        |inferior, address| inferior.traps.stack_moves.forget(address),
        |inferior, address| match wanted.get(&address) {
            Some(&runtime) => {
                inferior
                    .traps
                    .stack_moves
                    .tracker
                    .entries
                    .insert(address, runtime);
            }
            None => {
                inferior.traps.stack_moves.tracker.returns.insert(address);
            }
        },
    )?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.traps.stack_moves.tracker.entries = wanted;
    inferior.traps.stack_moves.tracker.returns = returns;
    Ok(())
}

fn note_stack_move<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let tracker = &inferior.traps.stack_moves.tracker;
    if !tracker.entries.contains_key(&address) && !tracker.returns.contains(&address) {
        return Ok(());
    }

    let registers = ctrl.ptrace.registers(pid)?;
    if let Some(&runtime) = tracker.entries.get(&address) {
        let Some(runtime) = bound_runtime(ctrl, inferior, runtime) else {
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
                return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowStacks);
            }
        };

        if !watched_tasks(inferior).contains(&task) {
            return Ok(());
        }

        let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
        record!(
            "task {task}'s stack moves on {pid}, returning to {}",
            pending.returns_to
        );

        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior
            .traps
            .stack_moves
            .tracker
            .push(pid, task, pending.returns_to, pending.stack, ());

        return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowStacks);
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    #[cfg_attr(
        not(debug_assertions),
        expect(unused_variables, reason = "only recorded")
    )]
    if let Some(task) =
        inferior
            .traps
            .stack_moves
            .tracker
            .mark_returned(pid, address, registers.stack_pointer())
    {
        record!("task {task}'s stack moved");
        return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowStacks);
    }

    Ok(())
}

pub(in crate::control) fn follow_stacks<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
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
        if let Err(error) =
            invalidate_matching(ctrl, WatchpointInvalidation::StackMoved, |_, record| {
                record.task.is_some()
            })
        {
            record!("stack watches could not be ended: {error}");
        }
    }
}

fn try_follow_stacks<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if std::mem::take(&mut inferior.traps.stack_moves.unknown) {
        return invalidate_matching(ctrl, WatchpointInvalidation::StackMoved, |_, record| {
            record.task.is_some()
        });
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let moving = inferior
        .traps
        .stack_moves
        .tracker
        .active
        .iter()
        .filter(|moving| !moving.returned)
        .map(|moving| moving.key)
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
        match plan_watchpoint_rearm(
            &plan,
            id,
            address,
            record.watchpoint.byte_size,
            record.watchpoint.access,
            record.watchpoint.enabled,
        ) {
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

    arm_all_threads(ctrl, plan)?;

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
        apply_relocation(record, *address, chunks, None);
    }

    if !moved.is_empty() {
        publish_watchpoints_changed(ctrl);
    }

    invalidate_matching(ctrl, WatchpointInvalidation::StackMoved, |id, record| {
        record.task.is_some() && lost.contains(&id)
    })?;
    sync_stack_movers(ctrl)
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

// ---------------------------------------------------------------------------
// Interpreted / GC-movable objects & OSR/deopt frame replacement
// ---------------------------------------------------------------------------

type CollectionPlaces = Option<BTreeMap<WatchpointId, InterpretedPlace>>;

#[derive(Debug, Default)]
pub(in crate::control) struct InterpretedMoves {
    tracker: MoveTracker<RuntimeId, CollectionPlaces>,
    replacers: BTreeMap<VirtualAddress, (RuntimeId, u8)>,
    replacing: Vec<(ThreadId, RuntimeId, VirtualAddress)>,
    frame_slots: BTreeMap<WatchpointId, bool>,
}

impl InterpretedMoves {
    pub(in crate::control) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(in crate::control) fn forget(&mut self, address: VirtualAddress) {
        self.tracker.forget(address);
        self.replacers.remove(&address);
    }

    pub(in crate::control) fn planted(&self) -> BTreeSet<VirtualAddress> {
        let mut out = BTreeSet::new();
        self.tracker.planted_into(&mut out);
        out.extend(self.replacers.keys().copied());
        out
    }

    pub(in crate::control) fn sets_aside(&self, scope: &WatchScope) -> bool {
        let WatchScope::Interpreted {
            thread, runtime, ..
        } = *scope
        else {
            return false;
        };
        self.tracker
            .is_active(|entry| entry.key == runtime && debug_thread_id(entry.thread) == thread)
    }
}

pub(super) fn stack_frame_left<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    runtime: &BoundRuntime,
    (pid, hit): (Pid, bool),
    frame: VirtualAddress,
) -> Result<bool> {
    let Some(builders) = runtime
        .model
        .jit_code()
        .and_then(crate::runtime_model::JitCodeRuntime::stack_frame_builders)
    else {
        return Ok(false);
    };
    let registers = ctrl.ptrace.registers(pid)?;
    let instruction = registers.program_counter();
    let context = crate::unwind::FrameContext {
        instruction,
        cfa: None,
        signal_frame: false,
    };
    let runtimes =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior));
    let mut provider = crate::inspect::frames::caller_provider(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &runtimes,
        pid,
        registers.register_file(),
        true,
    );
    let cfa = provider.frame_cfa(&context).ok().map(VirtualAddress::get);
    let own = frame
        .get()
        .checked_add(16)
        .ok_or_else(|| Error::internal("a frame's address leaves room for its caller's"))?;
    let mut walked = context;
    let mut on_stack = None;
    for _ in 0..DEFAULT_MAX_FRAMES {
        match provider.caller(&walked) {
            CallerResult::Caller(caller) => {
                match caller.cfa.map(VirtualAddress::get) {
                    Some(at) if at == own => on_stack = Some(true),
                    Some(at) if at > own => on_stack = Some(false),
                    _ => {}
                }
                if on_stack.is_some() {
                    break;
                }
                walked = caller;
            }
            CallerResult::Finished(UnwindTermination::Complete) => {
                on_stack = Some(false);
                break;
            }
            CallerResult::Finished(_) => break,
        }
    }
    let modules = ctrl
        .target_view()
        .unwind_modules(&ctrl.process_view(inferior));
    let (in_runtime, in_builder) =
        unwind_module_for(&modules, instruction).map_or((false, false), |(module, address)| {
            let own_image = module.loaded.image == runtime.module.image;
            (
                (own_image
                    && runtime
                        .model
                        .jit_code()
                        .is_some_and(|jit| jit.owns_code(address)))
                    || super::super::code_copies::generated_code_modules(ctrl)
                        .contains(&module.loaded.id),
                own_image && builders.iter().any(|range| range.contains(address)),
            )
        });
    let returned = on_stack == Some(false)
        || cfa.is_some_and(|cfa| cfa > own)
        || (in_runtime && registers.frame_pointer() > frame.get());
    if returned {
        record!(
            "the frame at {frame} on {pid} returned: the innermost frame is at {cfa:x?}, rbp {:#x}",
            registers.frame_pointer()
        );
        return Ok(true);
    }
    let building = in_builder
        && (cfa == Some(own) || (hit && cfa.is_none() && registers.frame_pointer() == frame.get()));
    if building {
        record!("a new frame takes the place of the frame at {frame} on {pid}");
    }
    Ok(building)
}

fn interpreted_place<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    bound: &BoundRuntime,
    reader: Pid,
    frame: VirtualAddress,
    address: VirtualAddress,
) -> std::result::Result<InterpretedPlace, std::sync::Arc<str>> {
    crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        bound,
        reader,
        |stop| {
            bound
                .model
                .jit_code()
                .ok_or_else(|| {
                    std::sync::Arc::<str>::from("the runtime moves no interpreted frame's objects")
                })?
                .interpreted_place(stop, frame, address)
        },
    )
}

fn frame_slots<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    runtimes: &[BoundRuntime],
) -> BTreeMap<WatchpointId, bool> {
    let mut frame_slots = BTreeMap::new();
    for (&id, record) in &inferior.traps.watch.watchpoints {
        let WatchScope::Interpreted {
            thread,
            runtime,
            frame,
        } = record.watchpoint.scope
        else {
            continue;
        };
        let in_frame = match inferior.traps.interpreted_moves.frame_slots.get(&id) {
            Some(&in_frame) => in_frame,
            None => runtimes
                .iter()
                .find(|bound| bound.id == runtime)
                .zip(debug_pid(thread).ok())
                .is_none_or(|(bound, reader)| {
                    !matches!(
                        interpreted_place(
                            ctrl,
                            inferior,
                            bound,
                            reader,
                            frame,
                            record.watchpoint.address,
                        ),
                        Ok(InterpretedPlace::Scope { .. })
                    )
                }),
        };
        frame_slots.insert(id, in_frame);
    }
    frame_slots
}

fn collect_frame_replacers(
    runtimes: &[BoundRuntime],
    watchpoints: &BTreeMap<WatchpointId, WatchRecord>,
    frame_slots: &BTreeMap<WatchpointId, bool>,
    mappings: &[crate::LoadedModule],
) -> BTreeMap<VirtualAddress, (RuntimeId, u8)> {
    let mut replacers = BTreeMap::new();
    for runtime in runtimes.iter().filter(|runtime| {
        watchpoints.iter().any(|(id, record)| {
            matches!(record.watchpoint.scope, WatchScope::Interpreted { runtime: watched, .. } if watched == runtime.id)
                && frame_slots.get(id).copied().unwrap_or(true)
        })
    }) {
        let Some(jit) = runtime.model.jit_code() else {
            continue;
        };
        for replacer in jit.frame_replacers() {
            for module in mappings
                .iter()
                .filter(|module| module.image == runtime.module.image)
            {
                if let Ok(address) = module.virtual_address(replacer.entry) {
                    replacers.insert(address, (runtime.id, replacer.links));
                }
            }
        }
    }
    replacers
}

fn sync_interpreted_movers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    let watched = watched_threads(inferior);
    let runtimes =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter(|runtime| watched.iter().any(|(_, id)| *id == runtime.id))
            .collect::<Vec<_>>();
    let frame_slots = frame_slots(ctrl, inferior, &runtimes);
    let collectors = runtimes
        .iter()
        .filter_map(|runtime| {
            let entry = runtime.model.jit_code()?.collector()?;
            Some((runtime.module.virtual_address(entry).ok()?, runtime.id))
        })
        .collect::<BTreeMap<_, _>>();
    let mappings =
        crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
            .map(|(module, _)| module)
            .collect::<Vec<_>>();
    let replacers = collect_frame_replacers(
        &runtimes,
        &inferior.traps.watch.watchpoints,
        &frame_slots,
        &mappings,
    );

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.traps.interpreted_moves.frame_slots = frame_slots;
    inferior
        .traps
        .interpreted_moves
        .tracker
        .retain_live(|collection| {
            watched.contains(&(debug_thread_id(collection.thread), collection.key))
        });
    let returns = inferior.traps.interpreted_moves.tracker.return_sites();
    let planted = inferior.traps.interpreted_moves.planted();
    let needed = collectors
        .keys()
        .chain(replacers.keys())
        .chain(&returns)
        .copied()
        .collect::<BTreeSet<_>>();

    sync_mover_breakpoints(
        ctrl,
        BreakpointOwner::InterpretedMove,
        &planted,
        &needed,
        |inferior, address| inferior.traps.interpreted_moves.forget(address),
        |inferior, address| {
            if let Some(&runtime) = collectors.get(&address) {
                inferior
                    .traps
                    .interpreted_moves
                    .tracker
                    .entries
                    .insert(address, runtime);
            } else if let Some(&replacer) = replacers.get(&address) {
                inferior
                    .traps
                    .interpreted_moves
                    .replacers
                    .insert(address, replacer);
            } else {
                inferior
                    .traps
                    .interpreted_moves
                    .tracker
                    .returns
                    .insert(address);
            }
        },
    )?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.traps.interpreted_moves.tracker.entries = collectors;
    inferior.traps.interpreted_moves.replacers = replacers;
    inferior.traps.interpreted_moves.tracker.returns = returns;
    Ok(())
}

fn note_interpreted_move<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let moves = &inferior.traps.interpreted_moves;
    let thread = debug_thread_id(pid);
    let watched = watched_threads(inferior);

    if let Some(&runtime) = moves.tracker.entries.get(&address) {
        if !watched.contains(&(thread, runtime)) {
            return Ok(());
        }
        let registers = ctrl.ptrace.registers(pid)?;
        let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
        record!(
            "a collection begins on {pid}, returning to {}",
            pending.returns_to
        );
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.traps.interpreted_moves.tracker.push(
            pid,
            runtime,
            pending.returns_to,
            pending.stack,
            None,
        );
        return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowInterpreted);
    }

    if let Some(&(runtime, links)) = moves.replacers.get(&address) {
        let mut frame = ctrl.ptrace.registers(pid)?.frame_pointer();
        for _ in 0..links {
            frame = ctrl.ptrace.read_word(pid, frame)?;
        }
        let frame = VirtualAddress::new(frame);
        let replaced = inferior.traps.watch.watchpoints.values().any(|record| {
            record.watchpoint.scope
                == WatchScope::Interpreted {
                    thread,
                    runtime,
                    frame,
                }
        });
        if !replaced {
            return Ok(());
        }
        record!("the frame at {frame} on {pid} is replaced");
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior
            .traps
            .interpreted_moves
            .replacing
            .push((thread, runtime, frame));
        return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowInterpreted);
    }

    if !moves.tracker.returns.contains(&address) {
        return Ok(());
    }
    let registers = ctrl.ptrace.registers(pid)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior
        .traps
        .interpreted_moves
        .tracker
        .mark_returned(pid, address, registers.stack_pointer())
        .is_some()
    {
        record!("the collection on {pid} returned");
        return super::super::internal_stops::queue_internal_edit(ctrl, Edit::FollowInterpreted);
    }

    Ok(())
}

pub(in crate::control) fn follow_interpreted<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    #[cfg_attr(
        not(debug_assertions),
        expect(unused_variables, reason = "only recorded")
    )]
    if let Err(error) = try_follow_interpreted(ctrl) {
        record!("interpreted watches could not follow their objects: {error}");
        let collecting = ctrl
            .session
            .inferior_mut()
            .map_or_else(Vec::new, |inferior| {
                let active = std::mem::take(&mut inferior.traps.interpreted_moves.tracker.active);
                active
                    .into_iter()
                    .map(|collection| (debug_thread_id(collection.thread), collection.key))
                    .collect()
            });
        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        if let Err(error) =
            invalidate_matching(ctrl, WatchpointInvalidation::ObjectMoved, |_, record| {
                matches!(
                    record.watchpoint.scope,
                    WatchScope::Interpreted { thread, runtime, .. }
                        if collecting.contains(&(thread, runtime))
                )
            })
        {
            record!("interpreted watches could not be ended: {error}");
        }
    }
}

fn placed_after_collection<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    collection: &ActiveMove<RuntimeId, CollectionPlaces>,
    frame: VirtualAddress,
    place: InterpretedPlace,
) -> std::result::Result<crate::runtime_model::InterpretedWatch, std::sync::Arc<str>> {
    let bound = bound_runtime(ctrl, inferior, collection.key)
        .ok_or_else(|| std::sync::Arc::<str>::from("the runtime is gone"))?;
    crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        collection.thread,
        |stop| {
            bound
                .model
                .jit_code()
                .ok_or_else(|| {
                    std::sync::Arc::<str>::from("the runtime moves no interpreted frame's objects")
                })?
                .interpreted_placed(stop, frame, place)
        },
    )
}

fn try_follow_interpreted<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let mut ended = Vec::new();
    note_replaced_frames(ctrl, &mut ended)?;
    note_collection_places(ctrl, &mut ended)?;

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let mut plan = inferior.traps.watch.plan.clone();
    let mut placed = BTreeMap::new();
    for collection in &inferior.traps.interpreted_moves.tracker.active {
        let Some(noted) = &collection.data else {
            continue;
        };
        for (&id, &place) in noted {
            plan = plan.without_watchpoint(id);
            if !collection.returned {
                continue;
            }
            let Some(record) = inferior.traps.watch.watchpoints.get(&id) else {
                continue;
            };
            let WatchScope::Interpreted { frame, .. } = record.watchpoint.scope else {
                continue;
            };
            let watch = match placed_after_collection(ctrl, inferior, collection, frame, place) {
                Ok(watch) => watch,
                #[cfg_attr(
                    not(debug_assertions),
                    expect(unused_variables, reason = "only recorded")
                )]
                Err(reason) => {
                    record!("watchpoint {id} cannot be placed again: {reason}");
                    ended.push((id, WatchpointInvalidation::ObjectMoved));
                    continue;
                }
            };
            match plan_watchpoint_rearm(
                &plan,
                id,
                watch.address,
                watch.byte_size,
                record.watchpoint.access,
                record.watchpoint.enabled,
            ) {
                Some((next, chunks)) => {
                    if let Some(next) = next {
                        plan = next;
                    }
                    placed.insert(id, (watch, chunks));
                }
                None => ended.push((id, WatchpointInvalidation::ObjectMoved)),
            }
        }
    }

    arm_all_threads(ctrl, plan)?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior
        .traps
        .interpreted_moves
        .tracker
        .active
        .retain(|collection| !collection.returned);
    let mut moved = false;
    for (id, (watch, chunks)) in &placed {
        let record = inferior
            .traps
            .watch
            .watchpoints
            .get_mut(id)
            .ok_or_else(|| Error::internal("a placed watchpoint exists"))?;
        if watch.address != record.watchpoint.address {
            record!(
                "watchpoint {id} follows its object from {} to {}",
                record.watchpoint.address,
                watch.address
            );
        }
        moved |= apply_relocation(record, watch.address, chunks, Some(watch.code));
    }

    refresh_baselines_for(ctrl, placed.keys().copied())?;
    if moved {
        publish_watchpoints_changed(ctrl);
    }
    invalidate_entries(ctrl, &ended)?;
    sync_interpreted_movers(ctrl)
}

fn note_replaced_frames<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    ended: &mut Vec<(WatchpointId, WatchpointInvalidation)>,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let replacing = std::mem::take(&mut inferior.traps.interpreted_moves.replacing);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    for (thread, runtime, frame) in replacing {
        let Some(bound) = bound_runtime(ctrl, inferior, runtime) else {
            continue;
        };
        let reader = debug_pid(thread)?;
        for (&id, record) in &inferior.traps.watch.watchpoints {
            if record.watchpoint.scope
                != (WatchScope::Interpreted {
                    thread,
                    runtime,
                    frame,
                })
            {
                continue;
            }
            if matches!(
                interpreted_place(
                    ctrl,
                    inferior,
                    &bound,
                    reader,
                    frame,
                    record.watchpoint.address
                ),
                Ok(InterpretedPlace::Frame(_))
            ) {
                ended.push((id, WatchpointInvalidation::FrameReplaced));
            }
        }
    }
    Ok(())
}

fn note_collection_places<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    ended: &mut Vec<(WatchpointId, WatchpointInvalidation)>,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let mut noted = Vec::new();
    for (index, collection) in inferior
        .traps
        .interpreted_moves
        .tracker
        .active
        .iter()
        .enumerate()
    {
        if collection.data.is_some() {
            continue;
        }
        let Some(bound) = bound_runtime(ctrl, inferior, collection.key) else {
            continue;
        };
        let thread = debug_thread_id(collection.thread);
        let mut places = BTreeMap::new();
        for (&id, record) in &inferior.traps.watch.watchpoints {
            let WatchScope::Interpreted {
                thread: owner,
                runtime,
                frame,
            } = record.watchpoint.scope
            else {
                continue;
            };
            if owner != thread
                || runtime != collection.key
                || ended.iter().any(|(ending, _)| *ending == id)
            {
                continue;
            }
            if matches!(
                interpreted_watch_live(ctrl, inferior, record, false)?,
                Some(false)
            ) {
                ended.push((id, WatchpointInvalidation::ScopeExited));
                continue;
            }
            match interpreted_place(
                ctrl,
                inferior,
                &bound,
                collection.thread,
                frame,
                record.watchpoint.address,
            ) {
                Ok(place) => {
                    places.insert(id, place);
                }
                #[cfg_attr(
                    not(debug_assertions),
                    expect(unused_variables, reason = "only recorded")
                )]
                Err(reason) => {
                    record!("watchpoint {id} cannot follow the collection: {reason}");
                    ended.push((id, WatchpointInvalidation::ObjectMoved));
                }
            }
        }
        noted.push((index, places));
    }
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for (index, places) in noted {
        if let Some(collection) = inferior
            .traps
            .interpreted_moves
            .tracker
            .active
            .get_mut(index)
        {
            collection.data = Some(places);
        }
    }
    Ok(())
}

fn watched_threads(inferior: &Inferior) -> BTreeSet<(ThreadId, RuntimeId)> {
    inferior
        .traps
        .watch
        .watchpoints
        .values()
        .filter_map(|record| match record.watchpoint.scope {
            WatchScope::Interpreted {
                thread, runtime, ..
            } => Some((thread, runtime)),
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
