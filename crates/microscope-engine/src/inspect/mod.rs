//! Platform-neutral read-only inspection over a stopped process or core dump.
//!
//! All inspection entry points operate on a transient [`TargetView`] built by
//! borrowing disjoint session and stop state (from either a live `Controller`
//! or a `PostMortemDriver`) without owning `ptrace`, breakpoints, or channel state.

use std::collections::BTreeMap;
use std::sync::Arc;

use nix::unistd::Pid;

use crate::backend::linux::native::InspectionOps;
use crate::backend::linux::{
    BreakpointSite, LinuxError, MainProgram, PublicStop, RuntimeModule, backend_error,
    debug_thread_id, process_id, selected_frame,
};
use crate::protocol::StopId;
use crate::unwind::{UnwindModule, unwind_module_for};
use crate::{
    AddressDescription, Error, LoadedModule, LoadedModuleRecord, LoadedModuleSnapshot,
    ModuleAddress, ModuleId, Result, StoppedSelection, VirtualAddress,
};

pub mod activation;
pub mod disassembly;
pub mod holdings;
pub mod memory;
pub mod stack_start;

/// Read-only view of the threads belonging to a stopped process or core dump.
pub trait ThreadSet {
    fn contains(&self, pid: Pid) -> bool;
    fn is_stopped(&self, pid: Pid) -> bool;
}

/// Checks whether a higher-priority run-control request is waiting to preempt
/// a long-running view or expression evaluation.
pub trait InterruptSource {
    fn is_interrupted(&self) -> bool;
}

/// Disjoint borrow of per-process inspection state (present whenever a target
/// process or core dump is loaded).
pub struct ProcessView<'a> {
    pub tgid: Pid,
    pub loaded_module: LoadedModule,
    pub unfollowed_exec: Option<&'a str>,
    pub stop: Option<&'a PublicStop>,
    pub threads: &'a dyn ThreadSet,
    pub breakpoints: &'a BTreeMap<VirtualAddress, BreakpointSite>,
}

impl<'a> ProcessView<'a> {
    pub fn validate_process(&self, requested: crate::protocol::ProcessId) -> Result<()> {
        if process_id(self.tgid) == requested {
            Ok(())
        } else {
            Err(Error::NotRunning)
        }
    }

    pub fn validate_public_stop(&self, requested: Option<StopId>) -> Result<&'a PublicStop> {
        match (self.stop, requested) {
            (Some(current), Some(requested)) if current.id == requested => Ok(current),
            (Some(_), Some(_)) => Err(Error::StaleStop),
            (Some(current), None) => Ok(current),
            (None, _) => Err(Error::NotStopped),
        }
    }

    pub fn validate_image_current(&self) -> Result<()> {
        if let Some(reason) = self.unfollowed_exec {
            return Err(backend_error(LinuxError::UnsupportedExec(
                reason.to_owned(),
            )));
        }

        Ok(())
    }

    pub fn validate_stopped_thread(&self, pid: Pid) -> Result<()> {
        if !self.threads.contains(pid) {
            return Err(Error::UnknownThread(debug_thread_id(pid)));
        }
        if self.threads.is_stopped(pid) {
            Ok(())
        } else {
            Err(Error::NotStopped)
        }
    }
}

/// Transient, zero-allocation borrow of everything needed to inspect a target
/// (live stopped process or post-mortem core dump).
pub struct TargetView<'a, P: InspectionOps> {
    pub ptrace: &'a P,
    pub main: &'a MainProgram,
    pub modules: &'a BTreeMap<ModuleId, RuntimeModule>,
    pub revision: u64,
    pub process: Option<ProcessView<'a>>,
}

impl<'a, P: InspectionOps> TargetView<'a, P> {
    pub fn process(&self) -> Result<&ProcessView<'a>> {
        self.process.as_ref().ok_or(Error::NotRunning)
    }

    pub fn stopped_process(&self, stop_id: StopId, pid: Pid) -> Result<&ProcessView<'a>> {
        let process = self.process()?;
        process.validate_public_stop(Some(stop_id))?;
        process.validate_stopped_thread(pid)?;
        process.validate_image_current()?;
        Ok(process)
    }

    pub fn unwind_modules(&self, process: &ProcessView<'_>) -> Vec<UnwindModule<'a>> {
        let main = UnwindModule {
            loaded: process.loaded_module,
            image: &self.main.image,
            unwind: self.main.unwind.as_ref(),
        };

        std::iter::once(main)
            .chain(
                self.modules
                    .values()
                    .filter(|module| module.loaded.id != process.loaded_module.id)
                    .map(|module| UnwindModule {
                        loaded: module.loaded,
                        image: &module.image,
                        unwind: module.unwind.as_ref(),
                    }),
            )
            .collect()
    }

    pub fn loaded_module(&self) -> Result<LoadedModule> {
        self.process().map(|process| process.loaded_module)
    }

    pub fn loaded_modules(&self) -> Result<LoadedModuleSnapshot> {
        self.process()?;
        Ok(LoadedModuleSnapshot {
            revision: self.revision,
            modules: self
                .modules
                .values()
                .map(|module| LoadedModuleRecord {
                    module: module.loaded,
                    path: Arc::new(module.image.path().to_owned()),
                })
                .collect::<Vec<_>>()
                .into(),
            main: self.main.id,
        })
    }

    pub fn stopped_selection(&self) -> Result<StoppedSelection> {
        let process = self.process()?;
        let stop = process.stop.ok_or(Error::NotStopped)?;
        Ok(StoppedSelection {
            process: process_id(process.tgid),
            stop: stop.id,
            execution: stop.selected,
            frame: selected_frame(stop),
            interpreted: false,
        })
    }

    pub fn describe_address(
        &self,
        stop_id: StopId,
        address: VirtualAddress,
    ) -> Result<AddressDescription> {
        let process = self.process()?;
        process.validate_public_stop(Some(stop_id))?;
        process.validate_image_current()?;
        let modules = self.unwind_modules(process);
        Ok(describe_address_in_modules(&modules, address))
    }
}

pub fn describe_address_in_modules(
    modules: &[UnwindModule<'_>],
    address: VirtualAddress,
) -> AddressDescription {
    AddressDescription {
        address,
        module: unwind_module_for(modules, address).map(|(module, image_address)| ModuleAddress {
            module: module.loaded.id,
            path: module.image.path_arc(),
            image: module.image.describe(image_address),
        }),
    }
}
