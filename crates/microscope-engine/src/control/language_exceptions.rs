//! Synchronizes runtime-owned exception and internal hook breakpoints (such as
//! panic/throw hooks and interpreter agent entry/report hooks) and selects the
//! user frame to blame when a hook stops execution.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::{ExceptionStops, LanguageException, StopReason};
use crate::runtime_model::{HookEvent, HookPlace, RuntimeHook};
use crate::{Error, LanguageExceptionKind, Result, RuntimeId, VirtualAddress};

use super::breakpoints::remove_breakpoint_owner_from;
use super::frames::StackRoot;
use super::{BreakpointOwner, Controller, debug_thread_id};
use crate::target::traits::{LiveTraceOps, TargetRead};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HookSite {
    runtime: RuntimeId,
    purpose: HookPurpose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookPurpose {
    Exception(RuntimeHook),

    Internal(HookPlace),
}

pub(super) fn set_exception_stops<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stops: ExceptionStops,
) -> Result<ExceptionStops> {
    let previous = std::mem::replace(&mut ctrl.runtimes.exception_stops, stops);
    if super::internal_stops::sites_live(ctrl) {
        sync_runtime_hooks(ctrl)?;
        if previous != ctrl.runtimes.exception_stops {
            super::managed::rearm_reporting_runtimes(ctrl);
        }
    }

    Ok(previous)
}
pub(super) fn sync_runtime_hooks<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    let runtimes =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior));
    ctrl.traps.signals.set_runtime_handled(
        runtimes
            .iter()
            .flat_map(|runtime| runtime.model.signals().handled.iter().copied()),
    );
    if inferior.observer {
        return Ok(());
    }
    let stops = ctrl.runtimes.exception_stops.clone();
    let wanted = runtimes
        .iter()
        .flat_map(|runtime| {
            let exceptions = runtime
                .model
                .hooks()
                .iter()
                .filter(|hook| stops.stops(hook.filter.id))
                .filter_map(|hook| {
                    let address = runtime.module.virtual_address(hook.address).ok()?;
                    Some((address, HookPurpose::Exception(*hook)))
                });
            let internal = runtime
                .model
                .agent()
                .map_or(&[][..], crate::runtime_model::RuntimeAgent::internal_hooks)
                .iter()
                .copied()
                .chain(super::runtime_agents::agent_entry_hooks(ctrl, runtime))
                .flat_map(|hook| {
                    let addresses = match hook {
                        HookPlace::Own(address) => runtime
                            .module
                            .virtual_address(address)
                            .ok()
                            .into_iter()
                            .collect(),
                        HookPlace::Companion(name) => {
                            exported_functions(ctrl, inferior, runtime.id, name)
                        }
                    };
                    addresses
                        .into_iter()
                        .map(move |address| (address, HookPurpose::Internal(hook)))
                });

            exceptions.chain(internal).map(|(address, purpose)| {
                (
                    address,
                    HookSite {
                        runtime: runtime.id,
                        purpose,
                    },
                )
            })
        })
        .collect::<BTreeMap<_, _>>();

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let stale = inferior
        .runtimes
        .hooks
        .iter()
        .filter(|(address, site)| wanted.get(address) != Some(site))
        .map(|(address, _)| *address)
        .collect::<Vec<_>>();

    for address in stale {
        remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, BreakpointOwner::Runtime)?;
        inferior.runtimes.hooks.remove(&address);
    }

    let pid = inferior.memory_thread();

    for (address, site) in wanted {
        if inferior.runtimes.hooks.contains_key(&address) {
            continue;
        }

        ctrl.ptrace.install_breakpoint(
            pid,
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::Runtime,
        )?;
        inferior.runtimes.hooks.insert(address, site);
    }

    Ok(())
}
fn exported_functions<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    inferior: &super::Inferior,
    runtime: RuntimeId,
    name: &str,
) -> Vec<VirtualAddress> {
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .filter_map(|(module, image)| {
            if !super::runtime_agents::agent_companion_matches(inferior, runtime, image) {
                return None;
            }
            let symbol = image
                .symbols_named(name)
                .find(|symbol| symbol.exported() && symbol.kind() == crate::SymbolKind::Function)?;
            module.virtual_address(symbol.address()).ok()
        })
        .collect()
}
pub(super) fn runtime_hook_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Option<StopReason> {
    let inferior = ctrl.session.inferior()?;
    let site = *inferior.runtimes.hooks.get(&address)?;

    match site.purpose {
        HookPurpose::Exception(hook) => {
            let kind = hook.filter.kind;
            if !ctrl.runtimes.exception_stops.stops(hook.filter.id) {
                return None;
            }

            let (message, value) =
                match read_hook(ctrl, pid, site.runtime, |model, stop, registers| {
                    model.exception(stop, hook.address, registers)
                }) {
                    Ok(report) => (report.message, report.value),
                    Err(reason) => (
                        format!("{}; its message is unreadable: {reason}", describe(kind)).into(),
                        None,
                    ),
                };

            Some(StopReason::LanguageException(LanguageException {
                kind,
                message,
                value,
            }))
        }
        HookPurpose::Internal(hook) => internal_hook_stop(ctrl, pid, site.runtime, hook),
    }
}

fn internal_hook_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    hook: HookPlace,
) -> Option<StopReason> {
    use super::{assignments, runtime_agents, runtime_steps};

    let event = read_hook(ctrl, pid, runtime, |model, stop, registers| {
        model
            .agent()
            .ok_or_else(|| Arc::<str>::from("the runtime has no internal hooks"))?
            .hook_event(stop, hook, registers)
    });

    match event {
        Ok(HookEvent::Continue) => None,
        Ok(HookEvent::AgentEntry) => runtime_agents::agent_entry(ctrl, runtime)
            .err()
            .map(|description| StopReason::RuntimeEvent { description }),
        Ok(HookEvent::Armed { generation }) => {
            runtime_agents::queue_agent_report(ctrl, runtime, generation, None)
                .err()
                .map(|description| StopReason::RuntimeEvent { description })
        }
        Ok(HookEvent::AgentFailed {
            generation,
            description,
        }) => match runtime_agents::queue_agent_report(
            ctrl,
            runtime,
            generation,
            Some(Arc::clone(&description)),
        ) {
            Ok(true) => Some(StopReason::RuntimeEvent { description }),
            Ok(false) => None,
            Err(cleanup) => Some(StopReason::RuntimeEvent {
                description: format!("{description}; source cleanup failed: {cleanup}").into(),
            }),
        },
        Ok(HookEvent::Exception { filter, report }) => ctrl
            .runtimes
            .exception_stops
            .stops(filter.id)
            .then_some(StopReason::LanguageException(LanguageException {
                kind: filter.kind,
                message: report.message,
                value: report.value,
            })),
        Ok(HookEvent::Breakpoint { numbers }) => managed_hit(ctrl, pid, runtime, &numbers),
        Ok(HookEvent::ManagedHits(hits)) => managed_evaluated_hits(ctrl, pid, runtime, &hits),
        Ok(HookEvent::LogBatch(entries)) => {
            managed_log_batch(ctrl, pid, runtime, &entries);
            None
        }
        Ok(HookEvent::Bindings(entries)) => {
            managed_bindings(ctrl, runtime, &entries);
            None
        }
        Ok(HookEvent::Paused) => ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.runtimes.agent_pause.take())
            .map(|_| StopReason::Pause),
        Ok(HookEvent::StepEnded { number, returned }) => {
            runtime_steps::runtime_step_end(ctrl, pid, runtime, number, None, returned)
        }
        Ok(HookEvent::StepIncomplete {
            number,
            description,
        }) => runtime_steps::runtime_step_end(ctrl, pid, runtime, number, Some(description), None),
        Ok(HookEvent::Assigned { number, failure }) => {
            assignments::runtime_assignment_end(ctrl, pid, runtime, number, failure)
        }
        Ok(HookEvent::Evaluated { number, result }) => {
            super::eval_call::runtime_eval_end(ctrl, pid, runtime, number, result)
        }
        Ok(HookEvent::StepCalls { number, target }) => {
            let _ = runtime_steps::step_into_native(ctrl, pid, runtime, number, target);
            None
        }
        Err(description) => Some(StopReason::RuntimeEvent { description }),
    }
}
pub(super) fn native_paused_interpreted_frame<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: crate::protocol::StopId,
    pid: Pid,
) -> Option<crate::StackFrameId> {
    let inferior = ctrl.session.inferior()?;
    let agent_modules: Vec<crate::ModuleId> =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter(|bound| bound.model.agent().is_some())
            .map(|bound| bound.module.id)
            .collect();
    if agent_modules.is_empty() {
        return None;
    }
    let trace =
        crate::inspect::frames::backtrace(&ctrl.target_view(), stop_id, &StackRoot::of_thread(pid))
            .ok()?;
    let first = trace.frames.first()?;
    if matches!(first.kind, crate::FrameKind::Interpreted { .. }) {
        return None;
    }
    let in_runtime = first
        .module
        .is_some_and(|module| agent_modules.contains(&module));
    if !in_runtime && first.role == crate::CodeRole::Ordinary && first.source.is_some() {
        return None;
    }
    trace
        .frames
        .iter()
        .find(|candidate| {
            matches!(candidate.kind, crate::FrameKind::Interpreted { .. })
                && crate::inspect::frames::has_source(candidate.role)
        })
        .map(|candidate| candidate.id)
}

pub(super) fn select_frame_id<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    frame: crate::StackFrameId,
) {
    if let Some(stop) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.stop_mut())
    {
        let context = crate::ExecutionContext::Thread(debug_thread_id(pid));
        stop.selected_frames.insert(context, frame);
    }
}

pub(super) fn reported_frame<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: crate::protocol::StopId,
    pid: Pid,
) -> Option<crate::StackFrameId> {
    let inferior = ctrl.session.inferior()?;
    if !super::inspector::pauses::inspector_holds(ctrl, debug_thread_id(pid)) {
        agent_hook(ctrl, pid)?;
    }
    let trace =
        crate::inspect::frames::backtrace(&ctrl.target_view(), stop_id, &StackRoot::of_thread(pid))
            .ok()?;

    blamed_frame(ctrl, inferior, &trace)
}
pub(super) fn is_nop_companion_hook<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> bool {
    let arch = ctrl.ptrace.target().architecture;
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };
    let is_companion =
        inferior.runtimes.hooks.get(&address).is_some_and(|site| {
            matches!(site.purpose, HookPurpose::Internal(HookPlace::Companion(_)))
        });
    if !is_companion {
        return false;
    }
    inferior
        .traps
        .breakpoints
        .get(&address)
        .is_some_and(|site| {
            site.saved.is_nop(arch)
                && site.owners.len() == 1
                && site.owners.contains(&BreakpointOwner::Runtime)
        })
}

/// Whether a Rust panic stops the program by itself.
pub(super) fn stops_at_rust_panics(inferior: &super::Inferior) -> bool {
    inferior.runtimes.hooks.values().any(
        |site| matches!(site.purpose, HookPurpose::Exception(hook) if hook.filter.id == "rust-panic"),
    )
}

fn hook_site_at(
    inferior: &super::Inferior,
    arch: crate::Architecture,
    pc: VirtualAddress,
) -> Option<&HookSite> {
    if let Some(site) = inferior.runtimes.hooks.get(&pc) {
        return Some(site);
    }
    let trap_len = crate::arch::SavedTrap::trap_for(arch).len_u64();
    let prev = VirtualAddress::new(pc.get().checked_sub(trap_len)?);
    let site = inferior.runtimes.hooks.get(&prev)?;
    let is_nop_companion = matches!(site.purpose, HookPurpose::Internal(HookPlace::Companion(_)))
        && inferior
            .traps
            .breakpoints
            .get(&prev)
            .is_some_and(|bp| bp.saved.is_nop(arch));
    is_nop_companion.then_some(site)
}

pub(super) fn agent_hook<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Option<&HookSite> {
    let registers = ctrl.ptrace.registers(pid).ok()?;
    let inferior = ctrl.session.inferior()?;
    let arch = ctrl.ptrace.target().architecture;
    hook_site_at(inferior, arch, registers.program_counter())
        .filter(|site| matches!(site.purpose, HookPurpose::Internal(HookPlace::Companion(_))))
}
pub(super) fn at_agent_hook<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
) -> bool {
    agent_hook(ctrl, pid).is_some_and(|site| site.runtime == runtime)
}
fn managed_hit<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    numbers: &[u64],
) -> Option<StopReason> {
    let managed = &ctrl.session.inferior()?.traps.managed;
    let owners: BTreeSet<_> = numbers
        .iter()
        .filter_map(|&number| managed.site(runtime, number))
        .map(|(_, owner)| owner)
        .collect();
    if owners.is_empty() {
        return None;
    }
    let hits = super::breakpoints::judge_hits(ctrl, pid, &owners, None);

    (!hits.is_empty()).then_some(StopReason::Breakpoint {
        address: None,
        hits,
    })
}

fn managed_evaluated_hits<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    reports: &[crate::runtime_model::ManagedHitReport],
) -> Option<StopReason> {
    let resolved: Vec<_> = {
        let managed = &ctrl.session.inferior()?.traps.managed;
        reports
            .iter()
            .filter_map(|report| {
                let (_, owner) = managed.site(runtime, report.number)?;
                Some((owner, report.hit_count, report.condition_error.clone()))
            })
            .collect()
    };
    if resolved.is_empty() {
        return None;
    }

    let mut hits = Vec::new();
    for (bp_id, hit_count, cond_error) in resolved {
        if let Some(bp) = ctrl.traps.breakpoints.iter_mut().find(|bp| bp.id == bp_id) {
            bp.hit_count = hit_count;
        }
        if let Some(error) = cond_error {
            super::breakpoints::publish_hit_event(ctrl, pid, |revision, process_id, thread_id| {
                crate::protocol::DebuggerEvent::ConditionFailed {
                    revision,
                    process_id,
                    thread_id,
                    owner: crate::protocol::ConditionOwner::Breakpoint(bp_id),
                    error,
                }
            });
        }
        hits.push(crate::protocol::BreakpointHit {
            breakpoint: bp_id,
            hit_count,
        });
    }
    hits.sort_unstable_by_key(|hit| hit.breakpoint);
    (!hits.is_empty()).then_some(StopReason::Breakpoint {
        address: None,
        hits: hits.into(),
    })
}

fn managed_bindings<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    entries: &[crate::runtime_model::ManagedBindingReport],
) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    let mut changed = false;
    for entry in entries {
        let binding = if entry.bound {
            super::managed::ManagedBinding::Bound { line: entry.line }
        } else {
            super::managed::ManagedBinding::Unbound {
                reason: entry
                    .reason
                    .clone()
                    .unwrap_or_else(|| Arc::from("no executable code at this location")),
            }
        };
        changed |= inferior
            .traps
            .managed
            .set_binding(runtime, entry.number, binding);
    }
    if changed {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
}

fn managed_log_batch<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    entries: &[crate::runtime_model::ManagedLogEntry],
) {
    let resolved: Vec<_> = {
        let Some(inferior) = ctrl.session.inferior() else {
            return;
        };
        entries
            .iter()
            .filter_map(|entry| {
                let (_, owner) = inferior.traps.managed.site(runtime, entry.number)?;
                Some((owner, entry.hit_count, entry.parts.clone()))
            })
            .collect()
    };
    for (bp_id, hit_count, raw_parts) in resolved {
        if let Some(bp) = ctrl.traps.breakpoints.iter_mut().find(|bp| bp.id == bp_id) {
            bp.hit_count = hit_count;
        }
        let parts: Arc<[crate::LogPart]> = raw_parts
            .into_iter()
            .map(|part| match part {
                crate::runtime_model::ManagedLogPart::Text(text) => crate::LogPart::Text(text),
                crate::runtime_model::ManagedLogPart::Integer { expression, value } => {
                    crate::Expression::parse(&expression).map_or_else(
                        |_| crate::LogPart::Text(value.to_string().into()),
                        |expr| crate::LogPart::Value {
                            expression: expr,
                            type_info: Some(crate::TypeInfo {
                                reference: crate::TypeReference {
                                    image: crate::ModuleImageId::new(0),
                                    id: crate::TypeId::new(0),
                                },
                                name: "int".into(),
                                byte_size: Some(8),
                                kind: crate::TypeKind::Base(crate::BaseType {
                                    name: "int".into(),
                                    base_name: "int".into(),
                                    encoding: crate::BaseTypeEncoding::Signed,
                                    byte_size: 8,
                                    bit_size: None,
                                }),
                                identity: None,
                            }),
                            state: crate::VariableState::Available {
                                source: crate::VariableValueSource::Computed,
                                raw: None,
                                value: crate::VariableValue::Scalar(crate::ScalarValue::Signed(
                                    i128::from(value),
                                )),
                                dereference: crate::DereferenceState::NotApplicable,
                                children: crate::ValueChildren::NotApplicable,
                                text: None,
                                presentation: None,
                            },
                        },
                    )
                }
                crate::runtime_model::ManagedLogPart::Value { value, .. } => {
                    crate::LogPart::Text(value)
                }
                crate::runtime_model::ManagedLogPart::Error { expression, error } => {
                    match crate::Expression::parse(&expression) {
                        Ok(expr) => crate::LogPart::Error {
                            expression: expr,
                            error,
                        },
                        Err(_) => crate::LogPart::Text(format!("<{expression}: {error}>").into()),
                    }
                }
            })
            .collect();
        super::breakpoints::publish_hit_event(ctrl, pid, |revision, process_id, thread_id| {
            crate::protocol::DebuggerEvent::LogMessage {
                revision,
                process_id,
                thread_id,
                breakpoint: bp_id,
                parts,
            }
        });
    }
}
pub(super) fn read_hook<P: LiveTraceOps, T>(
    ctrl: &Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    read: impl FnOnce(
        &dyn crate::runtime_model::RuntimeModel,
        &dyn crate::runtime_model::RuntimeStop,
        &crate::unwind::RegisterFile,
    ) -> std::result::Result<T, Arc<str>>,
) -> std::result::Result<T, Arc<str>> {
    let inferior = ctrl
        .session
        .inferior()
        .ok_or_else(|| Arc::<str>::from("the process is gone"))?;
    let runtime =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or_else(|| Arc::<str>::from("the runtime is no longer loaded"))?;
    let registers = ctrl
        .ptrace
        .registers(pid)
        .map_err(|error| Arc::<str>::from(error.to_string()))?;
    let registers = registers.register_file();

    crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &runtime,
        pid,
        |stop| read(runtime.model.as_ref(), stop, &registers),
    )
}
pub(super) fn select_interpreted_frame<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    frame: crate::VirtualAddress,
) {
    let Some(stop) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.stop())
    else {
        return;
    };
    let (stop_id, context) = (stop.id, stop.selected);
    let Ok(trace) =
        crate::inspect::frames::backtrace(&ctrl.target_view(), stop_id, &StackRoot::of_thread(pid))
    else {
        return;
    };

    let Some(id) = trace
        .frames
        .iter()
        .find(|candidate| candidate.kind == crate::FrameKind::Interpreted { frame })
        .map(|candidate| candidate.id)
    else {
        return;
    };

    if let Some(stop) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.stop_mut())
    {
        stop.selected_frames.insert(context, id);
    }
}
pub(super) fn select_blamed_frame<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };

    let Some(stop) = inferior.run.stop() else {
        return;
    };

    let (stop_id, context) = (stop.id, stop.selected);
    let Ok(trace) =
        crate::inspect::frames::backtrace(&ctrl.target_view(), stop_id, &StackRoot::of_thread(pid))
    else {
        return;
    };

    let Some(frame) = blamed_frame(ctrl, inferior, &trace) else {
        return;
    };

    debug_assert_eq!(
        context,
        crate::ExecutionContext::Thread(debug_thread_id(pid))
    );
    if let Some(stop) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.stop_mut())
    {
        stop.selected_frames.insert(context, frame);
    }
}

pub(super) fn blamed_frame<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &super::Inferior,
    trace: &crate::Backtrace,
) -> Option<crate::StackFrameId> {
    if let crate::ExecutionContext::Thread(thread) = trace.context
        && super::inspector::pauses::inspector_holds(ctrl, thread)
    {
        return trace
            .frames
            .iter()
            .find(|frame| super::inspector::is_script_frame(frame))
            .map(|frame| frame.id);
    }

    let arch = ctrl.ptrace.target().architecture;
    let hook = trace
        .frames
        .first()
        .and_then(|frame| hook_site_at(inferior, arch, frame.instruction?));

    if hook
        .is_some_and(|site| matches!(site.purpose, HookPurpose::Internal(HookPlace::Companion(_))))
        && let Some(frame) = trace.frames.iter().find(|frame| {
            matches!(frame.kind, crate::FrameKind::Interpreted { .. })
                && crate::inspect::frames::has_source(frame.role)
        })
    {
        return Some(frame.id);
    }

    let runtime = hook.and_then(|site| {
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|runtime| runtime.id == site.runtime)
    });
    let own = |frame: &crate::StackFrame| {
        let (Some(runtime), Some(module), Some(source)) = (&runtime, frame.module, &frame.source)
        else {
            return std_without_a_file(frame);
        };

        ctrl.modules
            .loaded
            .get(&module)
            .and_then(|module| module.image.source_file(source.file))
            .is_some_and(|file| runtime.model.own_source(&file.path))
    };

    trace
        .frames
        .iter()
        .find(|frame| frame.role == crate::CodeRole::Ordinary && !own(frame))
        .map(|frame| frame.id)
}

/// Newer builds of std have frames with a name and no file.
fn std_without_a_file(frame: &crate::StackFrame) -> bool {
    frame.source.is_none()
        && frame
            .symbol
            .as_ref()
            .and_then(|symbol| microscope_core::demangle::demangle(&symbol.name))
            .is_some_and(|name| crate::runtime_model::rust::standard_library_function(&name))
}

const fn describe(kind: LanguageExceptionKind) -> &'static str {
    match kind {
        LanguageExceptionKind::Raised => "an exception was raised",
        LanguageExceptionKind::Unhandled => "an exception was not handled",
        LanguageExceptionKind::Fatal => "the runtime failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_without_a_file_is_stds_by_its_name() {
        for (symbol, stds) in [
            ("_ZN4core6result13unwrap_failed17h0123456789abcdefE", true),
            ("_RNvNtCs3P5U86lA4ax_4core6result13unwrap_failed", true),
            ("_ZN4shop6result13unwrap_failed17h0123456789abcdefE", false),
            ("main", false),
        ] {
            let mut frame = crate::StackFrame::new(
                0,
                crate::FrameKind::Physical,
                None,
                VirtualAddress::new(0x1000),
            );
            assert!(!std_without_a_file(&frame));

            frame.symbol = Some(crate::SymbolLocation {
                symbol: crate::SymbolId::new(0),
                name: symbol.into(),
                kind: crate::SymbolKind::Function,
                offset: 0,
                provenance: crate::SymbolExtentProvenance::Declared,
            });
            assert_eq!(std_without_a_file(&frame), stds, "{symbol}");

            frame.source = Some(crate::SourceLocation {
                file: crate::SourceFileId::new(0),
                line: crate::LineNumber::new(1).expect("a line"),
                column: None,
            });
            assert!(!std_without_a_file(&frame), "{symbol} has a file");
        }
    }
}
