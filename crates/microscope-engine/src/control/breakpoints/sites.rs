use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ThreadId as Pid;

use super::super::signals::Signal;

use crate::protocol::{Breakpoint, BreakpointSpec, ExecutionId, ResolvedBreakpointLocation};

use crate::{
    BreakpointLocation, Error, LineNumber, ManagedLocation, Result, TrapAddress, VirtualAddress,
};

use super::super::memory::{MemoryAccessError, holding_word, remove_site_owner};
use super::super::trap::{Lift, Trap, TrapEvent};
use super::super::{BreakpointOwner, Controller, Inferior, TargetError, backend_error};
use crate::target::traits::{ControlOps, LiveTraceOps, TargetRead, is_vanished_tracee};

pub fn remove_breakpoint_owner<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    address: VirtualAddress,
    owner: BreakpointOwner,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, owner)
}
pub fn cleanup_plan_breakpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    execution: ExecutionId,
) -> Result<()> {
    let owner = BreakpointOwner::Plan(execution);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(recorded) = inferior.traps.plan_sites.get(&execution) else {
        return Ok(());
    };

    let addresses = recorded
        .iter()
        .copied()
        .filter(|address| {
            inferior
                .traps
                .breakpoints
                .get(address)
                .is_some_and(|site| site.owners.contains(&owner))
        })
        .collect::<Vec<_>>();

    for address in addresses {
        remove_breakpoint_owner(ctrl, address, owner)?;
    }

    ctrl.session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .traps
        .plan_sites
        .remove(&execution);
    Ok(())
}
pub fn install_additional_plan_breakpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    execution: ExecutionId,
    addresses: &BTreeSet<VirtualAddress>,
) -> Result<()> {
    let owner = BreakpointOwner::Plan(execution);
    let new_addresses = {
        let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
        addresses
            .iter()
            .copied()
            .filter(|address| {
                inferior
                    .traps
                    .breakpoints
                    .get(address)
                    .is_none_or(|site| !site.owners.contains(&owner))
            })
            .collect::<Vec<_>>()
    };

    let mut installed = Vec::new();
    for address in new_addresses {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        if let Err(error) = install_plan_breakpoint(&ctrl.ptrace, inferior, address, execution) {
            if ctrl.lost_to_sigkill(&error) {
                return Err(error);
            }

            let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
            for address in installed.into_iter().rev() {
                if let Err(recovery) =
                    remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, owner)
                {
                    let _ = ctrl.ptrace.kill(inferior.tgid, Signal::SIGKILL);
                    return Err(backend_error(TargetError::ResumeRecovery {
                        cause: error.to_string(),
                        recovery: recovery.to_string(),
                    }));
                }
            }

            return Err(error);
        }

        installed.push(address);
    }

    Ok(())
}
pub fn restore_active_breakpoints<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };

    let lifted: Vec<_> = inferior
        .traps
        .breakpoints
        .iter()
        .filter(|(_, site)| site.trap == Trap::Lifted(Lift::Repair))
        .map(|(&address, _)| address)
        .collect();
    let pid = inferior.memory_thread();
    for address in lifted {
        ctrl.ptrace
            .reinstall_breakpoint(pid, &mut inferior.traps.breakpoints, address)?;
    }

    if let Some((pid, _)) = inferior.repairing() {
        inferior.trap_event(pid, TrapEvent::RepairHeld)?;
    }
    Ok(())
}
fn scrub_moved_sites<P: LiveTraceOps>(
    ptrace: &P,
    inferior: &Inferior,
    pid: Pid,
    moved: &[MovedCode],
) -> Result<Vec<VirtualAddress>> {
    let mut lost = Vec::new();
    for (&address, site) in &inferior.traps.breakpoints {
        let Some(destination) = moved
            .iter()
            .filter(|_| site.trap == Trap::Installed)
            .find_map(|code| code.destination(address))
        else {
            continue;
        };

        let arch = ptrace.target().architecture;
        if !site.saved.is_trap(arch) {
            ptrace.restore_trap_bytes(pid, destination, site.saved)?;
        }

        lost.push(address);
    }
    Ok(lost)
}

pub fn reconcile_sites<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    moved: &[MovedCode],
) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(false);
    };

    let pid = inferior.memory_thread();
    let mut lost = scrub_moved_sites(&ctrl.ptrace, inferior, pid, moved)?;

    let installed = inferior
        .traps
        .breakpoints
        .iter()
        .filter(|&(address, site)| site.trap == Trap::Installed && !lost.contains(address))
        .map(|(&address, site)| (address, site.saved))
        .collect::<Vec<_>>();

    let page = |address: VirtualAddress| address.get() / PAGE_BYTES;

    let arch = ctrl.ptrace.target().architecture;
    let trap = crate::arch::SavedTrap::trap_for(arch);
    let trap_len = trap.len_usize();
    let pages = installed.chunk_by(|(one, _), (other, _)| page(*one) == page(*other));
    for (sites, first, end) in pages.filter_map(site_span) {
        let block = usize::try_from(end - first)
            .ok()
            .and_then(|size| ctrl.ptrace.read_block(pid, first, size));
        for &(address, saved) in sites {
            let current = match &block {
                Some(bytes) => {
                    let offset = usize::try_from(address.get() - first).ok();
                    Some(
                        offset
                            .and_then(|o| bytes.get(o..o + trap_len))
                            .and_then(crate::arch::SavedTrap::from_slice)
                            .ok_or_else(|| {
                                Error::internal("a site lies within the block read over it")
                            })?,
                    )
                }
                None => memory_trap_bytes(&ctrl.ptrace, pid, address.get(), trap_len)?,
            };

            if current != Some(trap) && (current.is_none() || !saved.is_trap(arch)) {
                lost.push(address);
            }
        }
    }

    let mut lost_locations = Vec::new();

    for address in lost {
        let Some(site) = inferior.traps.breakpoints.remove(&address) else {
            continue;
        };

        forget_removed_site(inferior, address, site.saved)?;

        for owner in site.owners {
            match owner {
                BreakpointOwner::User(id) => lost_locations.push((id, address)),
                BreakpointOwner::Plan(execution) => {
                    if let Some(sites) = inferior.traps.plan_sites.get_mut(&execution) {
                        sites.remove(&address);
                    }
                }
                BreakpointOwner::Loader => inferior.traps.loader_site = None,
                BreakpointOwner::Runtime => {
                    inferior.runtimes.hooks.remove(&address);
                }
                BreakpointOwner::StackMove => inferior.traps.stack_moves.forget(address),
                BreakpointOwner::InterpretedMove => {
                    inferior.traps.interpreted_moves.forget(address);
                }
                BreakpointOwner::Resolver => inferior.steps.indirect.forget(address),
                BreakpointOwner::InspectorHook => inferior.runtimes.inspectors.forget(address),
            }
        }
    }

    for &(id, address) in &lost_locations {
        let Some(breakpoint) = ctrl
            .traps
            .breakpoints
            .iter_mut()
            .find(|breakpoint| breakpoint.id == id)
        else {
            continue;
        };

        breakpoint.locations = breakpoint
            .locations
            .iter()
            .filter(|location| !traps_at(inferior, location, address))
            .cloned()
            .collect();
    }

    Ok(!lost_locations.is_empty())
}

#[derive(Debug)]
pub struct MovedCode {
    pub from: std::ops::Range<VirtualAddress>,
    pub to: VirtualAddress,
}

impl MovedCode {
    pub fn source(&self, address: VirtualAddress) -> Option<VirtualAddress> {
        let offset = address.get().checked_sub(self.to.get())?;
        let source = VirtualAddress::new(self.from.start.get().checked_add(offset)?);
        self.from.contains(&source).then_some(source)
    }

    fn destination(&self, address: VirtualAddress) -> Option<VirtualAddress> {
        if !self.from.contains(&address) {
            return None;
        }

        self.to
            .get()
            .checked_add(address.get() - self.from.start.get())
            .map(VirtualAddress::new)
    }
}

const PAGE_BYTES: u64 = 4096;

type InstalledSite = (VirtualAddress, crate::arch::SavedTrap);

fn site_span(sites: &[InstalledSite]) -> Option<(&[InstalledSite], u64, u64)> {
    let (first, _) = sites.first()?;
    let (last, last_saved) = sites.last()?;
    Some((sites, first.get(), last.get() + last_saved.len_u64()))
}

pub fn memory_trap_bytes(
    ptrace: &impl TargetRead,
    pid: Pid,
    address: u64,
    len: usize,
) -> Result<Option<crate::arch::SavedTrap>> {
    if len == 1 {
        return Ok(memory_byte(ptrace, pid, address)?.map(crate::arch::SavedTrap::from_byte));
    }
    let mut out = [0_u8; 4];
    for (idx, slot) in out.iter_mut().take(len).enumerate() {
        let Some(byte) = memory_byte(ptrace, pid, address.wrapping_add(idx as u64))? else {
            return Ok(None);
        };
        *slot = byte;
    }
    Ok(crate::arch::SavedTrap::from_slice(
        out.get(..len).unwrap_or_default(),
    ))
}

pub fn memory_byte(ptrace: &impl TargetRead, pid: Pid, address: u64) -> Result<Option<u8>> {
    let (word, offset) = holding_word(address);
    match ptrace.read_memory_word(pid, word) {
        Ok(word) => Ok(Some(*offset.of(&mut word.to_ne_bytes()))),
        Err(MemoryAccessError::Partial { word, readable }) => {
            Ok((offset.get() < readable).then(|| *offset.of(&mut word.to_ne_bytes())))
        }
        Err(MemoryAccessError::Inaccessible) => Ok(None),
        Err(MemoryAccessError::Fatal(error)) => Err(error),
    }
}

pub(in crate::control) fn resolve_in_image(
    image: &crate::ModuleImage,
    spec: &BreakpointSpec,
    chosen: &dyn Fn(crate::ImageAddress) -> Option<crate::ImageAddress>,
) -> Result<Vec<(crate::ImageAddress, Arc<[crate::CodeInstanceId]>)>> {
    match spec {
        BreakpointSpec::Address(_) => Ok(Vec::new()),

        BreakpointSpec::Function(name) if crate::names_runtime_function(name) => {
            Err(Error::FunctionNotFound(name.clone()))
        }
        BreakpointSpec::Function(name) => {
            // Like gdb, break at every function with the name that has

            match image.functions_located(name, None) {
                Ok(functions) => function_locations(image, functions),
                Err(Error::FunctionNotFound(_)) => symbol_locations(image, name, chosen),
                Err(error) => Err(error),
            }
        }
        BreakpointSpec::FileFunction { path, function } => {
            let source = image.source_file_matching(path)?;
            function_locations(image, image.functions_located(function, Some(source.id))?)
        }
        BreakpointSpec::Source { path, line } => {
            let source = image.source_file_matching(path)?;
            let unavailable = || Error::SourceLineUnavailable {
                path: path.clone(),
                line: line.get(),
            };

            let Some(line) = image.breakpoint_line(source.id, *line) else {
                if image.statement_addresses(source.id, *line).next().is_none()
                    && image.keeps_line_breakpoints(source.id)
                {
                    let (before, after) = image.nearest_statement_lines(source.id, *line);
                    return Err(Error::SourceLineWithoutStatement {
                        path: path.clone(),
                        line: line.get(),
                        before: before.map(LineNumber::get),
                        after: after.map(LineNumber::get),
                    });
                }

                return Err(unavailable());
            };

            let mut addresses = image
                .statement_addresses(source.id, line)
                .collect::<Vec<_>>();
            if addresses.is_empty() {
                return Err(unavailable());
            }

            let arrivals = addresses
                .iter()
                .copied()
                .filter(|address| {
                    !image.is_resume_code(*address)
                        && image
                            .locate(*address)
                            .function
                            .is_none_or(|function| function.role != crate::CodeRole::Wrapper)
                })
                .collect::<Vec<_>>();
            if !arrivals.is_empty() {
                addresses = arrivals;
            }

            addresses.sort_unstable();

            let mut seen = BTreeSet::new();
            let mut locations = Vec::new();
            for address in addresses {
                let mut code_instances = image.instances_containing(address).collect::<Vec<_>>();
                code_instances.sort_unstable_by_key(|instance| instance.id());
                code_instances.dedup_by_key(|instance| instance.id());
                let called_here = |instance: &crate::CodeInstance<'_>| {
                    matches!(instance.kind(), crate::CodeInstanceKind::Inline { call_site: Some(site) }
                        if site.file == source.id && site.line == line)
                        && instance
                            .breakpoint_entry()
                            .is_some_and(|entry| entry.address == address)
                };
                let caller = code_instances
                    .iter()
                    .find(|instance| {
                        called_here(instance)
                            && !code_instances.iter().any(|other| {
                                called_here(other) && instance.parent() == Some(other.id())
                            })
                    })
                    .and_then(|instance| instance.parent());
                let innermost = caller.or_else(|| {
                    code_instances
                        .iter()
                        .find(|instance| {
                            !code_instances
                                .iter()
                                .any(|other| other.parent() == Some(instance.id()))
                        })
                        .map(|instance| instance.id())
                });

                if innermost.is_none_or(|instance| seen.insert(instance)) {
                    locations.push((address, innermost.into_iter().collect()));
                }
            }

            Ok(locations)
        }
    }
}

fn symbol_locations(
    image: &crate::ModuleImage,
    name: &str,
    chosen: &dyn Fn(crate::ImageAddress) -> Option<crate::ImageAddress>,
) -> Result<Vec<(crate::ImageAddress, Arc<[crate::CodeInstanceId]>)>> {
    let mut entries = BTreeSet::new();
    let mut indirect = false;

    for symbol in image.symbols_answering(name) {
        if symbol.extent().is_none() {
            continue;
        }

        match symbol.kind() {
            crate::SymbolKind::Function => {
                entries.insert(symbol.address());
            }
            crate::SymbolKind::IndirectFunction => {
                indirect = true;
                entries.extend(chosen(symbol.address()));
            }
            crate::SymbolKind::Data | crate::SymbolKind::Unknown => {}
        }
    }

    if entries.is_empty() && !indirect {
        return Err(Error::FunctionNotFound(name.to_owned()));
    }

    let mut by_address = BTreeMap::<_, Vec<_>>::new();
    for address in entries {
        if let Some(instance_id) = image.locate(address).physical_instance
            && let Some(instance) = image.code_instance(instance_id)
            && (instance.ranges().any(|range| range.start == address)
                || instance
                    .breakpoint_entry()
                    .is_some_and(|entry| entry.address == address))
        {
            let mut recommended = image
                .recommended_entries_for_instance(instance_id)
                .peekable();
            if recommended.peek().is_some() {
                for entry in recommended {
                    let instances = by_address.entry(entry.address).or_default();
                    if !instances.contains(&instance_id) {
                        instances.push(instance_id);
                    }
                }
                continue;
            }
        }

        by_address.entry(address).or_default();
    }

    Ok(by_address
        .into_iter()
        .map(|(address, code_instances)| (address, code_instances.into()))
        .collect())
}

fn function_locations<'a>(
    image: &crate::ModuleImage,
    functions: impl IntoIterator<Item = crate::Function<'a>>,
) -> Result<Vec<(crate::ImageAddress, Arc<[crate::CodeInstanceId]>)>> {
    let mut instances = Vec::new();
    for function in functions {
        instances.extend(function.instances());
    }

    if instances.is_empty()
        || instances.iter().any(|instance| {
            image
                .recommended_entries_for_instance(instance.id())
                .next()
                .is_none()
        })
    {
        return Err(Error::LocationUnavailable);
    }

    let mut by_address = BTreeMap::<_, Vec<_>>::new();

    for instance in instances {
        for entry in image.recommended_entries_for_instance(instance.id()) {
            by_address
                .entry(entry.address)
                .or_default()
                .push(instance.id());
        }
    }

    Ok(by_address
        .into_iter()
        .map(|(address, code_instances)| (address, code_instances.into()))
        .collect())
}

pub fn runtime_breakpoint_address(
    inferior: &Inferior,
    location: &BreakpointLocation,
) -> Result<Option<VirtualAddress>> {
    match location.address() {
        Some(TrapAddress::Image(address)) => {
            inferior.loaded_module.virtual_address(address).map(Some)
        }
        Some(TrapAddress::Virtual(address)) => Ok(Some(address)),
        None => Ok(None),
    }
}

fn traps_at(
    inferior: &Inferior,
    location: &ResolvedBreakpointLocation,
    address: VirtualAddress,
) -> bool {
    runtime_breakpoint_address(inferior, &location.location).is_ok_and(|trap| trap == Some(address))
}

pub fn trap_addresses(inferior: &Inferior, breakpoint: &Breakpoint) -> Result<Vec<VirtualAddress>> {
    breakpoint
        .locations
        .iter()
        .filter_map(|resolved| runtime_breakpoint_address(inferior, &resolved.location).transpose())
        .collect()
}

pub fn managed_locations(breakpoint: &Breakpoint) -> impl Iterator<Item = &ManagedLocation> {
    breakpoint
        .locations
        .iter()
        .filter_map(|resolved| match &resolved.location {
            BreakpointLocation::Managed(location) => Some(location),
            BreakpointLocation::Image(_) | BreakpointLocation::Virtual(_) => None,
        })
}

pub fn install_plan_breakpoint(
    ptrace: &dyn ControlOps,
    inferior: &mut Inferior,
    address: VirtualAddress,
    execution: ExecutionId,
) -> Result<()> {
    debug_assert!(
        !inferior.vfork_child_runs(),
        "installing the trap at {address} for execution {execution} while a vfork \
         child runs in the memory"
    );
    inferior
        .traps
        .plan_sites
        .entry(execution)
        .or_default()
        .insert(address);
    let pid = inferior.memory_thread();
    ptrace.install_breakpoint(
        pid,
        &mut inferior.traps.breakpoints,
        address,
        BreakpointOwner::Plan(execution),
    )
}

pub fn install_logical_breakpoint(
    ptrace: &dyn ControlOps,
    inferior: &mut Inferior,
    breakpoint: &Breakpoint,
) -> Result<()> {
    debug_assert!(
        !inferior.vfork_child_runs(),
        "installing breakpoint {} while a vfork child runs in the memory",
        breakpoint.id
    );
    let owner = BreakpointOwner::User(breakpoint.id);
    let addresses = trap_addresses(inferior, breakpoint)?;
    let mut installed = Vec::with_capacity(addresses.len());

    for address in addresses {
        let pid = inferior.memory_thread();
        if let Err(cause) =
            ptrace.install_breakpoint(pid, &mut inferior.traps.breakpoints, address, owner)
        {
            if is_vanished_tracee(&cause) {
                return Err(cause);
            }
            for installed_address in installed.into_iter().rev() {
                if let Err(recovery) =
                    remove_breakpoint_owner_from(ptrace, inferior, installed_address, owner)
                {
                    if is_vanished_tracee(&recovery) {
                        return Err(recovery);
                    }
                    return Err(backend_error(TargetError::BreakpointInstallRecovery {
                        cause: cause.to_string(),
                        recovery: recovery.to_string(),
                    }));
                }
            }

            if matches!(breakpoint.spec, BreakpointSpec::Address(_))
                && matches!(
                    &cause,
                    Error::Backend(err)
                        if matches!(
                            err.downcast_ref::<TargetError>(),
                            Some(TargetError::System(
                                crate::target::errno::TargetErrno::EIO | crate::target::errno::TargetErrno::EFAULT
                            ))
                        )
                )
            {
                let bias = inferior.loaded_module.load_bias;
                let as_image = crate::ImageAddress::new(address.get());
                if address.get() > 0
                    && let Some(relocated) = bias.load(as_image)
                    && relocated != address
                    && ptrace.read_word(pid, relocated.get()).is_ok()
                {
                    return Err(backend_error(TargetError::UnrelocatedAddressBreakpoint {
                        address,
                        relocated,
                    }));
                }
                return Err(backend_error(TargetError::MemoryInaccessible { address }));
            }

            return Err(cause);
        }

        installed.push(address);
    }

    for location in managed_locations(breakpoint) {
        inferior.traps.managed.own(location, breakpoint.id);
    }

    Ok(())
}

pub fn remove_logical_breakpoint(
    ptrace: &dyn ControlOps,
    inferior: &mut Inferior,
    breakpoint: &Breakpoint,
) -> Result<()> {
    let owner = BreakpointOwner::User(breakpoint.id);
    let addresses = trap_addresses(inferior, breakpoint)?;

    for &address in &addresses {
        let site = inferior
            .traps
            .breakpoints
            .get(&address)
            .ok_or_else(|| backend_error(TargetError::BreakpointSiteMissing(address)))?;
        if !site.owners.contains(&owner) {
            return Err(backend_error(TargetError::BreakpointOwnerMissing(address)));
        }
    }

    let mut removed = Vec::new();
    for address in addresses {
        if let Err(cause) = remove_breakpoint_owner_from(ptrace, inferior, address, owner) {
            if is_vanished_tracee(&cause) {
                return Err(cause);
            }
            for prior in removed.into_iter().rev() {
                if let Err(recovery) = ptrace.install_breakpoint(
                    inferior.memory_thread(),
                    &mut inferior.traps.breakpoints,
                    prior,
                    owner,
                ) {
                    if is_vanished_tracee(&recovery) {
                        return Err(recovery);
                    }
                    return Err(backend_error(TargetError::BreakpointRemoveRecovery {
                        cause: cause.to_string(),
                        recovery: recovery.to_string(),
                    }));
                }
            }

            return Err(cause);
        }

        removed.push(address);
    }

    for location in managed_locations(breakpoint) {
        inferior.traps.managed.release(location, breakpoint.id);
    }

    Ok(())
}

pub fn lift_all_traps(ptrace: &dyn ControlOps, inferior: &mut Inferior) -> Result<()> {
    let pid = inferior.memory_thread();
    let installed: Vec<_> = inferior
        .traps
        .breakpoints
        .iter()
        .filter_map(|(&address, site)| (site.trap == Trap::Installed).then_some(address))
        .collect();
    for address in installed {
        ptrace.lift_breakpoint(pid, &mut inferior.traps.breakpoints, address, Lift::Vfork)?;
    }

    debug_assert!(
        inferior
            .traps
            .breakpoints
            .values()
            .all(|site| site.trap == Trap::Lifted(Lift::Vfork)),
        "lifting every trap for a vfork left one in place"
    );
    Ok(())
}

pub fn reinstall_all_traps(ptrace: &dyn ControlOps, inferior: &mut Inferior) -> Result<()> {
    let pid = inferior.memory_thread();
    let lifted: Vec<_> = inferior
        .traps
        .breakpoints
        .iter()
        .filter_map(|(&address, site)| (site.trap == Trap::Lifted(Lift::Vfork)).then_some(address))
        .collect();
    for address in lifted {
        ptrace.reinstall_breakpoint(pid, &mut inferior.traps.breakpoints, address)?;
    }

    debug_assert!(
        inferior
            .traps
            .breakpoints
            .values()
            .all(|site| site.trap != Trap::Lifted(Lift::Vfork)),
        "reinstalling every trap left one lifted"
    );
    Ok(())
}

pub fn forget_removed_site(
    inferior: &mut Inferior,
    address: VirtualAddress,
    saved: crate::arch::SavedTrap,
) -> Result<()> {
    inferior.traps.former_sites.entry(address).or_insert(saved);
    let pids = inferior.threads.keys().copied().collect::<Vec<_>>();
    for pid in pids {
        inferior.trap_event(pid, TrapEvent::SiteRemoved(address))?;
    }

    Ok(())
}

pub fn remove_breakpoint_owner_from(
    ptrace: &dyn ControlOps,
    inferior: &mut Inferior,
    address: VirtualAddress,
    owner: BreakpointOwner,
) -> Result<()> {
    let pid = inferior.memory_thread();
    let removed = remove_site_owner(&mut inferior.traps.breakpoints, address, owner, |sites| {
        ptrace.remove_breakpoint(pid, sites, address)
    })?;
    if let Some(removed) = removed {
        forget_removed_site(inferior, address, removed.saved)?;
    }

    Ok(())
}
