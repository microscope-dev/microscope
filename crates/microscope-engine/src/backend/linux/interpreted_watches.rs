//! Keeps hardware watchpoints on interpreted variables valid across GC
//! compaction, JIT frame replacement (OSR/deopt), and frame exit.
//!
//! Plants internal breakpoints on the runtime's collector and frame-replacer
//! entries so watchpoints are temporarily lifted during GC and re-armed at the
//! object's new address on return.

use std::collections::{BTreeMap, BTreeSet};

use nix::unistd::Pid;

use crate::protocol::{InvalidatedWatchpoint, WatchScope, WatchpointId, WatchpointInvalidation};
use crate::runtime_model::InterpretedPlace;
use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES};
use crate::{AddressRange, Error, Result, RuntimeId, ThreadId, UnwindTermination, VirtualAddress};

use super::breakpoints::remove_breakpoint_owner_from;
use super::debug_registers;
use super::frames::unwind_module_for;
use super::native::{InspectionOps, LinuxTraceOps};
use super::runtimes::BoundRuntime;
use super::{BreakpointOwner, Controller, Edit, Inferior, debug_pid, debug_thread_id};

#[derive(Debug, Default)]
pub(super) struct InterpretedMoves {
    collectors: BTreeMap<VirtualAddress, RuntimeId>,

    replacers: BTreeMap<VirtualAddress, (RuntimeId, u8)>,

    collecting: Vec<Collection>,

    returns: BTreeSet<VirtualAddress>,

    replacing: Vec<(ThreadId, RuntimeId, VirtualAddress)>,

    frame_slots: BTreeMap<WatchpointId, bool>,
}

impl InterpretedMoves {
    pub(super) fn forget(&mut self, address: VirtualAddress) {
        self.collectors.remove(&address);
        self.replacers.remove(&address);
        self.returns.remove(&address);
    }

    pub(super) fn planted(&self) -> BTreeSet<VirtualAddress> {
        self.collectors
            .keys()
            .chain(self.replacers.keys())
            .chain(&self.returns)
            .copied()
            .collect()
    }

    pub(super) fn sets_aside(&self, scope: &WatchScope) -> bool {
        let WatchScope::Interpreted {
            thread, runtime, ..
        } = *scope
        else {
            return false;
        };
        self.collecting.iter().any(|collection| {
            !collection.returned
                && collection.runtime == runtime
                && debug_thread_id(collection.thread) == thread
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Collection {
    thread: Pid,
    runtime: RuntimeId,
    returns_to: VirtualAddress,
    stack: u64,

    places: Option<BTreeMap<WatchpointId, InterpretedPlace>>,

    returned: bool,
}

pub(super) fn stack_frame_left<P: InspectionOps>(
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
                    || super::code_copies::generated_code_modules(ctrl).contains(&module.loaded.id),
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

fn frame_slots<P: LinuxTraceOps>(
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
                                        std::sync::Arc::<str>::from(
                                            "the runtime moves no interpreted frame's objects",
                                        )
                                    })?
                                    .interpreted_place(stop, frame, record.watchpoint.address)
                            }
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
    watchpoints: &BTreeMap<WatchpointId, super::WatchRecord>,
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

pub(super) fn sync_interpreted_movers<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
        .collecting
        .retain(|collection| {
            !collection.returned
                && watched.contains(&(debug_thread_id(collection.thread), collection.runtime))
        });
    let returns = inferior
        .traps
        .interpreted_moves
        .collecting
        .iter()
        .map(|collection| collection.returns_to)
        .collect::<BTreeSet<_>>();
    let planted = inferior.traps.interpreted_moves.planted();
    let needed = collectors
        .keys()
        .chain(replacers.keys())
        .chain(&returns)
        .copied()
        .collect::<BTreeSet<_>>();

    for &address in planted.difference(&needed) {
        remove_breakpoint_owner_from(
            &ctrl.ptrace,
            inferior,
            address,
            BreakpointOwner::InterpretedMove,
        )?;
        inferior.traps.interpreted_moves.forget(address);
    }

    let pid = inferior.memory_thread();
    for &address in needed.difference(&planted) {
        ctrl.ptrace.install_breakpoint(
            pid,
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::InterpretedMove,
        )?;
        if let Some(&runtime) = collectors.get(&address) {
            inferior
                .traps
                .interpreted_moves
                .collectors
                .insert(address, runtime);
        } else if let Some(&replacer) = replacers.get(&address) {
            inferior
                .traps
                .interpreted_moves
                .replacers
                .insert(address, replacer);
        } else {
            inferior.traps.interpreted_moves.returns.insert(address);
        }
    }

    inferior.traps.interpreted_moves.collectors = collectors;
    inferior.traps.interpreted_moves.replacers = replacers;
    inferior.traps.interpreted_moves.returns = returns;
    Ok(())
}
pub(super) fn note_interpreted_move<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let moves = &inferior.traps.interpreted_moves;
    let thread = debug_thread_id(pid);
    let watched = watched_threads(inferior);

    if let Some(&runtime) = moves.collectors.get(&address) {
        if !watched.contains(&(thread, runtime)) {
            return Ok(());
        }
        let registers = ctrl.ptrace.registers(pid)?;
        let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
        let returns_to = pending.returns_to;
        record!("a collection begins on {pid}, returning to {returns_to}");
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior
            .traps
            .interpreted_moves
            .collecting
            .push(Collection {
                thread: pid,
                runtime,
                returns_to,
                stack: pending.stack,
                places: None,
                returned: false,
            });
        return queue_interpreted_follow(ctrl);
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
        return queue_interpreted_follow(ctrl);
    }

    if !moves.returns.contains(&address) {
        return Ok(());
    }
    let registers = ctrl.ptrace.registers(pid)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(collection) =
        inferior
            .traps
            .interpreted_moves
            .collecting
            .iter_mut()
            .find(|collection| {
                collection.thread == pid
                    && collection.returns_to == address
                    && collection.stack == registers.stack_pointer()
                    && !collection.returned
            })
    {
        record!("the collection on {pid} returned");
        collection.returned = true;
        return queue_interpreted_follow(ctrl);
    }

    Ok(())
}
fn queue_interpreted_follow<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::internal_stops::queue_internal_edit(ctrl, Edit::FollowInterpreted)
}
pub(super) fn follow_interpreted<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
    #[cfg_attr(
        not(debug_assertions),
        expect(unused_variables, reason = "only recorded")
    )]
    if let Err(error) = try_follow_interpreted(ctrl) {
        record!("interpreted watches could not follow their objects: {error}");
        let collecting = ctrl.session.inferior().map_or_else(Vec::new, |inferior| {
            inferior
                .traps
                .interpreted_moves
                .collecting
                .iter()
                .map(|collection| (debug_thread_id(collection.thread), collection.runtime))
                .collect()
        });
        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        if let Err(error) = end_interpreted_watches(
            ctrl,
            |scope| matches!(scope, WatchScope::Interpreted { thread, runtime, .. } if collecting.contains(&(*thread, *runtime))),
            WatchpointInvalidation::ObjectMoved,
        ) {
            record!("interpreted watches could not be ended: {error}");
        }
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "one pass sets aside, places, and ends each watch"
)]
fn try_follow_interpreted<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let mut ended = Vec::new();
    note_replaced_frames(ctrl, &mut ended)?;
    note_collection_places(ctrl, &mut ended)?;

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let mut plan = inferior.traps.watch.plan.clone();
    let mut placed = BTreeMap::new();
    for collection in &inferior.traps.interpreted_moves.collecting {
        let Some(noted) = &collection.places else {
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
            let Some(bound) = crate::inspect::runtimes::runtimes(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
            )
            .into_iter()
            .find(|bound| bound.id == collection.runtime) else {
                ended.push((id, WatchpointInvalidation::ObjectMoved));
                continue;
            };
            let found = crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                collection.thread,
                |stop| {
                    bound
                        .model
                        .jit_code()
                        .ok_or_else(|| {
                            std::sync::Arc::<str>::from(
                                "the runtime moves no interpreted frame's objects",
                            )
                        })?
                        .interpreted_placed(stop, frame, place)
                },
            );
            let watch = match found {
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
            let access = super::watchpoints::slot_access(record.watchpoint.access);
            let next = debug_registers::split_range(watch.address.get(), watch.byte_size)
                .ok()
                .and_then(|chunks| {
                    if !record.watchpoint.enabled {
                        return Some((None, chunks));
                    }
                    plan.with_watchpoint(id, &chunks, access)
                        .ok()
                        .map(|next| (Some(next), chunks))
                });
            match next {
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

    super::watchpoints::arm_all_threads(ctrl, plan)?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior
        .traps
        .interpreted_moves
        .collecting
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
            moved = true;
        }
        record.watchpoint.address = watch.address;
        record.watchpoint.coverage = chunks
            .iter()
            .map(|chunk| AddressRange {
                start: VirtualAddress::new(chunk.address),
                end: VirtualAddress::new(chunk.end()),
            })
            .collect::<Vec<_>>()
            .into();
        record.code = Some(watch.code);
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let observed = placed
        .keys()
        .filter_map(|id| {
            inferior
                .traps
                .watch
                .watchpoints
                .get(id)
                .map(|record| (*id, record))
        })
        .map(|(id, record)| {
            super::watchpoints::observe_record(ctrl, record).map(|observed| (id, observed))
        })
        .collect::<Result<Vec<_>>>()?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for (id, (bytes, value)) in observed {
        if let Some(record) = inferior.traps.watch.watchpoints.get_mut(&id) {
            record.observed = bytes;
            record.value = value;
        }
    }

    if moved {
        super::watchpoints::publish_watchpoints_changed(ctrl);
    }

    let invalidated = {
        let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
        ended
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
            .collect::<Vec<_>>()
    };
    super::watchpoints::remove_invalidated_watchpoints(ctrl, invalidated)?;
    sync_interpreted_movers(ctrl)
}
fn note_replaced_frames<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    ended: &mut Vec<(WatchpointId, WatchpointInvalidation)>,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let replacing = std::mem::take(&mut inferior.traps.interpreted_moves.replacing);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    for (thread, runtime, frame) in replacing {
        let Some(bound) =
            crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
                .into_iter()
                .find(|bound| bound.id == runtime)
        else {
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
            let place = crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                reader,
                |stop| {
                    bound
                        .model
                        .jit_code()
                        .ok_or_else(|| {
                            std::sync::Arc::<str>::from(
                                "the runtime moves no interpreted frame's objects",
                            )
                        })?
                        .interpreted_place(stop, frame, record.watchpoint.address)
                },
            );
            if matches!(place, Ok(InterpretedPlace::Frame(_))) {
                ended.push((id, WatchpointInvalidation::FrameReplaced));
            }
        }
    }
    Ok(())
}
fn note_collection_places<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    ended: &mut Vec<(WatchpointId, WatchpointInvalidation)>,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let mut noted = Vec::new();
    for (index, collection) in inferior
        .traps
        .interpreted_moves
        .collecting
        .iter()
        .enumerate()
    {
        if collection.places.is_some() {
            continue;
        }
        let Some(bound) =
            crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
                .into_iter()
                .find(|bound| bound.id == collection.runtime)
        else {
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
                || runtime != collection.runtime
                || ended.iter().any(|(ending, _)| *ending == id)
            {
                continue;
            }
            if matches!(
                super::watchpoints::interpreted_watch_live(ctrl, inferior, record, false)?,
                Some(false)
            ) {
                ended.push((id, WatchpointInvalidation::ScopeExited));
                continue;
            }
            let place = crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                collection.thread,
                |stop| {
                    bound
                        .model
                        .jit_code()
                        .ok_or_else(|| {
                            std::sync::Arc::<str>::from(
                                "the runtime moves no interpreted frame's objects",
                            )
                        })?
                        .interpreted_place(stop, frame, record.watchpoint.address)
                },
            );
            match place {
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
        if let Some(collection) = inferior.traps.interpreted_moves.collecting.get_mut(index) {
            collection.places = Some(places);
        }
    }
    Ok(())
}
fn end_interpreted_watches<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    ending: impl Fn(&WatchScope) -> bool,
    reason: WatchpointInvalidation,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.traps.interpreted_moves.collecting.clear();
    let invalidated = inferior
        .traps
        .watch
        .watchpoints
        .values()
        .filter(|record| ending(&record.watchpoint.scope))
        .map(|record| InvalidatedWatchpoint {
            watchpoint: record.watchpoint.clone(),
            reason,
        })
        .collect::<Vec<_>>();
    super::watchpoints::remove_invalidated_watchpoints(ctrl, invalidated)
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
