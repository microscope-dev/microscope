use std::collections::{BTreeSet, HashMap};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::{
    Breakpoint, BreakpointHit, BreakpointId, BreakpointSpec, ConditionOwner, DebuggerEvent,
    HitCondition, ResolvedBreakpointLocation, StopReason,
};

use crate::{BreakpointLocation, Error, ManagedLocation, Result, VirtualAddress};

use super::trap::TrapEvent;
use super::{BreakpointOwner, Controller, TargetError, backend_error};
use crate::target::traits::{LiveTraceOps, TargetRead, is_vanished_tracee};

mod sites;
use sites::resolve_in_image;
pub use sites::{
    MovedCode, cleanup_plan_breakpoints, forget_removed_site, install_additional_plan_breakpoints,
    install_logical_breakpoint, install_plan_breakpoint, lift_all_traps, managed_locations,
    memory_trap_bytes, reconcile_sites, reinstall_all_traps, remove_breakpoint_owner,
    remove_breakpoint_owner_from, remove_logical_breakpoint, restore_active_breakpoints,
    runtime_breakpoint_address, trap_addresses,
};

#[derive(Debug, Default)]
pub struct UserBreakpoints {
    list: Vec<Breakpoint>,
    specs: HashMap<BreakpointSpec, usize>,
}

impl UserBreakpoints {
    pub fn push(&mut self, breakpoint: Breakpoint) {
        *self.specs.entry(breakpoint.spec.clone()).or_default() += 1;
        self.list.push(breakpoint);
    }

    pub fn remove(&mut self, index: usize) -> Breakpoint {
        let breakpoint = self.list.remove(index);
        if let Some(count) = self.specs.get_mut(&breakpoint.spec) {
            *count -= 1;
            if *count == 0 {
                self.specs.remove(&breakpoint.spec);
            }
        }

        breakpoint
    }

    pub fn take(&mut self) -> Vec<Breakpoint> {
        self.specs.clear();
        std::mem::take(&mut self.list)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a sum does not depend on the order of its terms"
    )]
    pub fn check_invariants(&self) {
        debug_assert_eq!(
            self.specs.values().sum::<usize>(),
            self.list.len(),
            "the spec counts cover a different number of breakpoints than are listed"
        );
        for breakpoint in &self.list {
            debug_assert!(
                self.specs
                    .get(&breakpoint.spec)
                    .is_some_and(|&count| count > 0),
                "breakpoint {} has a spec the counts do not include",
                breakpoint.id
            );
        }
    }

    fn identical(
        &self,
        spec: &BreakpointSpec,
        options: &crate::BreakpointOptions,
    ) -> Option<&Breakpoint> {
        if !self.specs.contains_key(spec) {
            return None;
        }

        self.list.iter().find(|breakpoint| {
            breakpoint.spec == *spec
                && breakpoint.hit_condition == options.hit_condition
                && breakpoint.condition == options.condition
                && breakpoint.log_message == options.log_message
                && breakpoint.enabled == options.enabled
                && breakpoint.temporary == options.temporary
        })
    }
}

impl Deref for UserBreakpoints {
    type Target = [Breakpoint];

    fn deref(&self) -> &[Breakpoint] {
        &self.list
    }
}

impl DerefMut for UserBreakpoints {
    fn deref_mut(&mut self) -> &mut [Breakpoint] {
        &mut self.list
    }
}

impl<'a> IntoIterator for &'a UserBreakpoints {
    type Item = &'a Breakpoint;
    type IntoIter = std::slice::Iter<'a, Breakpoint>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

impl<'a> IntoIterator for &'a mut UserBreakpoints {
    type Item = &'a mut Breakpoint;
    type IntoIter = std::slice::IterMut<'a, Breakpoint>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter_mut()
    }
}

fn apply_slid_lines(
    locations: &Arc<[crate::ResolvedBreakpointLocation]>,
    slid_lines: &[(usize, u32)],
) -> Arc<[crate::ResolvedBreakpointLocation]> {
    if slid_lines.is_empty() {
        return Arc::clone(locations);
    }
    let mut updated = locations.to_vec();
    for &(idx, slid) in slid_lines {
        if let Some(loc) = updated.get_mut(idx)
            && let BreakpointLocation::Managed(managed) = &mut loc.location
            && let crate::ManagedPlace::Line { line, .. } = &mut managed.place
        {
            *line = slid;
        }
    }
    updated.into()
}

fn describe_confirmed_managed<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &super::Inferior,
    location: &crate::ManagedLocation,
    resolved_location: &BreakpointLocation,
    number: Option<u64>,
    idx: usize,
    slid_lines: &mut Vec<(usize, u32)>,
) -> Option<crate::PendingBreakpointLocation> {
    let reports_bindings =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == location.runtime)
            .is_some_and(|bound| {
                bound
                    .model
                    .agent()
                    .is_some_and(crate::runtime_model::RuntimeAgent::reports_bindings)
            });
    match number.and_then(|n| inferior.traps.managed.binding(location.runtime, n)) {
        Some(super::managed::ManagedBinding::Bound { line }) => {
            if let Some(slid) = line {
                slid_lines.push((idx, *slid));
            }
            None
        }
        Some(super::managed::ManagedBinding::Unbound { reason }) => {
            Some(crate::PendingBreakpointLocation {
                location: resolved_location.clone(),
                reason: Arc::clone(reason),
            })
        }
        None if reports_bindings => Some(crate::PendingBreakpointLocation {
            location: resolved_location.clone(),
            reason: "no matching Python code has loaded yet".into(),
        }),
        None => None,
    }
}

pub fn describe_breakpoint<P: TargetRead>(
    ctrl: &Controller<P>,
    breakpoint: &Breakpoint,
) -> Breakpoint {
    let mut shown = breakpoint.clone();
    let pending = if !breakpoint.enabled {
        Vec::new()
    } else if let Some(inferior) = ctrl.session.inferior() {
        let mut slid_lines: Vec<(usize, u32)> = Vec::new();
        let pending = breakpoint
            .locations
            .iter()
            .enumerate()
            .filter_map(|(idx, resolved)| {
                let BreakpointLocation::Managed(location) = &resolved.location else {
                    return None;
                };

                let number = inferior.traps.managed.number(location, breakpoint.id);
                let confirmed = number.is_some_and(|number| {
                    inferior
                        .runtimes
                        .agents
                        .get(&location.runtime)
                        .is_some_and(|agent| agent.confirms(number))
                });
                if confirmed {
                    return describe_confirmed_managed(
                        ctrl,
                        inferior,
                        location,
                        &resolved.location,
                        number,
                        idx,
                        &mut slid_lines,
                    );
                }

                if let Some(readiness) = number.and_then(|number| {
                    super::inspector::arming::inspector_readiness(ctrl, location.runtime, number)
                }) {
                    return readiness
                        .err()
                        .map(|reason| crate::PendingBreakpointLocation {
                            location: resolved.location.clone(),
                            reason,
                        });
                }

                let reason = match inferior.traps.managed.unarmed.get(&location.runtime) {
                    Some(reason) => Arc::clone(reason),
                    None if inferior.traps.managed.is_stale(location.runtime) => {
                        "the runtime has not yet been armed with this location".into()
                    }
                    None => return None,
                };
                Some(crate::PendingBreakpointLocation {
                    location: resolved.location.clone(),
                    reason,
                })
            })
            .collect::<Vec<_>>();
        shown.locations = apply_slid_lines(&shown.locations, &slid_lines);
        pending
    } else if ctrl.session.ended().is_some() {
        if shown.locations.is_empty()
            && let Some(frozen) = ctrl.traps.frozen_exit_locations.get(&breakpoint.id)
        {
            shown.locations = Arc::clone(frozen);
        }
        breakpoint.pending_locations.to_vec()
    } else {
        Vec::new()
    };

    if shown.pending_locations.as_ref() != pending.as_slice() {
        shown.pending_locations = pending.into();
    }
    shown.pending_reason = if breakpoint.enabled
        && breakpoint.locations.is_empty()
        && shown.pending_locations.is_empty()
    {
        pending_runtime_reason(ctrl, &breakpoint.spec)
    } else {
        None
    };
    shown
}
fn pending_runtime_reason<P: TargetRead>(
    ctrl: &Controller<P>,
    spec: &BreakpointSpec,
) -> Option<Arc<str>> {
    let images: Vec<Arc<crate::ModuleImage>> = ctrl.session.inferior().map_or_else(
        || vec![Arc::clone(&ctrl.modules.main.image)],
        |inferior| {
            crate::inspect::runtimes::loaded_images(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
            )
            .map(|(_, image)| Arc::clone(image))
            .collect()
        },
    );
    for image in &images {
        for runtime in crate::inspect::runtimes::bind_runtimes(&ctrl.target_view(), image) {
            if let Ok(model) = runtime
                && let Some(reason) = model
                    .interpreted_runtime()
                    .and_then(|interp| interp.breakpoint_problem(spec))
            {
                return Some(reason);
            }
        }
    }
    None
}
pub fn breakpoint_snapshot<P: TargetRead>(ctrl: &Controller<P>) -> Arc<[Breakpoint]> {
    ctrl.traps
        .breakpoints
        .iter()
        .map(|breakpoint| describe_breakpoint(ctrl, breakpoint))
        .collect()
}

pub(in crate::control) fn freeze_pending_on_exit<P: TargetRead>(ctrl: &mut Controller<P>) {
    let frozen: Vec<Breakpoint> = ctrl
        .traps
        .breakpoints
        .iter()
        .map(|breakpoint| describe_breakpoint(ctrl, breakpoint))
        .collect();
    ctrl.traps.frozen_exit_locations.clear();
    for (breakpoint, described) in ctrl.traps.breakpoints.iter_mut().zip(frozen) {
        if !described.locations.is_empty() {
            ctrl.traps
                .frozen_exit_locations
                .insert(breakpoint.id, described.locations);
        }
        breakpoint.pending_locations = described.pending_locations;
    }
}

pub fn add_breakpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    spec: BreakpointSpec,
    options: crate::BreakpointOptions,
) -> Result<Breakpoint> {
    let spec = in_stopped_scope(ctrl, spec);
    if let Some(existing) = ctrl.traps.breakpoints.identical(&spec, &options) {
        return Ok(describe_breakpoint(ctrl, existing));
    }

    let follows_resolvers = follows_resolvers(ctrl, &spec);
    if follows_resolvers {
        super::indirect::learn_from_got(ctrl, Some(&spec));
    }

    let id = BreakpointId::new(ctrl.traps.next_breakpoint_id);
    let next_id = ctrl
        .traps
        .next_breakpoint_id
        .checked_add(1)
        .ok_or_else(|| backend_error(TargetError::BreakpointIdExhausted))?;
    let breakpoint = Breakpoint {
        hit_condition: options.hit_condition,
        condition: options.condition,
        log_message: options.log_message,
        enabled: options.enabled,
        temporary: options.temporary,
        ..resolve_breakpoint(ctrl, id, spec, options.pending)?
    };

    if breakpoint.enabled && super::internal_stops::sites_live(ctrl) {
        let inferior = ctrl
            .session
            .inferior_mut()
            .ok_or_else(|| Error::internal("live sites have an inferior"))?;
        install_logical_breakpoint(&ctrl.ptrace, inferior, &breakpoint)?;
        step_over_where_threads_trapped(ctrl, &breakpoint)?;
    }

    ctrl.traps.next_breakpoint_id = next_id;
    ctrl.traps.breakpoints.push(breakpoint.clone());
    if follows_resolvers {
        super::indirect::sync_resolvers(ctrl)?;
    }
    if super::internal_stops::sites_live(ctrl) {
        super::libraries::sync_loader_breakpoint(ctrl)?;
    }

    let _ = super::managed::sync_runtime_arming(ctrl);
    publish_breakpoints_changed(ctrl);
    Ok(describe_breakpoint(ctrl, &breakpoint))
}
fn in_stopped_scope<P: LiveTraceOps>(ctrl: &Controller<P>, spec: BreakpointSpec) -> BreakpointSpec {
    match spec {
        BreakpointSpec::Function(name) => {
            BreakpointSpec::Function(location_in_stopped_package(ctrl, &name).unwrap_or(name))
        }
        BreakpointSpec::FileFunction { path, function } => BreakpointSpec::FileFunction {
            function: location_in_stopped_package(ctrl, &function).unwrap_or(function),
            path,
        },
        spec @ (BreakpointSpec::Source { .. } | BreakpointSpec::Address(_)) => spec,
    }
}
fn location_in_stopped_package<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    location: &str,
) -> Option<String> {
    let inferior = ctrl.session.inferior()?;
    let stop = inferior.run.stop()?;
    let root =
        crate::inspect::runtimes::stack_root(&ctrl.target_view(), stop.id, stop.selected).ok()?;
    let frame = crate::inspect::frames::resolve_frame(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        super::selected_frame(stop),
    )
    .ok()?
    .frame?;
    let (function, module) = (frame.function?, frame.module?);
    let modules = ctrl
        .target_view()
        .unwind_modules(&ctrl.process_view(inferior));
    let image = modules
        .iter()
        .find(|candidate| candidate.loaded.id == module)?
        .image;
    image.location_in_package(location, image.function_package(function.id)?)
}
pub fn resolve_breakpoint<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    id: BreakpointId,
    spec: BreakpointSpec,
    pending: bool,
) -> Result<Breakpoint> {
    let locations = if let BreakpointSpec::Address(address) = &spec {
        Arc::from([ResolvedBreakpointLocation {
            location: BreakpointLocation::Virtual(*address),
            code_instances: Arc::from([]),
            library: None,
        }])
    } else {
        resolve_by_location(ctrl, &spec, pending)?
    };

    Ok(Breakpoint {
        id,
        spec,
        locations,
        pending_locations: Arc::from([]),
        pending_reason: None,
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    })
}
fn is_javascript_breakpoint_spec(spec: &BreakpointSpec) -> bool {
    let is_js_ext = |path: &std::path::Path| {
        path.extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| {
                microscope_lang_node::JAVASCRIPT_EXTENSIONS
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            })
    };
    match spec {
        BreakpointSpec::Source { path, .. } | BreakpointSpec::FileFunction { path, .. } => {
            is_js_ext(path)
        }
        BreakpointSpec::Function(name) => name.starts_with("js:"),
        BreakpointSpec::Address(_) => false,
    }
}

fn is_bun_without_v8<P: TargetRead>(ctrl: &Controller<P>) -> bool {
    let main_is_bun = microscope_lang_bun::is_bun(&ctrl.modules.main.image);
    let lib_is_bun = ctrl
        .modules
        .loaded
        .values()
        .any(|m| microscope_lang_bun::is_bun(&m.image));
    if !main_is_bun && !lib_is_bun {
        return false;
    }
    let has_v8 = microscope_lang_node::is_v8(&ctrl.modules.main.image)
        || ctrl
            .modules
            .loaded
            .values()
            .any(|m| microscope_lang_node::is_v8(&m.image));
    !has_v8
}

fn resolve_by_location<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    spec: &BreakpointSpec,
    pending: bool,
) -> Result<Arc<[ResolvedBreakpointLocation]>> {
    if is_javascript_breakpoint_spec(spec) && is_bun_without_v8(ctrl) {
        return Err(Error::RuntimeBreakpoint(Arc::from(
            "JavaScript breakpoints are not supported in Bun programs; \
             use `microscope record` to profile Bun JavaScript/TypeScript code",
        )));
    }
    let (managed, refusal) = resolve_managed(ctrl, spec);
    match resolve_in_modules(ctrl, spec) {
        Ok(locations) => Ok(locations.iter().cloned().chain(managed).collect()),

        Err(_) if !managed.is_empty() => Ok(managed.into()),
        Err(Error::FunctionNotFound(_) | Error::SourceFileNotFound(_)) if pending => {
            Ok(Arc::from([]))
        }
        Err(Error::FunctionNotFound(_) | Error::SourceFileNotFound(_))
            if let Some(reason) = refusal =>
        {
            Err(Error::RuntimeBreakpoint(reason))
        }

        Err(Error::FunctionNotFound(name)) if imports_function(ctrl, &name) => Ok(Arc::from([])),
        Err(error) => Err(error),
    }
}
pub fn resolve_in_modules<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    spec: &BreakpointSpec,
) -> Result<Arc<[ResolvedBreakpointLocation]>> {
    let mut locations = Vec::new();
    let mut failure = None;

    let mut known = false;
    let main = (ctrl.modules.main.id, &*ctrl.modules.main.image, None);
    let libraries = ctrl
        .modules
        .loaded
        .values()
        .filter(|module| module.loaded.id != ctrl.modules.main.id)
        .map(|module| (module.loaded.id, &*module.image, Some(module.loaded)));
    for (module, image, loaded) in std::iter::once(main).chain(libraries) {
        let chosen = |resolver| super::indirect::chosen_implementation(ctrl, module, resolver);
        match resolve_in_image(image, spec, &chosen) {
            Ok(addresses) => {
                known = true;
                for (address, code_instances) in addresses {
                    let location = match loaded {
                        None => BreakpointLocation::Image(address),

                        Some(loaded) => match loaded.virtual_address(address) {
                            Ok(address) => BreakpointLocation::Virtual(address),
                            Err(Error::AddressOutsideModule) => continue,
                            Err(error) => return Err(error),
                        },
                    };
                    locations.push(ResolvedBreakpointLocation {
                        location,
                        code_instances,
                        library: loaded.map(|_| module),
                    });
                }
            }

            Err(error @ (Error::FunctionNotFound(_) | Error::SourceFileNotFound(_))) => {
                failure.get_or_insert(error);
            }
            Err(error) => {
                if failure.as_ref().is_none_or(|failure| {
                    matches!(
                        failure,
                        Error::FunctionNotFound(_) | Error::SourceFileNotFound(_)
                    )
                }) {
                    failure = Some(error);
                }
            }
        }
    }

    if locations.is_empty() && !known {
        return Err(failure.unwrap_or_else(|| Error::internal("the program itself was searched")));
    }

    Ok(locations.into())
}
fn resolve_managed<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    spec: &BreakpointSpec,
) -> (Vec<ResolvedBreakpointLocation>, Option<Arc<str>>) {
    let mut locations = Vec::new();
    let mut refusal = None;
    let Some(inferior) = ctrl.session.inferior() else {
        return (locations, refusal);
    };

    for runtime in
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
    {
        let resolved = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &runtime,
            inferior.memory_thread(),
            |stop| {
                runtime
                    .model
                    .interpreted_runtime()?
                    .resolve_breakpoint(stop, spec)
            },
        );
        match resolved {
            None => {}
            Some(Ok(places)) => {
                locations.extend(places.into_iter().map(|place| {
                    ResolvedBreakpointLocation {
                        location: BreakpointLocation::Managed(ManagedLocation {
                            runtime: runtime.id,
                            place,
                        }),
                        code_instances: Arc::from([]),
                        library: (runtime.module.id != inferior.loaded_module.id)
                            .then_some(runtime.module.id),
                    }
                }));
            }
            Some(Err(reason)) => {
                refusal.get_or_insert(reason);
            }
        }
    }

    (locations, refusal)
}
fn follows_resolvers<P: LiveTraceOps>(ctrl: &Controller<P>, spec: &BreakpointSpec) -> bool {
    super::internal_stops::sites_live(ctrl) && matches!(spec, BreakpointSpec::Function(_))
}
fn imports_function<P: LiveTraceOps>(ctrl: &Controller<P>, name: &str) -> bool {
    ctrl.modules.main.image.imports_function(name)
        || ctrl
            .modules
            .loaded
            .values()
            .any(|module| module.image.imports_function(name))
}
fn step_over_where_threads_trapped<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    breakpoint: &Breakpoint,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let sites = trap_addresses(inferior, breakpoint)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    let pids = inferior.threads.keys().copied().collect::<Vec<_>>();
    for pid in pids {
        for &address in &sites {
            inferior.trap_event(pid, TrapEvent::SiteAdded(address))?;
        }
    }

    Ok(())
}
pub fn remove_breakpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
) -> Result<Breakpoint> {
    let (index, breakpoint) = ctrl
        .traps
        .breakpoints
        .iter()
        .enumerate()
        .find(|(_, breakpoint)| breakpoint.id == id)
        .map(|(index, breakpoint)| (index, breakpoint.clone()))
        .ok_or(Error::BreakpointNotFound(id.get()))?;
    if breakpoint.enabled && super::internal_stops::sites_live(ctrl) {
        let inferior = ctrl
            .session
            .inferior_mut()
            .ok_or_else(|| Error::internal("live sites have an inferior"))?;
        remove_logical_breakpoint(&ctrl.ptrace, inferior, &breakpoint)?;
    }

    ctrl.traps.breakpoints.remove(index);
    if follows_resolvers(ctrl, &breakpoint.spec) {
        super::indirect::sync_resolvers(ctrl)?;
    }
    if super::internal_stops::sites_live(ctrl) {
        super::libraries::sync_loader_breakpoint(ctrl)?;
    }

    let _ = super::managed::sync_runtime_arming(ctrl);
    publish_breakpoints_changed(ctrl);

    let mut breakpoint = breakpoint;
    breakpoint.pending_locations = Arc::from([]);
    breakpoint.pending_reason = None;
    Ok(breakpoint)
}
pub fn set_breakpoint_enabled<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
    enabled: bool,
) -> Result<Breakpoint> {
    let (index, current) = ctrl
        .traps
        .breakpoints
        .iter()
        .enumerate()
        .find(|(_, breakpoint)| breakpoint.id == id)
        .ok_or(Error::BreakpointNotFound(id.get()))?;
    if current.enabled == enabled {
        return Ok(describe_breakpoint(ctrl, current));
    }

    let mut breakpoint = current.clone();
    breakpoint.enabled = enabled;
    if enabled {
        if follows_resolvers(ctrl, &breakpoint.spec) {
            super::indirect::learn_from_got(ctrl, Some(&breakpoint.spec));
        }

        breakpoint.locations =
            resolve_breakpoint(ctrl, id, breakpoint.spec.clone(), true)?.locations;
    }

    if super::internal_stops::sites_live(ctrl) {
        let inferior = ctrl
            .session
            .inferior_mut()
            .ok_or_else(|| Error::internal("live sites have an inferior"))?;
        if enabled {
            install_logical_breakpoint(&ctrl.ptrace, inferior, &breakpoint)?;
            step_over_where_threads_trapped(ctrl, &breakpoint)?;
        } else {
            remove_logical_breakpoint(&ctrl.ptrace, inferior, &breakpoint)?;
        }
    }

    let listed = ctrl
        .traps
        .breakpoints
        .get_mut(index)
        .ok_or_else(|| Error::internal("a breakpoint being enabled stays listed"))?;
    *listed = breakpoint.clone();
    if follows_resolvers(ctrl, &breakpoint.spec) {
        super::indirect::sync_resolvers(ctrl)?;
    }
    if super::internal_stops::sites_live(ctrl) {
        super::libraries::sync_loader_breakpoint(ctrl)?;
    }

    let _ = super::managed::sync_runtime_arming(ctrl);
    publish_breakpoints_changed(ctrl);
    Ok(describe_breakpoint(ctrl, &breakpoint))
}
pub fn remove_stopped_temporaries<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(false);
    };

    let hit = inferior
        .threads
        .values()
        .filter_map(|thread| match &thread.reason {
            Some(StopReason::Breakpoint { hits, .. }) => Some(hits.iter()),
            _ => None,
        })
        .flatten()
        .map(|hit| hit.breakpoint)
        .collect::<BTreeSet<_>>();
    let stopped = |breakpoint: &Breakpoint| breakpoint.temporary && hit.contains(&breakpoint.id);

    for breakpoint in ctrl
        .traps
        .breakpoints
        .iter()
        .filter(|breakpoint| breakpoint.enabled && stopped(breakpoint))
    {
        remove_logical_breakpoint(&ctrl.ptrace, inferior, breakpoint)?;
    }

    let mut removed = false;
    while let Some(index) = ctrl.traps.breakpoints.iter().position(stopped) {
        ctrl.traps.breakpoints.remove(index);
        removed = true;
    }

    if removed {
        let _ = super::managed::sync_runtime_arming(ctrl);
    }

    Ok(removed)
}
pub fn remove_all_breakpoints<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<Arc<[Breakpoint]>> {
    if ctrl.traps.breakpoints.is_empty() {
        return Ok(Arc::from([]));
    }

    if super::internal_stops::sites_live(ctrl) {
        let inferior = ctrl
            .session
            .inferior_mut()
            .ok_or_else(|| Error::internal("live sites have an inferior"))?;
        let traps = inferior
            .threads
            .iter()
            .map(|(&pid, thread)| (pid, thread.trap))
            .collect::<Vec<_>>();
        let mut removed = Vec::new();
        for breakpoint in ctrl
            .traps
            .breakpoints
            .iter()
            .filter(|breakpoint| breakpoint.enabled)
        {
            if let Err(cause) = remove_logical_breakpoint(&ctrl.ptrace, inferior, breakpoint) {
                if is_vanished_tracee(&cause) {
                    return Err(cause);
                }
                for prior in removed.iter().rev() {
                    if let Err(recovery) = install_logical_breakpoint(&ctrl.ptrace, inferior, prior)
                    {
                        if is_vanished_tracee(&recovery) {
                            return Err(recovery);
                        }
                        return Err(backend_error(TargetError::BreakpointRemoveRecovery {
                            cause: cause.to_string(),
                            recovery: recovery.to_string(),
                        }));
                    }
                }

                for (pid, trap) in traps {
                    inferior.thread_mut(pid)?.trap = trap;
                }

                return Err(cause);
            }

            removed.push(breakpoint.clone());
        }
    }

    let removed = ctrl.traps.breakpoints.take();
    let removed: Arc<[Breakpoint]> = removed
        .into_iter()
        .map(|mut breakpoint| {
            breakpoint.pending_locations = Arc::from([]);
            breakpoint.pending_reason = None;
            breakpoint
        })
        .collect();
    if super::internal_stops::sites_live(ctrl) {
        super::indirect::sync_resolvers(ctrl)?;
        super::libraries::sync_loader_breakpoint(ctrl)?;
    }

    let _ = super::managed::sync_runtime_arming(ctrl);
    publish_breakpoints_changed(ctrl);
    Ok(removed)
}
pub fn set_breakpoint_hit_condition<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
    hit_condition: Option<HitCondition>,
) -> Result<Breakpoint> {
    edit_breakpoint(ctrl, id, |breakpoint| {
        breakpoint.hit_condition = hit_condition;
    })
}
pub fn set_breakpoint_condition<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
    condition: Option<crate::Condition>,
) -> Result<Breakpoint> {
    edit_breakpoint(ctrl, id, |breakpoint| breakpoint.condition = condition)
}
pub fn set_breakpoint_log_message<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
    log_message: Option<crate::LogMessage>,
) -> Result<Breakpoint> {
    edit_breakpoint(ctrl, id, |breakpoint| breakpoint.log_message = log_message)
}
fn edit_breakpoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    id: BreakpointId,
    edit: impl FnOnce(&mut Breakpoint),
) -> Result<Breakpoint> {
    let breakpoint = ctrl
        .traps
        .breakpoints
        .iter_mut()
        .find(|breakpoint| breakpoint.id == id)
        .ok_or(Error::BreakpointNotFound(id.get()))?;
    edit(breakpoint);
    let breakpoint = breakpoint.clone();
    if managed_locations(&breakpoint).next().is_some() {
        super::managed::rearm_reporting_runtimes(ctrl);
    }
    publish_breakpoints_changed(ctrl);
    Ok(describe_breakpoint(ctrl, &breakpoint))
}
pub fn record_breakpoint_hits<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Arc<[BreakpointHit]> {
    let Some(site) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.traps.breakpoints.get(&address))
    else {
        return Arc::from([]);
    };

    let owners = site
        .owners
        .iter()
        .filter_map(|owner| match owner {
            BreakpointOwner::User(id) => Some(*id),
            BreakpointOwner::Plan(_)
            | BreakpointOwner::Loader
            | BreakpointOwner::Runtime
            | BreakpointOwner::StackMove
            | BreakpointOwner::InterpretedMove
            | BreakpointOwner::Resolver
            | BreakpointOwner::InspectorHook => None,
        })
        .collect::<BTreeSet<_>>();
    judge_hits(ctrl, pid, &owners, Some(address))
}
pub fn judge_hits<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    owners: &BTreeSet<BreakpointId>,
    address: Option<VirtualAddress>,
) -> Arc<[BreakpointHit]> {
    let mut candidates = Vec::new();
    for breakpoint in &mut ctrl.traps.breakpoints {
        if !owners.contains(&breakpoint.id) {
            continue;
        }

        breakpoint.hit_count = breakpoint.hit_count.saturating_add(1);
        if breakpoint
            .hit_condition
            .is_none_or(|condition| condition.is_met(breakpoint.hit_count))
        {
            candidates.push((
                BreakpointHit {
                    breakpoint: breakpoint.id,
                    hit_count: breakpoint.hit_count,
                },
                breakpoint.condition.clone(),
                breakpoint.log_message.clone(),
            ));
        }
    }

    let reason = StopReason::Breakpoint {
        address,
        hits: Arc::from([]),
    };

    let mut stopping = Vec::new();
    for (hit, condition, log_message) in candidates {
        if let Some(condition) = condition {
            let owner = ConditionOwner::Breakpoint(hit.breakpoint);
            match judge_condition(ctrl, pid, &condition, &reason, owner) {
                Some(true) => {}
                Some(false) => continue,

                None => {
                    stopping.push(hit);
                    continue;
                }
            }
        }

        if let Some(message) = log_message {
            let parts = log_parts(ctrl, pid, &message, &reason);
            publish_hit_event(ctrl, pid, |revision, process_id, thread_id| {
                DebuggerEvent::LogMessage {
                    revision,
                    process_id,
                    thread_id,
                    breakpoint: hit.breakpoint,
                    parts,
                }
            });
            continue;
        }

        stopping.push(hit);
    }

    stopping.sort_unstable_by_key(|hit| hit.breakpoint);
    stopping.into()
}
pub fn judge_condition<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    condition: &crate::Condition,
    reason: &StopReason,
    owner: ConditionOwner,
) -> Option<bool> {
    match condition_met(ctrl, pid, condition, reason) {
        Ok(holds) => Some(holds),
        Err(None) => None,
        Err(Some(error)) => {
            publish_hit_event(ctrl, pid, |revision, process_id, thread_id| {
                DebuggerEvent::ConditionFailed {
                    revision,
                    process_id,
                    thread_id,
                    owner,
                    error: error.into(),
                }
            });
            None
        }
    }
}
fn condition_met<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    condition: &crate::Condition,
    reason: &StopReason,
) -> std::result::Result<bool, Option<String>> {
    let Some(expression) = condition.expression() else {
        return Err(Some(format!(
            "condition `{}` requires a runtime evaluator",
            condition.text()
        )));
    };
    match super::evaluation::evaluate_at_hit(ctrl, pid, expression, true, reason) {
        Ok(crate::Evaluation::Value { value, cause }) => match value.state {
            crate::VariableState::Available {
                value: crate::VariableValue::Scalar(crate::ScalarValue::Boolean(holds)),
                ..
            } => Ok(holds),
            crate::VariableState::Unavailable(reason) => Err(Some(cause.map_or_else(
                || format!("the condition is unavailable: {reason}"),
                |cause| {
                    format!(
                        "`{}` is unavailable: {reason}",
                        cause.text(expression.text())
                    )
                },
            ))),
            state => Err(Some(format!("the condition has no truth value: {state:?}"))),
        },
        Ok(_) => Err(Some("the condition has no truth value".to_owned())),
        Err(error) if is_vanished_tracee(&error) => Err(None),
        Err(error) => Err(Some(error.to_string())),
    }
}
fn log_parts<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    message: &crate::LogMessage,
    reason: &StopReason,
) -> Arc<[crate::LogPart]> {
    message
        .segments()
        .iter()
        .map(|segment| match segment {
            crate::LogSegment::Text(text) => crate::LogPart::Text(Arc::clone(text)),
            crate::LogSegment::Raw(raw) => crate::LogPart::Text(Arc::clone(raw)),
            crate::LogSegment::Value(expression) => {
                match super::evaluation::evaluate_at_hit(ctrl, pid, expression, false, reason) {
                    Ok(crate::Evaluation::Value { value, .. }) => crate::LogPart::Value {
                        expression: expression.clone(),
                        type_info: value.type_info,
                        state: value.state,
                    },
                    Ok(_) => crate::LogPart::Error {
                        expression: expression.clone(),
                        error: "a range cannot be logged".into(),
                    },
                    Err(error) => crate::LogPart::Error {
                        expression: expression.clone(),
                        error: error.to_string().into(),
                    },
                }
            }
        })
        .collect()
}
pub fn publish_hit_event<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    event: impl FnOnce(u64, crate::ProcessId, crate::ThreadId) -> DebuggerEvent,
) {
    let Some(process_id) = ctrl
        .session
        .inferior()
        .map(|inferior| super::process_id(inferior.tgid))
    else {
        return;
    };

    ctrl.bump_revision();
    let _ = ctrl.events.send(event(
        ctrl.revision,
        process_id,
        super::debug_thread_id(pid),
    ));
}
pub fn reset_breakpoint_hit_counts<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    for breakpoint in &mut ctrl.traps.breakpoints {
        breakpoint.hit_count = 0;
    }
}
pub fn publish_breakpoints_changed<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::BreakpointsChanged {
        revision: ctrl.revision,
    });
}
