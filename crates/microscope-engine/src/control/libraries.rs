use std::sync::Arc;

use crate::protocol::BreakpointSpec;
use crate::{BreakpointLocation, Error, Result, VirtualAddress};

use super::breakpoints::{remove_breakpoint_owner_from, runtime_breakpoint_address};
use super::{BreakpointOwner, Controller, Edit, Inferior};
use crate::target::traits::LiveTraceOps;

const LOADER_HOOK: &str = "_dl_debug_state";

fn is_script_breakpoint_spec(spec: &BreakpointSpec, has_python_runtime: bool) -> bool {
    let is_script_ext = |path: &std::path::Path| {
        path.extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| {
                microscope_lang_node::JAVASCRIPT_EXTENSIONS
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
                    || (has_python_runtime
                        && matches!(ext.to_ascii_lowercase().as_str(), "py" | "pyw" | "pyi"))
            })
    };
    match spec {
        BreakpointSpec::Source { path, .. } | BreakpointSpec::FileFunction { path, .. } => {
            is_script_ext(path)
        }
        BreakpointSpec::Function(name) => {
            name.starts_with("js:") || (has_python_runtime && name.starts_with("py:"))
        }
        BreakpointSpec::Address(_) => false,
    }
}

fn needs_loader_breakpoint<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };
    if inferior.unfollowed_exec.is_some() || inferior.observer {
        return false;
    }
    // Launched processes carry `PTRACE_O_EXITKILL` and exit with the debugger, so
    // keeping `_dl_debug_state` armed cannot orphan a software trap.
    if inferior.origin != super::InferiorOrigin::Attached {
        return true;
    }
    // Arm `_dl_debug_state` while an attached runtime agent is still waiting to
    // `dlopen` its companion library, then disarm it once the library is loaded
    // so debugger `SIGKILL` never leaves an orphaned `0xCC` in `ld-linux.so`.
    if inferior
        .runtimes
        .agents
        .values()
        .any(super::runtime_agents::Installation::needs_loader_hook)
    {
        return true;
    }
    let has_python_runtime =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .iter()
            .any(|runtime| runtime.model.agent().is_some());
    // Attached processes (`!exit_kill`) must survive debugger `SIGKILL` without
    // hitting an orphaned `0xCC` on subsequent `dlopen` / DNS lookups. Arm
    // `_dl_debug_state` only while an enabled native breakpoint could resolve
    // in a future shared library.
    ctrl.traps.breakpoints.iter().any(|bp| {
        if !bp.enabled || matches!(bp.spec, BreakpointSpec::Address(_)) {
            return false;
        }
        if !bp.locations.is_empty() {
            return bp
                .locations
                .iter()
                .any(|loc| !matches!(loc.location, BreakpointLocation::Managed(_)));
        }
        !is_script_breakpoint_spec(&bp.spec, has_python_runtime)
    })
}

pub(super) fn sync_loader_breakpoint<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let needed = needs_loader_breakpoint(ctrl);
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };
    if !needed {
        if let Some(address) = inferior.traps.loader_site {
            let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
            remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, BreakpointOwner::Loader)?;
            inferior.traps.loader_site = None;
        }
        return Ok(());
    }
    if inferior.traps.loader_site.is_some() {
        return Ok(());
    }

    let Some(address) = ctrl.ptrace.loader_hook_address(inferior.tgid).or_else(|| {
        ctrl.modules
            .loaded
            .values()
            .filter(|module| module.loaded.id != ctrl.modules.main.id)
            .find_map(|module| {
                let symbol = module.image.symbol_named(LOADER_HOOK).ok()?;
                module.loaded.virtual_address(symbol.address()).ok()
            })
    }) else {
        return Ok(());
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let pid = inferior.memory_thread();
    ctrl.ptrace.install_breakpoint(
        pid,
        &mut inferior.traps.breakpoints,
        address,
        BreakpointOwner::Loader,
    )?;
    inferior.traps.loader_site = Some(address);
    Ok(())
}
pub(super) fn is_loader_site<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> bool {
    ctrl.session
        .inferior()
        .is_some_and(|inferior| inferior.traps.loader_site == Some(address))
}
pub(super) fn queue_module_refresh<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::internal_stops::queue_internal_edit(ctrl, Edit::RefreshModules)
}
pub(crate) fn refresh_libraries<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let phase = crate::span!("modules");
    let refresh = super::modules::refresh_modules(ctrl)?;
    drop(phase);
    sync_loader_breakpoint(ctrl)?;
    super::language_exceptions::sync_runtime_hooks(ctrl)?;
    super::stack_watches::sync_stack_movers(ctrl)?;
    super::interpreted_watches::sync_interpreted_movers(ctrl)?;
    super::inspector::sync_inspector_hooks(ctrl)?;
    let has_pending_indirect = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| !inferior.steps.indirect.planted().is_empty());
    let locations_changed = if refresh.changed || has_pending_indirect {
        super::indirect::learn_from_got(ctrl, None);
        super::indirect::sync_resolvers(ctrl)?;
        reresolve_breakpoints(ctrl, refresh.lost_locations)?
    } else {
        false
    };
    super::runtime_agents::arm_new_agents(ctrl);
    let arming_changed = super::managed::sync_runtime_arming(ctrl);
    sync_loader_breakpoint(ctrl)?;

    if locations_changed || arming_changed {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
    Ok(())
}
#[must_use = "publish changed locations after arming them"]
fn reresolve_breakpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    mut changed: bool,
) -> Result<bool> {
    for index in 0..ctrl.traps.breakpoints.len() {
        let Some(breakpoint) = ctrl.traps.breakpoints.get(index) else {
            break;
        };

        if !breakpoint.enabled || matches!(breakpoint.spec, BreakpointSpec::Address(_)) {
            continue;
        }

        let resolved = super::breakpoints::resolve_breakpoint(
            ctrl,
            breakpoint.id,
            breakpoint.spec.clone(),
            true,
        )
        .map_or_else(|_| Arc::from([]), |resolved| resolved.locations);
        if resolved == breakpoint.locations {
            continue;
        }

        let id = breakpoint.id;
        let owner = BreakpointOwner::User(id);
        let listed = ctrl
            .traps
            .breakpoints
            .get_mut(index)
            .ok_or_else(|| Error::internal("a re-resolved breakpoint stays listed"))?;
        let previous = std::mem::replace(&mut listed.locations, Arc::clone(&resolved));
        changed = true;
        let Some(inferior) = ctrl.session.inferior_mut() else {
            continue;
        };

        for location in previous
            .iter()
            .filter(|location| !resolved.contains(location))
        {
            if let BreakpointLocation::Managed(managed) = &location.location {
                inferior.traps.managed.release(managed, id);
                continue;
            }

            let Some(address) = runtime_breakpoint_address(inferior, &location.location)? else {
                continue;
            };

            if location
                .library
                .is_some_and(|library| !ctrl.modules.loaded.contains_key(&library))
            {
                forget_owner(inferior, address, owner)?;
            } else {
                remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, owner)?;
            }
        }

        for location in resolved
            .iter()
            .filter(|location| !previous.contains(location))
        {
            if let BreakpointLocation::Managed(managed) = &location.location {
                inferior.traps.managed.own(managed, id);
                continue;
            }

            let Some(address) = runtime_breakpoint_address(inferior, &location.location)? else {
                continue;
            };
            let pid = inferior.memory_thread();
            ctrl.ptrace
                .install_breakpoint(pid, &mut inferior.traps.breakpoints, address, owner)?;
        }
    }

    Ok(changed)
}

pub(super) fn drop_library_locations<P: crate::target::traits::TargetRead>(
    ctrl: &mut Controller<P>,
) -> bool {
    let mut changed = false;
    for breakpoint in &mut ctrl.traps.breakpoints {
        if breakpoint
            .locations
            .iter()
            .any(|location| location.library.is_some())
        {
            breakpoint.locations = breakpoint
                .locations
                .iter()
                .filter(|location| location.library.is_none())
                .cloned()
                .collect();
            changed = true;
        }
    }

    changed
}

fn forget_owner(
    inferior: &mut Inferior,
    address: VirtualAddress,
    owner: BreakpointOwner,
) -> Result<()> {
    let Some(site) = inferior.traps.breakpoints.get_mut(&address) else {
        return Ok(());
    };

    site.owners.remove(&owner);
    if site.owners.is_empty() {
        let saved = site.saved;
        inferior.traps.breakpoints.remove(&address);
        super::breakpoints::forget_removed_site(inferior, address, saved)?;
    }

    Ok(())
}
