use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use super::super::Controller;
use super::super::cdp::{Connection, RequestId, Session};
use super::loader::Loader;
use super::{
    Inspector, Isolate, Placement, Sentinel, Site, SiteState, Status, functions, maps, protocol,
    send,
};
use crate::debug_info::js_source_map::Position;
use crate::runtime_model::{Arming, ManagedArm};
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::{ManagedPlace, RuntimeId};
use microscope_lang_node::inspector_protocol::{self, Wanted};

impl Inspector {
    pub(super) fn readiness(&self, number: u64) -> std::result::Result<(), Arc<str>> {
        if let Some(final_readiness) = &self.final_readiness
            && let Some(result) = final_readiness.get(&number)
        {
            return result.clone();
        }
        if self.ever_resolved.contains(&number) {
            return Ok(());
        }
        if let Status::Failed { reason, .. } = &self.status {
            return Err(Arc::clone(reason));
        }
        let states = || {
            self.status
                .isolates()
                .values()
                .filter_map(|isolate| isolate.sites.get(&number))
                .flat_map(|site| &site.placements)
                .map(|placement| &placement.state)
        };
        if states().any(|state| matches!(state, SiteState::Resolved)) {
            return Ok(());
        }
        if states().any(|state| matches!(state, SiteState::Requested(_))) {
            return Err("waiting for Node's inspector to set the breakpoint".into());
        }
        if let Some(SiteState::Refused(reason)) =
            states().find(|state| matches!(state, SiteState::Refused(_)))
        {
            return Err(Arc::clone(reason));
        }
        if self
            .status
            .isolates()
            .values()
            .any(|isolate| isolate.sites.contains_key(&number))
        {
            let function = self.desired.iter().find_map(|arm| match &arm.place {
                ManagedPlace::Function { name } if arm.number == number => Some(name),
                _ => None,
            });
            return Err(function.map_or_else(
                || self.unloaded(number),
                |name| {
                    format!(
                        "no script that has loaded has a function named {name}; microscope \
                         looks in each script as it loads"
                    )
                    .into()
                },
            ));
        }
        match &self.status {
            Status::Awaited {
                unstarted: Some(why),
                ..
            } => Err(format!("Node's inspector has not started; {why}").into()),
            Status::Unknown
            | Status::Awaited {
                unstarted: None, ..
            } => Err("Node's inspector has not started yet".into()),
            Status::Listed(..) | Status::Connecting(..) => {
                Err("Node's inspector is not connected".into())
            }
            Status::Connected(..) => {
                Err("waiting for Node's inspector to name its isolates".into())
            }
            Status::Failed { reason, .. } => Err(Arc::clone(reason)),
        }
    }
}

impl Inspector {
    fn unloaded(&self, number: u64) -> Arc<str> {
        const UNLOADED: &str = "no script by that name has loaded yet";
        let Some(path) = self.desired.iter().find_map(|arm| match &arm.place {
            ManagedPlace::Line { path, .. } if arm.number == number => Some(path),
            _ => None,
        }) else {
            return UNLOADED.into();
        };
        let depth = (!path.starts_with('/')).then(|| path.split('/').count());
        let loaded = (self.status.isolates().values())
            .flat_map(|isolate| isolate.scripts.values())
            .filter(|url| !url.is_empty() && !url.starts_with("node:"))
            .map(|url| {
                let script = inspector_protocol::script_path(url);
                let parts = script.split('/').collect::<Vec<_>>();
                let start = depth.map_or(0, |depth| parts.len().saturating_sub(depth));
                #[expect(clippy::indexing_slicing, reason = "start <= parts.len()")]
                let named = &parts[start..];
                named.join("/")
            })
            .collect::<BTreeSet<_>>();
        crate::suggest::did_you_mean(path, loaded.iter().map(String::as_str)).map_or_else(
            || UNLOADED.into(),
            |hint| format!("{UNLOADED}; {hint}").into(),
        )
    }
}

pub(in crate::control) fn arm_inspector<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    arming: &Arming<'_>,
) -> std::result::Result<(), Arc<str>> {
    if arming.assignment.is_some() {
        return Err("microscope cannot yet assign in JavaScript".into());
    }
    let inferior = ctrl
        .session
        .inferior()
        .ok_or_else(|| Arc::<str>::from("the process is gone"))?;
    let main = inferior.main_thread;
    let received =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .and_then(|bound| {
                let entry = bound
                    .model
                    .native_inspector()?
                    .inspector_message_received()?;
                bound.module.virtual_address(entry).ok()
            });
    let inferior = ctrl
        .session
        .inferior_mut()
        .ok_or_else(|| Arc::<str>::from("the process is gone"))?;
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .entry(runtime)
        .or_default();
    inspector.step = match (arming.step, inspector.step.take()) {
        (None, _) => None,
        (Some(step), Some(stepping)) if stepping.number == step.number => Some(stepping),
        (Some(step), _) if step.returning => {
            Some(super::addons::returning(inspector.through.take(), step)?)
        }
        (Some(step), _) => Some(super::steps::stepping(
            inspector.status.isolates(),
            step,
            main,
        )?),
    };
    let number = inspector
        .step
        .as_ref()
        .filter(|step| step.command == inspector_protocol::PAUSE && !step.sent)
        .map(|step| step.number);
    if inspector.gate.as_ref().map(|gate| gate.number) != number {
        inspector.gate = number.and_then(|number| {
            if received.is_none() {
                record!("Node names no MessageReceived; a step from a native stop may pause late");
            }
            Some(super::steps::Gate::new(number, received?))
        });
    }
    inspector.desired = arming.breakpoints.to_vec();
    inspector.pausing = inspector_protocol::pause_state(arming.exceptions);
    super::steps::sync_step_gates(ctrl, true)
        .map_err(|error| Arc::<str>::from(error.to_string()))?;
    sync_inspector(ctrl, runtime);
    Ok(())
}
pub(super) fn sync_inspector<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId) {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return;
    };
    let (Some(inspector), maps) = (inspectors.records.get_mut(&runtime), &inspectors.maps) else {
        return;
    };

    let step = inspector.step.as_ref().map(|step| step.number);
    let Some((link, isolates)) = inspector.status.connected_mut() else {
        if let Status::Listed(server) = &inspector.status {
            let server = server.clone();
            super::open_connection(ctrl, runtime, server);
        }
        return;
    };
    let desired = inspector
        .desired
        .iter()
        .map(|arm| (arm.number, arm))
        .collect::<BTreeMap<_, _>>();
    for (session, isolate) in isolates {
        let target = Target {
            connection: &link.connection,
            session,
            maps,
        };
        if step != isolate.landing.step {
            isolate.withdraw_landing(&target);
        }
        sync_isolate(&target, isolate, &desired, inspector.pausing);
    }
}
pub(super) fn script_mapped<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    id: &str,
    url: &str,
    map: &str,
) {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return;
    };
    let path = Arc::<str>::from(inspector_protocol::script_path(url));
    if inspectors
        .maps
        .get(&path)
        .is_none_or(|known| !known.is(map))
    {
        inspectors.maps.insert(
            Arc::clone(&path),
            maps::ScriptMap::new(Arc::clone(&path), map.into()),
        );
    }
    let (Some(inspector), maps) = (inspectors.records.get_mut(&runtime), &inspectors.maps) else {
        return;
    };
    let Some((link, isolate)) = inspector.status.connected_isolate(session) else {
        return;
    };
    let target = Target {
        connection: &link.connection,
        session,
        maps,
    };
    let script = (Arc::<str>::from(id), path);
    let Some(local_sources) = maps.get(&script.1).and_then(|map| {
        map.map().ok()?;
        Some(map.local_sources())
    }) else {
        return;
    };
    for arm in &inspector.desired {
        let (ManagedPlace::Line { path, line }, Some(site)) =
            (&arm.place, isolate.sites.get_mut(&arm.number))
        else {
            continue;
        };
        if maps::names(Path::new(&*script.1), Path::new(&**path))
            && maps
                .get(&script.1)
                .is_some_and(|map| map.has_source(Path::new(&**path)))
        {
            withdraw_by_path(&target, site);
        }
        place_mapped(&target, site, &script, Path::new(&**path), *line);
    }
    for original in local_sources {
        super::publish_script_loaded(ctrl, original);
    }
    super::super::breakpoints::publish_breakpoints_changed(ctrl);
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(super) fn breakpoint_set<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    id: RequestId,
    result: std::result::Result<serde_json::Value, super::super::cdp::CdpError>,
) -> crate::Result<()> {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return Ok(());
    };
    let (Some(inspector), maps) = (inspectors.records.get_mut(&runtime), &inspectors.maps) else {
        return Ok(());
    };
    let Some((link, isolates)) = inspector.status.connected_mut() else {
        record!("inspector reply {id:?}: {result:?}");
        return Ok(());
    };
    let connection = &link.connection;
    for (session, isolate) in isolates {
        if isolate.withdrawn.remove(&id) {
            if let Ok(set) = &result
                && let Some(breakpoint) = set["breakpointId"].as_str()
            {
                remove(connection, session, breakpoint);
            }
            return Ok(());
        }
        let asked = |placement: &&mut Placement| matches!(placement.state, SiteState::Requested(request) if request == id);
        let sentinel = isolate.sentinel.as_mut().map(|it| &mut it.placement);
        if let Some(placement) = sentinel.filter(asked) {
            answer(placement, result);
            return Ok(());
        }
        if let Some(placement) = isolate.landing.placements().iter_mut().find(asked) {
            answer(placement, result);
            return Ok(());
        }
        let loader = isolate.loader.placements().find(asked);
        if let Some(placement) = loader {
            answer(placement, result);
            let refused = matches!(placement.state, SiteState::Refused(_));
            if refused {
                let target = Target {
                    connection,
                    session,
                    maps,
                };
                (isolate.loader).sync(&target, &mut isolate.withdrawn, None);
                isolate.loader = Loader::Missing;
                sync_inspector(ctrl, runtime);
            }
            return Ok(());
        }
        for (number, site) in &mut isolate.sites {
            let Some((index, placement)) = site.placements.iter_mut().enumerate().find(|(_, placement)| {
                matches!(placement.state, SiteState::Requested(request) | SiteState::Withdrawn(request) if request == id)
            }) else {
                continue;
            };
            if matches!(placement.state, SiteState::Withdrawn(_)) {
                if let Ok(set) = &result
                    && let Some(breakpoint) =
                        set.get("breakpointId").and_then(serde_json::Value::as_str)
                {
                    remove(connection, session, breakpoint);
                }
                site.placements.remove(index);
                return Ok(());
            }
            answer(placement, result);
            let resolved_number = matches!(placement.state, SiteState::Resolved).then_some(*number);
            record!("location {number} is {:?}", placement.state);
            let deferred = isolate
                .ready_deferred()
                .map(|pause| (session.clone(), pause));
            if let Some(resolved_number) = resolved_number {
                inspector.ever_resolved.insert(resolved_number);
            }
            super::super::breakpoints::publish_breakpoints_changed(ctrl);
            if let Some((session, pause)) = deferred {
                return super::pauses::inspector_paused(ctrl, runtime, &session, &pause);
            }
            return Ok(());
        }
    }
    record!("inspector reply {id:?}: {result:?}");
    Ok(())
}

pub(in crate::control) fn inspector_readiness<P: TargetRead>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
    number: u64,
) -> Option<std::result::Result<(), Arc<str>>> {
    let inspector = ctrl
        .session
        .inferior()?
        .runtimes
        .inspectors
        .records
        .get(&runtime)?;
    Some(inspector.readiness(number))
}

pub(super) struct Target<'a> {
    pub(super) connection: &'a Connection,
    pub(super) session: &'a Session,
    pub(super) maps: &'a BTreeMap<Arc<str>, maps::ScriptMap>,
}

impl Target<'_> {
    pub(super) fn send(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RequestId, Arc<str>> {
        send(self.connection, self.session, method, params)
            .map_err(|error| error.to_string().into())
    }

    pub(super) fn place(&self, method: &str, params: serde_json::Value) -> Placement {
        Placement {
            id: None,
            state: match self.send(method, params) {
                Ok(request) => SiteState::Requested(request),
                Err(reason) => SiteState::Refused(reason),
            },
            mapped: None,
            actual: None,
        }
    }

    /// Sets a breakpoint at one of the places where V8 says it can pause.
    pub(super) fn breakpoint_at(&self, place: &serde_json::Value, condition: &str) -> Placement {
        let location = serde_json::json!({
            "scriptId": place["scriptId"],
            "lineNumber": place["lineNumber"],
            "columnNumber": place["columnNumber"],
        });
        self.place(
            inspector_protocol::SET_BREAKPOINT_AT,
            serde_json::json!({ "location": location, "condition": condition }),
        )
    }

    /// Removes a placement now, or once V8 answers the request for it.
    pub(super) fn withdraw(&self, placement: Placement, withdrawn: &mut BTreeSet<RequestId>) {
        if let Some(id) = placement.id {
            remove(self.connection, self.session, &id);
        } else if let SiteState::Requested(request) | SiteState::Withdrawn(request) =
            placement.state
        {
            withdrawn.insert(request);
        }
    }
}

fn sync_isolate(
    target: &Target<'_>,
    isolate: &mut Isolate,
    desired: &BTreeMap<u64, &ManagedArm>,
    pausing: &'static str,
) {
    if isolate.told != Some(pausing) && !pausing.is_empty() {
        let _ = target.send(
            inspector_protocol::PAUSE_ON_EXCEPTIONS,
            serde_json::json!({ "state": pausing }),
        );
        isolate.told = Some(pausing);
    }
    let mut lines = desired
        .values()
        .filter_map(|arm| match &arm.place {
            ManagedPlace::Line { path, .. } => Some(Path::new(&**path)),
            ManagedPlace::Function { .. } => None,
        })
        .peekable();
    let mapped = (lines.peek().is_some()).then(|| lines.any(maps::in_node_modules));
    let text = functions::pattern(desired.values().copied());
    let scripts = text.as_ref().map(|_| true).or(mapped);
    let wanted = scripts.map(|_| Wanted { mapped, text });
    (isolate.loader).sync(target, &mut isolate.withdrawn, wanted);
    sync_sentinel(target, isolate, scripts);
    let gone = isolate
        .sites
        .keys()
        .filter(|number| !desired.contains_key(number))
        .copied()
        .collect::<Vec<_>>();
    for number in gone {
        for placement in isolate.sites.remove(&number).unwrap_or_default().placements {
            target.withdraw(placement, &mut isolate.withdrawn);
        }
    }

    for (&number, arm) in desired {
        if isolate.sites.contains_key(&number) {
            continue;
        }
        let mut site = Site::default();
        match &arm.place {
            ManagedPlace::Line { path, line } => {
                let mapped = isolate
                    .scripts
                    .iter()
                    .filter_map(|(id, url)| {
                        let path = inspector_protocol::script_path(url);
                        let (path, map) = target.maps.get_key_value(&*path)?;
                        map.map().ok()?;
                        Some((Arc::clone(id), Arc::clone(path)))
                    })
                    .collect::<Vec<_>>();
                if !mapped.iter().any(|(_, script)| {
                    maps::names(Path::new(&**script), Path::new(&**path))
                        && target
                            .maps
                            .get(script)
                            .is_some_and(|map| map.has_source(Path::new(&**path)))
                }) {
                    site.placements.push(target.place(
                        inspector_protocol::SET_BREAKPOINT,
                        serde_json::json!({
                            "urlRegex": protocol::url_pattern(path),
                            "lineNumber": line.saturating_sub(1),
                        }),
                    ));
                }
                for script in &mapped {
                    place_mapped(target, &mut site, script, Path::new(&**path), *line);
                }
            }
            ManagedPlace::Function { .. } => isolate.search.begin_again(&isolate.scripts),
        }
        isolate.sites.insert(number, site);
    }
    functions::search(target, &mut isolate.search, desired.values().copied());
}

/// `scripts` says whether breakpoints may be in `node_modules`, and is `None` if there are none.
fn sync_sentinel(target: &Target<'_>, isolate: &mut Isolate, scripts: Option<bool>) {
    let pattern = match (scripts, &isolate.loader) {
        (None, _) => None,
        // Which scripts it is to pause in is not known yet.
        (Some(_), Loader::Sought { .. }) => return,
        (Some(node_modules), Loader::Found { .. }) => {
            Some(maps::sentinel_pattern(false, node_modules))
        }
        (Some(node_modules), Loader::Missing) => Some(maps::sentinel_pattern(true, node_modules)),
    };
    let pattern = pattern.map(|pattern| maps::leaving_out(pattern, &isolate.unwatched));
    if isolate.sentinel.as_ref().map(|sentinel| &sentinel.pattern) == pattern.as_ref() {
        return;
    }
    if let Some(sentinel) = isolate.sentinel.take() {
        target.withdraw(sentinel.placement, &mut isolate.withdrawn);
    }
    let Some(pattern) = pattern else {
        return;
    };
    let placement = target.place(
        inspector_protocol::SET_BREAKPOINT,
        serde_json::json!({ "urlRegex": pattern, "lineNumber": 0, "columnNumber": 0 }),
    );
    isolate.sentinel = Some(Sentinel { pattern, placement });
}

fn place_mapped(
    target: &Target<'_>,
    site: &mut Site,
    (script, path_of_script): &(Arc<str>, Arc<str>),
    path: &Path,
    line: u32,
) {
    let Some(map) = target.maps.get(path_of_script) else {
        return;
    };
    for position in map.positions(path, line) {
        place_at(target, site, script, position);
    }
    record!("the source map of {path_of_script}: {:?}", map.map().err());
}

pub(super) fn place_at(
    target: &Target<'_>,
    site: &mut Site,
    script: &Arc<str>,
    position: Position,
) {
    let at = Some((Arc::clone(script), position));
    if (site.placements.iter()).any(|placement| placement.mapped == at) {
        return;
    }
    let placement = target.place(
        inspector_protocol::SET_BREAKPOINT_AT,
        serde_json::json!({ "location": protocol::location(script, position) }),
    );
    site.placements.push(Placement {
        mapped: at,
        ..placement
    });
}

fn withdraw_by_path(target: &Target<'_>, site: &mut Site) {
    site.placements.retain_mut(|placement| {
        if placement.mapped.is_some() {
            return true;
        }
        match &placement.state {
            SiteState::Requested(request) => {
                placement.state = SiteState::Withdrawn(*request);
                true
            }
            SiteState::Withdrawn(_) => true,
            _ => {
                if let Some(id) = &placement.id {
                    remove(target.connection, target.session, id);
                }
                false
            }
        }
    });
}

fn answer(
    placement: &mut Placement,
    result: std::result::Result<serde_json::Value, super::super::cdp::CdpError>,
) {
    match result {
        Ok(set) => {
            placement.id = set
                .get("breakpointId")
                .and_then(serde_json::Value::as_str)
                .map(Arc::from);
            placement.actual = set
                .pointer("/actualLocation/lineNumber")
                .and_then(serde_json::Value::as_u64)
                .zip(
                    set.pointer("/actualLocation/columnNumber")
                        .and_then(serde_json::Value::as_u64),
                );
            let placed = set
                .get("locations")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|locations| !locations.is_empty())
                || set.get("actualLocation").is_some();
            placement.state = if placed {
                SiteState::Resolved
            } else {
                SiteState::Unresolved
            };
        }
        Err(error) => placement.state = SiteState::Refused(error.to_string().into()),
    }
}

impl Isolate {
    pub(super) fn ready_deferred(&mut self) -> Option<serde_json::Value> {
        let waits = self.search.is_under_way()
            || self.deferred.as_ref().is_some_and(|pause| {
                awaits_mapped(self.sites.values().flat_map(|site| &site.placements), pause)
            });
        if waits { None } else { self.deferred.take() }
    }
}

pub(super) fn awaits_mapped<'a>(
    mut placements: impl Iterator<Item = &'a Placement>,
    pause: &serde_json::Value,
) -> bool {
    let script = pause
        .pointer("/callFrames/0/location/scriptId")
        .and_then(serde_json::Value::as_str);
    placements.any(|placement| {
        matches!(placement.state, SiteState::Requested(_))
            && placement
                .mapped
                .as_ref()
                .is_some_and(|(id, _)| Some(&**id) == script)
    })
}

fn remove(connection: &Connection, session: &Session, id: &str) {
    let _ = send(
        connection,
        session,
        inspector_protocol::REMOVE_BREAKPOINT,
        serde_json::json!({ "breakpointId": id }),
    );
}
