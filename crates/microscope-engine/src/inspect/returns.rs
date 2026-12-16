use crate::inspect::{ProcessView, TargetView};
use std::sync::Arc;

use nix::unistd::Pid;

use crate::debug_info::ReturnedValue;
use crate::inspection::InspectionBudget;
use crate::protocol::StopId;
use crate::{ImageAddress, ModuleId, Result, StackFrameId, Variable, VariableKind, VirtualAddress};

use super::activation::Activation;
use super::callers::FrameAt;
use super::frames::{FrameRegisters, StackRoot};
use super::inspection::{LinuxVariableRuntime, variable_context};
use crate::backend::linux::RuntimeModule;
use crate::backend::linux::native::InspectionOps;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Returning {
    pub activation: Activation,
    pub return_address: VirtualAddress,

    pub module: ModuleId,
    pub function: ImageAddress,
}

#[derive(Debug, Clone)]
pub struct Returned {
    module: ModuleId,
    thread: Pid,
    values: Arc<[ReturnedValue]>,
}

pub fn read_returned<P: InspectionOps>(
    view: &TargetView<'_, P>,
    pid: Pid,
    returning: Returning,
) -> Option<Returned> {
    let process = view.process.as_ref()?;
    let registers = view.ptrace.registers(pid).ok()?;
    if registers.program_counter() != returning.return_address
        || !returning
            .activation
            .just_returned(crate::inspect::frames::stack_position(
                view, pid, &registers,
            ))
    {
        return None;
    }

    let module = view.modules.get(&returning.module)?;
    let frame = FrameRegisters::Thread(registers);
    let mut runtime = thread_runtime(view, process, module, pid, &frame);
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());

    match module
        .variables
        .returned(returning.function, &mut runtime, &mut budget)
    {
        Ok(Some(mut values)) => {
            if let Some(function) = module
                .image
                .locate(returning.function)
                .physical_instance
                .and_then(|instance| module.image.code_instance(instance))
                .and_then(|instance| module.image.function(instance.function()))
                .filter(|function| function.coroutine().is_some())
            {
                for value in &mut values {
                    value.name = Arc::from(function.name());
                }
            }

            Some(Returned {
                module: module.loaded.id,
                thread: pid,
                values: values.into(),
            })
        }
        Ok(None) => None,

        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        Err(error) => {
            record!("the returned values are unreadable: {error}");
            None
        }
    }
}

pub fn returned_variables<P: InspectionOps>(
    view: &TargetView<'_, P>,
    returned: &Returned,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    budget: &mut InspectionBudget,
) -> Result<Vec<Variable>> {
    if frame != StackFrameId::INNERMOST || root.thread() != Some(returned.thread) {
        return Ok(Vec::new());
    }

    let Some(module) = view.modules.get(&returned.module) else {
        return Ok(Vec::new());
    };

    let process = view.process.as_ref().ok_or(crate::Error::NotRunning)?;
    let registers = FrameRegisters::Thread(view.ptrace.registers(returned.thread)?);
    let mut runtime = thread_runtime(view, process, module, returned.thread, &registers);
    let context = variable_context(stop_id, root.context, frame, module, None);
    let mut variables = Vec::with_capacity(returned.values.len());

    for value in returned.values.iter() {
        let (type_info, state) = match &value.value {
            Ok(located) => {
                let inspected =
                    module
                        .variables
                        .materialize(located, context, &mut runtime, budget)?;
                (inspected.type_info, inspected.state)
            }
            Err(state) => (
                value.ty.and_then(|id| {
                    module
                        .image
                        .type_info(crate::TypeReference {
                            image: module.loaded.image,
                            id,
                        })
                        .cloned()
                }),
                state.clone(),
            ),
        };

        variables.push(Variable {
            kind: VariableKind::Returned,
            global: None,
            name: Arc::clone(&value.name),
            declaration: None,
            type_info,
            unresolved_shape: value.unresolved_shape.clone(),
            unnamed: None,
            state,
        });
    }

    Ok(variables)
}

fn thread_runtime<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    module: &'a RuntimeModule,
    pid: Pid,
    registers: &'a FrameRegisters,
) -> LinuxVariableRuntime<'a, P> {
    LinuxVariableRuntime {
        ptrace: view.ptrace,
        pid,
        thread: Some(pid),
        loaded_module: module.loaded,
        image_range: module.image.address_range(),
        breakpoints: process.breakpoints,
        registers,
        floating: None,
        cfa: Err(crate::debug_info::VariableRuntimeError::Unavailable(
            crate::VariableUnavailableReason::CallFrameUnavailable(
                crate::CallFrameUnavailableReason::NoInstructionContext,
            ),
        )),
        tls: module.tls,
        frame: FrameAt {
            activation: 0,
            code: None,
            depth: 0,
        },
        callers: None,
        below_stack_pointer: None,
    }
}
