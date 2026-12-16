//! Exception landing pads guard source steps. An exception that passes through
//! the frames a step watches brings control back in one of their landing pads
//! rather than at a return address, so a step plants breakpoints on those too
//! and stops where the exception lands.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nix::unistd::Pid;

use crate::debug_info::lsda::{LSDA_HEADER_BYTES, Lsda, LsdaError};
use crate::protocol::StepKind;
use crate::unwind::{DEFAULT_MAX_FRAMES, unwind_module_for};
use crate::{Error, ImageAddress, LoadedModule, ModuleImageId, Result, VirtualAddress};

use super::frames::StackRoot;
use super::memory::read_logical_memory;
use super::native::{InspectionOps, LinuxTraceOps};
use super::stepping::{Located, statements_in};
use super::{Controller, Inferior, Registers, StepStart, steps_instructions};

/// A table this long describes thousands of call sites; past it the function
/// is left unguarded rather than read a word at a time.
const MOST_LSDA_BYTES: usize = 256 * 1024;

pub(super) type LandingPadCache =
    RefCell<BTreeMap<(ModuleImageId, ImageAddress), Arc<[ImageAddress]>>>;

impl<P: InspectionOps> Controller<P> {
    /// The landing pads a step from the innermost frame watches. An
    /// instruction step stops after one instruction wherever it goes.
    pub(super) fn step_landing_pads(
        &self,
        inferior: &Inferior,
        pid: Pid,
        kind: StepKind,
    ) -> BTreeSet<VirtualAddress> {
        if steps_instructions(kind) {
            return BTreeSet::new();
        }

        self.landing_pads(inferior, pid, 0)
    }

    /// The landing pads of the physical frame `depth` frames out from the
    /// innermost and of every caller of it, except where the thread stands: a
    /// step that begins on a pad has not landed there.
    pub(super) fn landing_pads(
        &self,
        inferior: &Inferior,
        pid: Pid,
        depth: usize,
    ) -> BTreeSet<VirtualAddress> {
        let Ok(stack) = crate::inspect::frames::physical_stack(
            &self.target_view(),
            &self.process_view(inferior),
            &StackRoot::of_thread(pid),
            DEFAULT_MAX_FRAMES,
        ) else {
            return BTreeSet::new();
        };

        let modules = self
            .target_view()
            .unwind_modules(&self.process_view(inferior));
        let mut pads = BTreeSet::new();
        for (index, frame) in stack.frames.iter().enumerate().skip(depth) {
            // A caller's return address follows its call, which may be the last
            // instruction of its function when the callee never returns.
            let instruction = frame.context.instruction.get();
            let address = if index == 0 || frame.context.signal_frame {
                instruction
            } else {
                instruction.saturating_sub(1)
            };

            let Some((module, image_address)) =
                unwind_module_for(&modules, VirtualAddress::new(address))
            else {
                continue;
            };

            let Some(lsda) = module.unwind.lsda(image_address) else {
                continue;
            };

            let found = self.lsda_pads(inferior, pid, module.image.id(), module.loaded, lsda);
            pads.extend(
                found
                    .iter()
                    .filter_map(|pad| module.loaded.virtual_address(*pad).ok()),
            );
        }

        if let Some(innermost) = stack.frames.first() {
            pads.remove(&innermost.context.instruction);
        }

        pads
    }

    fn lsda_pads(
        &self,
        inferior: &Inferior,
        pid: Pid,
        image: ModuleImageId,
        loaded: LoadedModule,
        lsda: Lsda,
    ) -> Arc<[ImageAddress]> {
        let key = (image, lsda.address);
        if let Some(pads) = self.modules.landing_pad_cache.borrow().get(&key) {
            return Arc::clone(pads);
        }

        let Some(parsed) = self.read_lsda(inferior, pid, loaded, lsda) else {
            return Arc::from([]);
        };

        let pads: Arc<[ImageAddress]> = match parsed {
            Ok(pads) => pads.into(),
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(error) => {
                record!(
                    "the exception table at {:?} is unusable: {error}",
                    lsda.address
                );
                Arc::from([])
            }
        };

        self.modules
            .landing_pad_cache
            .borrow_mut()
            .insert(key, Arc::clone(&pads));
        pads
    }

    /// Parses the LSDA from the process's memory; `None` when that memory
    /// could not be read, which may not last.
    fn read_lsda(
        &self,
        inferior: &Inferior,
        pid: Pid,
        loaded: LoadedModule,
        lsda: Lsda,
    ) -> Option<std::result::Result<Vec<ImageAddress>, LsdaError>> {
        let address = loaded.virtual_address(lsda.address).ok()?;
        let read = |size| {
            read_logical_memory(
                &self.ptrace,
                pid,
                &inferior.traps.breakpoints,
                address,
                size,
            )
            .ok()
            .map(|read| read.bytes)
        };

        match lsda.landing_pads(&read(LSDA_HEADER_BYTES)?) {
            Err(LsdaError::Truncated(needed)) if needed <= MOST_LSDA_BYTES => {
                Some(lsda.landing_pads(&read(needed)?))
            }
            parsed => Some(parsed),
        }
    }
}

impl<P: LinuxTraceOps> Controller<P> {
    /// Whether the step stands on a landing pad an exception brought it to,
    /// in the frame it steps in or a caller of it. `finish` waits for a caller.
    pub(super) fn landed_from_exception(
        &self,
        pid: Pid,
        registers: &Registers,
        start: &StepStart,
        kind: StepKind,
    ) -> bool {
        // Once the step's frame returns, a new frame can take its place on the stack.
        let Some(stepping) = start.returned_to.or(start.activation) else {
            return false;
        };

        if !start.landing_pads.contains(&registers.program_counter()) {
            return false;
        }

        let Ok(current) = self.top_activation(pid, registers) else {
            return false;
        };

        stepping.is_callee_of(current)
            || current == stepping && (kind != StepKind::Out || start.returned_to.is_some())
    }

    /// A landing pad with no line of its own, such as Clang's, is no place to
    /// stop, so the step goes on from it as a step over in the pad's frame: to
    /// the first line that runs there, a return, or the next pad the exception
    /// reaches.
    pub(super) fn go_on_from_landing_pad(&mut self, pid: Pid, kind: StepKind) -> Result<bool> {
        let Some(start) = self.active_step() else {
            return Ok(false);
        };

        let registers = self.ptrace.registers(pid)?;
        if !self.landed_from_exception(pid, &registers, start, kind) {
            return Ok(false);
        }

        let Some(Located {
            module,
            image,
            location,
        }) = self.located(registers.program_counter())
        else {
            return Ok(false);
        };

        let Some(instance) = location
            .physical_instance
            .filter(|_| location.source.is_none())
        else {
            return Ok(false);
        };

        record!(
            "step {kind:?} goes on from the landing pad at {}",
            registers.program_counter()
        );

        let mut plan = statements_in(module, image, instance, None)?;
        plan.extend(self.caller_address(pid, &registers).ok());
        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;
        let landing_pads = self.landing_pads(inferior, pid, 0);
        let activation = self.top_activation(pid, &registers).ok();
        let stack_pointer =
            crate::inspect::frames::stack_position(&self.target_view(), pid, &registers);

        let execution = self.active_execution()?;
        self.cleanup_plan_breakpoints(execution)?;
        self.install_additional_plan_breakpoints(
            execution,
            &plan.union(&landing_pads).copied().collect(),
        )?;

        let start = self
            .active_step_mut()
            .ok_or_else(|| Error::internal("the step remained active at its landing pad"))?;
        *start = StepStart {
            module: Some(module),
            code_instance: Some(instance),
            physical_instance: Some(instance),
            activation,
            stack_pointer: Some(stack_pointer),
            plan_addresses: plan,
            landing_pads,
            went_on_from_pad: Some(registers.program_counter()),
            ..StepStart::default()
        };

        Ok(true)
    }
}
