//! Sub-engines decomposing live [`super::Controller`] and [`super::Inferior`] state
//! into explicit session-persistent specs vs. per-process state.
//!
//! Each sub-engine is a disjoint sibling field on `Controller` / `Inferior` so
//! operations can take disjoint borrows instead of `&mut Controller<P>`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;

use crate::protocol::{Catchpoint, CatchpointId, ExecutionId};
use crate::{LoadBias, ModuleId, ModuleImage, RuntimeId, VirtualAddress};

use super::signals::SignalPolicies;
use super::{
    BreakpointSite, MainProgram, RuntimeModule, WatchState, assignments, breakpoints, code_copies,
    exceptions, holdings, indirect, inspector, language_exceptions, managed, node_launch,
    python_launch, runtime_agents, runtimes, watchpoints,
};
use crate::target::traits::ModuleMapping;

/// Session-persistent executable metadata paired with per-process dynamic
/// modules, mappings, V8 code copies, and landing-pad caches.
pub struct ModuleRegistry {
    // Session-persistent spec / launch metadata
    pub(crate) main: MainProgram,
    pub(crate) launched: MainProgram,
    pub(crate) program: watch::Sender<Arc<ModuleImage>>,
    pub(crate) launch_path: Arc<PathBuf>,
    pub(crate) expected_process_start_time: Option<u64>,
    pub(crate) debug_files: crate::debug_info::DebugFileSearch,
    pub(crate) kept: Option<crate::backend::KeptModules>,

    // Per-process dynamic state (reset on exit / exec / detach)
    pub(crate) loaded: BTreeMap<ModuleId, RuntimeModule>,
    pub(crate) mapped: BTreeMap<ModuleMapping, (PathBuf, LoadBias)>,
    pub(crate) code_copies: BTreeMap<(u64, u64), code_copies::Copy>,
    pub(crate) next_module_id: u32,
    pub(crate) next_image_id: u32,
    pub(super) landing_pad_cache: exceptions::LandingPadCache,
}

impl ModuleRegistry {
    pub(crate) fn new(
        main: MainProgram,
        main_module: RuntimeModule,
        program: watch::Sender<Arc<ModuleImage>>,
        launch_path: Arc<PathBuf>,
        expected_process_start_time: Option<u64>,
        debug_files: crate::debug_info::DebugFileSearch,
        kept: Option<crate::backend::KeptModules>,
    ) -> Self {
        let next_image_id = kept.as_ref().map_or(1, |kept| kept.next_image().max(1));
        Self {
            launched: main.clone(),
            main,
            program,
            launch_path,
            expected_process_start_time,
            debug_files,
            kept,
            loaded: BTreeMap::from([(main_module.loaded.id, main_module)]),
            mapped: BTreeMap::new(),
            code_copies: BTreeMap::new(),
            next_module_id: 1,
            next_image_id,
            landing_pad_cache: RefCell::default(),
        }
    }

    pub(crate) fn anonymous_code_modules(&self) -> BTreeSet<ModuleId> {
        self.code_copies
            .values()
            .filter_map(|copy| match *copy {
                code_copies::Copy::Of { module, .. } | code_copies::Copy::Runtime { module } => {
                    Some(module)
                }
                code_copies::Copy::None => None,
            })
            .collect()
    }

    pub(crate) fn generated_code_modules(&self) -> BTreeSet<ModuleId> {
        self.code_copies
            .values()
            .filter_map(|copy| match *copy {
                code_copies::Copy::Runtime { module } => Some(module),
                code_copies::Copy::Of { .. } | code_copies::Copy::None => None,
            })
            .collect()
    }

    pub(crate) fn locate_tls(&mut self, link_maps: &[(LoadBias, VirtualAddress)]) {
        super::modules::locate_tls_modules_in(
            self.main.c_library,
            self.main.id,
            &mut self.loaded,
            link_maps,
        );
    }
}

/// Session-persistent user trap specifications (breakpoints, catchpoints,
/// signal policies, exec stop mode) that survive across restarts and re-attaches.
#[derive(Default)]
pub struct TrapManager {
    pub(crate) breakpoints: breakpoints::UserBreakpoints,
    pub(crate) frozen_exit_locations:
        BTreeMap<crate::BreakpointId, Arc<[crate::ResolvedBreakpointLocation]>>,
    pub(crate) next_breakpoint_id: u64,
    pub(crate) next_watchpoint_id: u64,
    pub(crate) catchpoints: BTreeMap<CatchpointId, Catchpoint>,
    pub(crate) next_catchpoint_id: u64,
    pub(crate) signals: SignalPolicies,
    pub(crate) exec_stops: bool,
}

impl TrapManager {
    pub(crate) fn for_os(os: crate::TargetOs) -> Self {
        Self {
            breakpoints: breakpoints::UserBreakpoints::default(),
            frozen_exit_locations: BTreeMap::new(),
            next_breakpoint_id: 1,
            next_watchpoint_id: 1,
            catchpoints: BTreeMap::new(),
            next_catchpoint_id: 1,
            signals: SignalPolicies::for_os(os),
            exec_stops: false,
        }
    }
}

/// Per-process installed trap sites (`0xcc` sites, `DR0..DR3` watchpoints,
/// stack-move / interpreted-move / managed runtime sites). Dropped with `Inferior`.
#[derive(Default)]
pub struct ProcessTraps {
    pub(crate) breakpoints: BTreeMap<VirtualAddress, BreakpointSite>,
    pub(crate) plan_sites: BTreeMap<ExecutionId, BTreeSet<VirtualAddress>>,
    pub(crate) former_sites: BTreeMap<VirtualAddress, crate::arch::SavedTrap>,
    pub(crate) loader_site: Option<VirtualAddress>,
    pub(crate) watch: WatchState,
    pub(super) stack_moves: watchpoints::StackMoves,
    pub(super) interpreted_moves: watchpoints::InterpretedMoves,
    pub(super) managed: managed::ManagedSites,
}

impl ProcessTraps {
    pub(super) fn watch_set_aside(&self, record: &super::WatchRecord) -> bool {
        self.stack_moves.sets_aside(record.task)
            || self.interpreted_moves.sets_aside(&record.watchpoint.scope)
    }
}

/// Session-persistent stepping configuration (`runtime`, `step_skips`).
#[derive(Default)]
pub struct StepEngine {
    pub(crate) runtime: crate::StepRuntime,
    pub(crate) step_skips: crate::StepSkips,
}

/// Per-process in-flight runtime stepping, assignment, and indirect-call state.
/// Dropped with `Inferior`.
#[derive(Default)]
pub struct ProcessSteps {
    pub(crate) next_runtime_step: u64,
    pub(crate) runtime_step: Option<(RuntimeId, crate::runtime_model::RuntimeStep)>,
    pub(crate) pending_returned: Option<(
        RuntimeId,
        crate::ThreadId,
        crate::runtime_model::RuntimeReturned,
    )>,
    pub(crate) next_runtime_assignment: u64,
    pub(crate) runtime_assignment: Option<(RuntimeId, crate::runtime_model::RuntimeAssignment)>,
    pub(super) assignment: Option<assignments::PendingAssignment>,
    pub(crate) next_runtime_eval: u64,
    pub(crate) runtime_eval: Option<(RuntimeId, crate::runtime_model::RuntimeEval)>,
    pub(super) eval_call: Option<super::eval_call::PendingEval>,
    pub(super) indirect: indirect::IndirectFunctions,
}

/// Session-persistent runtime configuration (`exception_stops`) and per-image
/// `RuntimeModel` binding cache.
#[derive(Default)]
pub struct RuntimeCoordinator {
    pub(crate) exception_stops: crate::ExceptionStops,
    pub(crate) models: runtimes::RuntimeCache,
}

/// Per-process runtime hooks, injected Python debug agents, Node CDP inspectors,
/// and persistent per-process isolate/interpreter numbering. Dropped with `Inferior`.
#[derive(Default)]
pub struct ProcessRuntimes {
    pub(super) hooks: BTreeMap<VirtualAddress, language_exceptions::HookSite>,
    pub(super) agents: BTreeMap<RuntimeId, runtime_agents::Installation>,
    pub(super) agent_pause: Option<std::time::Instant>,
    pub(crate) python_launch: Option<std::result::Result<python_launch::PythonLaunch, Arc<str>>>,
    pub(crate) node_launch: Option<std::result::Result<node_launch::NodeLaunch, Arc<str>>>,
    pub(super) inspectors: inspector::Inspectors,
    pub(crate) holdings: RefCell<holdings::HoldingNumbers>,
}
