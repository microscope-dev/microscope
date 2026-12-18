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

use super::modules::ModuleMapping;
use super::signals::SignalPolicies;
use super::{
    BreakpointSite, MainProgram, RuntimeModule, WatchState, assignments, breakpoints, code_copies,
    exceptions, holdings, indirect, inspector, interpreted_watches, language_exceptions, managed,
    node_launch, python_launch, runtime_agents, runtimes, stack_watches,
};

/// Session-persistent executable metadata paired with per-process dynamic
/// modules, mappings, V8 code copies, and landing-pad caches.
pub(super) struct ModuleRegistry {
    // Session-persistent spec / launch metadata
    pub(super) main: MainProgram,
    pub(super) launched: MainProgram,
    pub(super) program: watch::Sender<Arc<ModuleImage>>,
    pub(super) launch_path: Arc<PathBuf>,
    pub(super) expected_process_start_time: Option<u64>,
    pub(super) debug_files: crate::debug_info::DebugFileSearch,
    pub(super) kept: Option<crate::backend::KeptModules>,

    // Per-process dynamic state (reset on exit / exec / detach)
    pub(super) loaded: BTreeMap<ModuleId, RuntimeModule>,
    pub(super) mapped: BTreeMap<ModuleMapping, (PathBuf, LoadBias)>,
    pub(super) code_copies: BTreeMap<(u64, u64), code_copies::Copy>,
    pub(super) next_module_id: u32,
    pub(super) next_image_id: u32,
    pub(super) landing_pad_cache: exceptions::LandingPadCache,
}

impl ModuleRegistry {
    pub(super) fn new(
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

    pub(super) fn anonymous_code_modules(&self) -> BTreeSet<ModuleId> {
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

    pub(super) fn generated_code_modules(&self) -> BTreeSet<ModuleId> {
        self.code_copies
            .values()
            .filter_map(|copy| match *copy {
                code_copies::Copy::Runtime { module } => Some(module),
                code_copies::Copy::Of { .. } | code_copies::Copy::None => None,
            })
            .collect()
    }

    pub(super) fn locate_tls(&mut self, link_maps: &[(LoadBias, VirtualAddress)]) {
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
pub(super) struct TrapManager {
    pub(super) breakpoints: breakpoints::UserBreakpoints,
    pub(super) next_breakpoint_id: u64,
    pub(super) next_watchpoint_id: u64,
    pub(super) catchpoints: BTreeMap<CatchpointId, Catchpoint>,
    pub(super) next_catchpoint_id: u64,
    pub(super) signals: SignalPolicies,
    pub(super) exec_stops: bool,
}

impl TrapManager {
    pub(super) fn new() -> Self {
        Self {
            breakpoints: breakpoints::UserBreakpoints::default(),
            next_breakpoint_id: 1,
            next_watchpoint_id: 1,
            catchpoints: BTreeMap::new(),
            next_catchpoint_id: 1,
            signals: SignalPolicies::default(),
            exec_stops: false,
        }
    }
}

/// Per-process installed trap sites (`0xcc` sites, `DR0..DR3` watchpoints,
/// stack-move / interpreted-move / managed runtime sites). Dropped with `Inferior`.
#[derive(Default)]
pub(super) struct ProcessTraps {
    pub(super) breakpoints: BTreeMap<VirtualAddress, BreakpointSite>,
    pub(super) plan_sites: BTreeMap<ExecutionId, BTreeSet<VirtualAddress>>,
    pub(super) former_sites: BTreeMap<VirtualAddress, crate::arch::SavedTrap>,
    pub(super) loader_site: Option<VirtualAddress>,
    pub(super) watch: WatchState,
    pub(super) stack_moves: stack_watches::StackMoves,
    pub(super) interpreted_moves: interpreted_watches::InterpretedMoves,
    pub(super) managed: managed::ManagedSites,
}

/// Session-persistent stepping configuration (`step_into_runtime`, `step_skips`).
#[derive(Default)]
pub(super) struct StepEngine {
    pub(super) step_into_runtime: bool,
    pub(super) step_skips: crate::StepSkips,
}

/// Per-process in-flight runtime stepping, assignment, and indirect-call state.
/// Dropped with `Inferior`.
#[derive(Default)]
pub(super) struct ProcessSteps {
    pub(super) next_runtime_step: u64,
    pub(super) runtime_step: Option<(RuntimeId, crate::runtime_model::RuntimeStep)>,
    pub(super) next_runtime_assignment: u64,
    pub(super) runtime_assignment: Option<(RuntimeId, crate::runtime_model::RuntimeAssignment)>,
    pub(super) assignment: Option<assignments::PendingAssignment>,
    pub(super) indirect: indirect::IndirectFunctions,
}

/// Session-persistent runtime configuration (`exception_stops`) and per-image
/// `RuntimeModel` binding cache.
#[derive(Default)]
pub(super) struct RuntimeCoordinator {
    pub(super) exception_stops: crate::ExceptionStops,
    pub(super) models: runtimes::RuntimeCache,
}

/// Per-process runtime hooks, injected Python debug agents, Node CDP inspectors,
/// and persistent per-process isolate/interpreter numbering. Dropped with `Inferior`.
#[derive(Default)]
pub(super) struct ProcessRuntimes {
    pub(super) hooks: BTreeMap<VirtualAddress, language_exceptions::HookSite>,
    pub(super) agents: BTreeMap<RuntimeId, runtime_agents::Installation>,
    pub(super) python_launch: Option<std::result::Result<python_launch::PythonLaunch, Arc<str>>>,
    pub(super) node_launch: Option<std::result::Result<node_launch::NodeLaunch, Arc<str>>>,
    pub(super) inspectors: inspector::Inspectors,
    pub(super) holdings: RefCell<holdings::HoldingNumbers>,
}
