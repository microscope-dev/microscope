use std::sync::Arc;

use crate::protocol::BreakpointSpec;
use crate::{BreakpointLocation, Error, Result, VirtualAddress};

use super::breakpoints::{remove_breakpoint_owner_from, runtime_breakpoint_address};
use super::native::LinuxTraceOps;
use super::{BreakpointOwner, Controller, Edit, Inferior};

const LOADER_HOOK: &str = "_dl_debug_state";

fn ensure_loader_breakpoint<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    if inferior.traps.loader_site.is_some()
        || inferior.unfollowed_exec.is_some()
        || inferior.observer
    {
        return Ok(());
    }

    let Some(address) = ctrl
        .modules
        .loaded
        .values()
        .filter(|module| module.loaded.id != ctrl.modules.main.id)
        .find_map(|module| {
            let symbol = module.image.symbol_named(LOADER_HOOK).ok()?;
            module.loaded.virtual_address(symbol.address()).ok()
        })
    else {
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
pub(super) fn is_loader_site<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> bool {
    ctrl.session
        .inferior()
        .is_some_and(|inferior| inferior.traps.loader_site == Some(address))
}
pub(super) fn queue_module_refresh<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::internal_stops::queue_internal_edit(ctrl, Edit::RefreshModules)
}
pub(super) fn refresh_libraries<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let phase = crate::span!("modules");
    let lost_locations = super::modules::refresh_modules(ctrl)?;
    drop(phase);
    ensure_loader_breakpoint(ctrl)?;
    super::language_exceptions::sync_runtime_hooks(ctrl)?;
    super::stack_watches::sync_stack_movers(ctrl)?;
    super::interpreted_watches::sync_interpreted_movers(ctrl)?;
    super::indirect::learn_from_got(ctrl, None);
    super::indirect::sync_resolvers(ctrl)?;
    super::inspector::sync_inspector_hooks(ctrl)?;
    let locations_changed = reresolve_breakpoints(ctrl, lost_locations)?;
    super::runtime_agents::arm_new_agents(ctrl);
    let arming_changed = super::managed::sync_runtime_arming(ctrl);

    if locations_changed || arming_changed {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
    Ok(())
}
#[must_use = "publish changed locations after arming them"]
fn reresolve_breakpoints<P: LinuxTraceOps>(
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

pub(super) fn drop_library_locations<P: super::native::InspectionOps>(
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
        let original_byte = site.original_byte;
        inferior.traps.breakpoints.remove(&address);
        super::breakpoints::forget_removed_site(inferior, address, original_byte)?;
    }

    Ok(())
}
