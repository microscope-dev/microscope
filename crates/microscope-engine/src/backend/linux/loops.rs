//! Stepping support for compiler-outlined loop bodies (such as Go range-over-func iterators).
//!
//! Tracks the enclosing function's `Activation` so step-over and step-out follow the logical
//! loop across iterator frames rather than getting stuck inside or escaping out of the body.

use crate::backend::linux::Registers;
use std::collections::BTreeSet;

use nix::unistd::Pid;

use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES};
use crate::{
    CodeInstanceId, CodeInstanceKind, FunctionId, ImageLocation, InlineFrameLookup, ModuleImage,
    Result, StepKind, VirtualAddress,
};

use super::activation::Activation;
use super::frames::{
    code_instance_is_active, frame_lookup_address, source_for_code_instance, source_line_changed,
    source_step_destination,
};

use super::native::LinuxTraceOps;
use super::{ActiveKind, Controller, LinuxError, StepStart, backend_error};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StepLoops {
    enclosing: FunctionId,

    activation: Activation,

    bodies: BTreeSet<FunctionId>,

    in_body: bool,

    resume: Option<VirtualAddress>,

    left: bool,
}

impl StepLoops {
    pub(super) const fn in_inline_body(&self) -> bool {
        self.in_body && self.resume.is_none()
    }

    pub(super) const fn waits(&self) -> bool {
        self.in_body && self.left && self.resume.is_some()
    }
}

pub(super) enum LoopReach {
    Elsewhere,

    Complete,

    Pass,

    Restarted,
}

impl<P: LinuxTraceOps> Controller<P> {
    pub(super) fn step_loops(
        &self,
        pid: Pid,
        registers: &Registers,
        kind: StepKind,
        code_instance: Option<CodeInstanceId>,
        activation: Option<Activation>,
        plan: &mut BTreeSet<VirtualAddress>,
    ) -> Result<Option<StepLoops>> {
        let image = &self.modules.main.image;
        let (Some(instance), Some(activation)) = (
            code_instance.and_then(|instance| image.code_instance(instance)),
            activation,
        ) else {
            return Ok(None);
        };

        let function = instance.function();
        let Some(enclosing) = image
            .function(function)
            .and_then(crate::image::functions::Function::enclosing)
        else {
            if kind != StepKind::OverSource {
                return Ok(None);
            }

            let bodies = image
                .functions()
                .filter(|body| body.enclosing() == Some(function))
                .map(crate::image::functions::Function::id)
                .collect::<BTreeSet<_>>();
            if bodies.is_empty() {
                return Ok(None);
            }

            if !plan.is_empty() {
                plan.extend(bodies.iter().flat_map(|body| self.function_entries(*body)));
                plan.extend(self.inlined_body_statements(instance, &bodies));
            }

            return Ok(Some(StepLoops {
                enclosing: function,
                activation,
                bodies,
                in_body: false,
                resume: None,
                left: false,
            }));
        };

        let in_body = |activation, resume| StepLoops {
            enclosing,
            activation,
            bodies: BTreeSet::from([function]),
            in_body: true,
            resume,
            left: false,
        };

        if matches!(instance.kind(), CodeInstanceKind::Inline { .. }) {
            let mut parent = instance.parent();

            while let Some(outer) = parent.and_then(|id| image.code_instance(id)) {
                if outer.function() == enclosing {
                    return Ok(Some(in_body(activation, None)));
                }

                parent = outer.parent();
            }

            return Ok(None);
        }

        let Some((activation, resume)) = self.enclosing_activation(pid, registers, enclosing)?
        else {
            return Ok(None);
        };

        let mut loops = in_body(activation, Some(resume));

        if kind == StepKind::Out {
            *plan = BTreeSet::from([resume]);
            loops.left = true;
        }

        Ok(Some(loops))
    }

    fn enclosing_activation(
        &self,
        pid: Pid,
        native: &Registers,
        enclosing: FunctionId,
    ) -> Result<Option<(Activation, VirtualAddress)>> {
        let inferior = self.session.inferior().ok_or(crate::Error::NotRunning)?;
        let view = crate::inspect::frames::stack_view(&self.target_view(), pid);
        let mut provider = self.stack_unwinder(inferior, pid, native);
        let mut context = super::stepping::innermost_frame(native);

        for level in 0..DEFAULT_MAX_FRAMES {
            let level = u32::try_from(level)
                .map_err(|_| crate::Error::internal("the frame limit fits u32"))?;
            if level > 0
                && frame_lookup_address(level, &context)
                    .and_then(|address| inferior.loaded_module.image_address(address).ok())
                    .filter(|address| self.modules.main.image.contains_address(*address))
                    .is_some_and(|address| {
                        runs_function(
                            &self.modules.main.image,
                            &self.modules.main.image.locate(address),
                            enclosing,
                        )
                    })
            {
                let cfa = provider
                    .frame_cfa(&context)
                    .map_err(|reason| backend_error(LinuxError::CallerUnavailable(reason)))?;
                let resume = self.executable_return_address(pid, context.instruction)?;

                return Ok(Some((view.activation(cfa), resume)));
            }

            context = match provider.caller(&context) {
                CallerResult::Caller(caller) => caller,
                CallerResult::Finished(_) => return Ok(None),
            };
        }

        Ok(None)
    }

    pub(super) fn wait_for_loop(&mut self, pid: Pid, kind: StepKind) -> Result<bool> {
        if kind != StepKind::OverSource {
            return Ok(false);
        }

        let Some((start_activation, loops)) = self.active_step().and_then(|start| {
            let loops = start
                .loops
                .as_ref()
                .filter(|loops| loops.in_body && !loops.left && loops.resume.is_some())?;
            Some((start.activation?, loops.clone()))
        }) else {
            return Ok(false);
        };

        let registers = self.ptrace.registers(pid)?;
        if !start_activation.has_returned(crate::inspect::frames::stack_position(
            &self.target_view(),
            pid,
            &registers,
        )) {
            return Ok(false);
        }

        let Ok(current) = self.top_activation(pid, &registers) else {
            return Ok(false);
        };

        if !current.is_callee_of(loops.activation) {
            return Ok(false);
        }

        record!("step over follows its loop from the body's return");

        let inferior = self.session.inferior().ok_or(crate::Error::NotRunning)?;
        let mut plan = loops
            .bodies
            .iter()
            .flat_map(|body| self.function_entries(*body))
            .collect::<BTreeSet<_>>();
        plan.extend(loops.resume);

        let guards = self.panic_entries(inferior);
        let start_landing_pads = self
            .active_step()
            .map(|start| start.landing_pads.clone())
            .unwrap_or_default();
        let execution = self.active_execution()?;
        self.cleanup_plan_breakpoints(execution)?;
        self.install_additional_plan_breakpoints(
            execution,
            &plan
                .iter()
                .chain(&guards)
                .chain(&start_landing_pads)
                .copied()
                .collect(),
        )?;

        let start = self.active_step_mut().ok_or_else(|| {
            crate::Error::internal("the step remained active while it followed its loop")
        })?;
        start.plan_addresses = plan;
        start.panic_guards = guards;
        start.returned_to = None;
        start.loops = Some(StepLoops {
            left: true,
            ..loops
        });
        Ok(true)
    }

    pub(super) fn reach_loop(
        &mut self,
        pid: Pid,
        address: VirtualAddress,
        kind: StepKind,
    ) -> Result<LoopReach> {
        let Some(loops) = self.active_step().and_then(|start| start.loops.clone()) else {
            return Ok(LoopReach::Elsewhere);
        };

        let registers = self.ptrace.registers(pid)?;
        if loops.waits() && Some(address) == loops.resume {
            if self.top_activation(pid, &registers).ok() != Some(loops.activation) {
                return Ok(LoopReach::Pass);
            }

            if kind == StepKind::Out {
                return Ok(LoopReach::Complete);
            }

            self.restart_step_over(pid)?;
            return Ok(LoopReach::Restarted);
        }

        if loops.in_body && !loops.left {
            return Ok(LoopReach::Elsewhere);
        }

        if !loops
            .bodies
            .iter()
            .any(|body| self.function_entries(*body).contains(&address))
        {
            return Ok(LoopReach::Elsewhere);
        }

        let ours = self
            .location_for_activation(pid, &registers, loops.activation)?
            .is_some_and(|location| {
                runs_function(&self.modules.main.image, &location, loops.enclosing)
            });
        if !ours {
            return Ok(LoopReach::Pass);
        }

        let begun_on = self.active_step().and_then(|start| start.source.clone());
        let here = self
            .image_location(registers.program_counter())
            .and_then(|location| location.source);

        if !loops.in_body && !source_line_changed(begun_on.as_ref(), here.as_ref()) {
            self.restart_step_over(pid)?;
            return Ok(LoopReach::Restarted);
        }

        Ok(LoopReach::Complete)
    }

    fn restart_step_over(&mut self, pid: Pid) -> Result<()> {
        let restarted = self.innermost_step_start(pid, StepKind::OverSource, || {
            crate::inspect::frames::presentation_for_thread(&self.target_view(), pid, None)
        })?;
        record!("step over begins again: {:?}", restarted.loops);

        let execution = self.active_execution()?;
        self.cleanup_plan_breakpoints(execution)?;
        self.install_additional_plan_breakpoints(
            execution,
            &restarted
                .plan_addresses
                .iter()
                .chain(&restarted.panic_guards)
                .chain(&restarted.landing_pads)
                .copied()
                .collect(),
        )?;

        let start = self
            .active_step_mut()
            .ok_or_else(|| crate::Error::internal("the step remained active as it began again"))?;
        *start = restarted;
        Ok(())
    }

    pub(super) fn note_loop_progress(&mut self, pid: Pid) -> Result<()> {
        let Some((loops, activation)) = self.active_step().and_then(|start| {
            let loops = start
                .loops
                .as_ref()
                .filter(|loops| loops.in_inline_body() && !loops.left)?;
            Some((loops.clone(), start.activation?))
        }) else {
            return Ok(());
        };

        let registers = self.ptrace.registers(pid)?;
        let Some(location) = self.location_for_activation(pid, &registers, activation)? else {
            return Ok(());
        };

        let elsewhere =
            innermost_function(&self.modules.main.image, &location).is_some_and(|function| {
                !loops.bodies.contains(&function) && function != loops.enclosing
            });
        if elsewhere && let Some(start) = self.active_step_mut() {
            start.loops = Some(StepLoops {
                left: true,
                ..loops
            });
        }

        Ok(())
    }

    fn inlined_body_statements(
        &self,
        instance: crate::CodeInstance<'_>,
        bodies: &BTreeSet<FunctionId>,
    ) -> BTreeSet<VirtualAddress> {
        let Some(inferior) = self.session.inferior() else {
            return BTreeSet::new();
        };

        let image = &self.modules.main.image;
        image
            .line_entries_in(instance)
            .filter(|line| line.statement)
            .filter(|line| {
                innermost_function(image, &image.locate(line.range.start))
                    .is_some_and(|function| bodies.contains(&function))
            })
            .filter_map(|line| {
                inferior
                    .loaded_module
                    .virtual_address(line.range.start)
                    .ok()
            })
            .collect()
    }

    fn function_entries(&self, function: FunctionId) -> BTreeSet<VirtualAddress> {
        let Some(inferior) = self.session.inferior() else {
            return BTreeSet::new();
        };

        self.modules
            .main
            .image
            .instances_for_function(function)
            .filter(|instance| matches!(instance.kind(), CodeInstanceKind::OutOfLine))
            .filter_map(crate::image::functions::CodeInstance::breakpoint_entry)
            .filter_map(|entry| inferior.loaded_module.virtual_address(entry.address).ok())
            .collect()
    }

    pub(super) fn active_step(&self) -> Option<&StepStart> {
        match &self.session.inferior()?.run.execution()?.kind {
            ActiveKind::Step { start, .. } => Some(start),
            _ => None,
        }
    }
}

pub(super) fn inline_loop_step_is_complete(
    image: &ModuleImage,
    location: &ImageLocation,
    start: &StepStart,
    kind: StepKind,
) -> Option<bool> {
    let loops = start.loops.as_ref()?;
    let innermost = innermost_function(image, location);
    let in_a_body = innermost.is_some_and(|function| loops.bodies.contains(&function));

    if !loops.in_body {
        return (in_a_body
            && kind == StepKind::OverSource
            && source_step_destination(image, location, kind)
            && source_line_changed(start.source.as_ref(), location.source.as_ref()))
        .then_some(true);
    }

    if !loops.in_inline_body() {
        return None;
    }

    Some(if in_a_body {
        kind == StepKind::OverSource
            && source_step_destination(image, location, kind)
            && (loops.left
                || start.code_instance.is_none_or(|instance| {
                    !code_instance_is_active(location, instance)
                        || source_line_changed(
                            start.source.as_ref(),
                            source_for_code_instance(image, location, instance).as_ref(),
                        )
                }))
    } else {
        innermost == Some(loops.enclosing) && source_step_destination(image, location, kind)
    })
}

fn innermost_function(image: &ModuleImage, location: &ImageLocation) -> Option<FunctionId> {
    let instance = match &location.inline_frames {
        InlineFrameLookup::Unique(chain) => chain.instances.last().copied(),
        InlineFrameLookup::None => location.physical_instance,
        InlineFrameLookup::Ambiguous(_) => None,
    }?;
    image
        .code_instance(instance)
        .map(crate::image::functions::CodeInstance::function)
}

fn runs_function(image: &ModuleImage, location: &ImageLocation, function: FunctionId) -> bool {
    let runs = |instance: &CodeInstanceId| {
        image
            .code_instance(*instance)
            .is_some_and(|instance| instance.function() == function)
    };

    location.physical_instance.as_ref().is_some_and(runs)
        || match &location.inline_frames {
            InlineFrameLookup::Unique(chain) => chain.instances.iter().any(runs),
            _ => false,
        }
}
