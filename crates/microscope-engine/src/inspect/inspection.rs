use crate::inspect::{ProcessView, TargetView};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ThreadId as Pid;

use std::rc::Rc;

use crate::debug_info::{
    EntryParameter, VariableContext, VariableRegister, VariableRuntime, VariableRuntimeError,
};

use crate::inspection::{InspectionBudget, MAX_INSPECTION_LIMITS};
use crate::protocol::{GlobalVariableQuery, StopId, VariableQuery};
use crate::{
    AddressRange, CodeInstanceId, Error, GlobalVariablePage, GlobalVariableReference, ImageAddress,
    InspectedValue, LoadedGlobalVariableInfo, LoadedModule, MemoryReadCompletion, RegisterSnapshot,
    Result, StackFrameId, TlsUnavailableReason, VariableSnapshot, VariableState,
    VariableUnavailableReason, VirtualAddress,
};

use super::callers::{Callers, FrameAt};
use super::evaluation::StopMachine;
use super::frames::{FrameRegisters, FrameScope, ResolvedFrame, StackRoot};
use super::memory::read_logical_memory;
use crate::arch::{FloatingRegisters, Registers};
use crate::target::traits::TargetRead;

use crate::control::{BreakpointSite, MAX_VALUE_CHILD_PAGE_LIMIT, RuntimeModule};
use crate::target::tls::TlsModule;

pub fn registers<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
) -> Result<RegisterSnapshot> {
    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    process.validate_public_stop(Some(stop_id))?;
    process.validate_stopped_thread(root.reader())?;
    let native = root
        .thread()
        .map(|pid| view.ptrace.registers(pid))
        .transpose()?;

    let resolved = if frame == StackFrameId::INNERMOST && native.is_some() {
        None
    } else {
        Some(crate::inspect::frames::resolve_frame(
            view, process, root, frame,
        )?)
    };

    if let Some(frame) = resolved
        .as_ref()
        .and_then(|resolved| resolved.frame.as_ref())
        .filter(|frame| !frame.kind.has_registers())
    {
        return Err(if frame.kind.is_suspended() {
            Error::FrameSuspended
        } else {
            Error::FrameInterpreted
        });
    }

    let discarded = crate::unwind::RegisterFile::new([]);
    let caller = match resolved.as_ref().map(|frame| &frame.registers) {
        Some(FrameRegisters::Caller(registers)) => Some(registers),
        Some(FrameRegisters::Discarded) => Some(&discarded),
        Some(FrameRegisters::Thread(_)) | None => None,
    };

    let floating = if caller.is_none() {
        root.thread()
            .and_then(|pid| view.ptrace.optional_floating_registers(pid))
    } else {
        None
    };

    Ok(Registers::snapshot(
        native.as_ref(),
        floating.as_ref(),
        view.revision,
        root.context,
        view.main.image.target(),
        caller,
    ))
}

pub fn frame_scope<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    frame: &ResolvedFrame,
) -> Option<(&'a RuntimeModule, ImageAddress, Option<CodeInstanceId>)> {
    let (module, address) = frame.code?;
    let selected = match frame.scope {
        FrameScope::Unavailable | FrameScope::Suspended { .. } | FrameScope::Interpreted { .. } => {
            return None;
        }
        FrameScope::Function => None,
        FrameScope::Inline(instance) => Some(instance),
    };

    Some((view.modules.get(&module)?, address, selected))
}

pub fn frame_runtime<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: &'a ResolvedFrame,
    module: &'a RuntimeModule,
) -> TargetVariableRuntime<'a, P> {
    TargetVariableRuntime {
        ptrace: view.ptrace,
        pid: root.reader(),
        thread: root.thread(),
        loaded_module: module.loaded,
        image_range: module.image.address_range(),
        breakpoints: process.breakpoints,
        registers: &frame.registers,
        floating: None,
        cfa: frame.cfa.clone(),
        tls: module.tls,
        frame: FrameAt {
            activation: frame.activation,
            code: frame.code,
            depth: 0,
        },
        callers: Some(Callers::new(*view, *process, root.clone())),
        below_stack_pointer: frame.below_stack_pointer.clone(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "orchestrates native, async, interpreted, and returned variables in one pass"
)]
pub fn variables<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    query: &VariableQuery,
    limits: crate::InspectionLimits,
) -> Result<VariableSnapshot> {
    validate_inspection_limits(limits)?;
    let mut budget = InspectionBudget::new(limits);
    let process = view.stopped_root(stop_id, root)?;

    let resolved = crate::inspect::frames::resolve_frame(view, process, root, frame)?;
    let scope = frame_scope(view, &resolved);
    let suspended = matches!(resolved.scope, FrameScope::Suspended { .. });
    let interpreted = match resolved.scope {
        FrameScope::Interpreted { runtime, frame } => Some((runtime, frame)),
        _ => None,
    };
    let inspect_locals = |budget: &mut InspectionBudget| {
        if suspended {
            return crate::inspect::async_frames::async_variables(
                view, stop_id, root, &resolved, query, budget,
            );
        }

        if let Some(interpreted) = interpreted {
            return crate::inspect::interpreted::interpreted_variables(
                view,
                process,
                stop_id,
                root,
                frame,
                interpreted,
                query,
                budget,
            );
        }

        let (module, address, selected) = scope.ok_or(Error::VariableContextUnsupported)?;
        let mut runtime = frame_runtime(view, process, root, &resolved, module);
        module.variables.inspect(
            address,
            selected,
            query,
            variable_context(stop_id, root.context, frame, module, Some(address)),
            &mut runtime,
            budget,
        )
    };

    let mut variables = match query {
        VariableQuery::Global(global) => {
            vec![inspect_loaded_global(
                view,
                process,
                root,
                &resolved,
                *global,
                &mut budget,
            )?]
        }
        VariableQuery::InterpretedGlobals => {
            if interpreted.is_some() {
                inspect_locals(&mut budget)?
            } else {
                Vec::new()
            }
        }
        VariableQuery::All => {
            let mut variables = inspect_locals(&mut budget)?;

            if let Some(returned) = process.stop.and_then(|stop| stop.returned.as_ref()) {
                variables.extend(crate::inspect::returns::returned_variables(
                    view,
                    returned,
                    stop_id,
                    root,
                    frame,
                    &mut budget,
                )?);
            }

            variables
        }
        VariableQuery::Name(name) => {
            let local = if scope.is_some() || suspended || interpreted.is_some() {
                inspect_locals(&mut budget)
            } else {
                Err(Error::VariableNotFound(name.clone()))
            };

            match local {
                Ok(variables) => variables,
                Err(Error::VariableNotFound(_)) if interpreted.is_none() => {
                    let global = loaded_global_named(view, name)?;
                    vec![inspect_loaded_global(
                        view,
                        process,
                        root,
                        &resolved,
                        global,
                        &mut budget,
                    )?]
                }
                Err(error) => return Err(error),
            }
        }
    };

    if interpreted.is_none() {
        let scope = crate::inspect::evaluation::frame_for(view, process, stop_id, root, &resolved);
        let mut machine = StopMachine::new(&scope, &mut budget, true);
        for variable in &mut variables {
            machine.present_state(variable.type_info.clone(), &mut variable.state)?;
        }
    }

    Ok(VariableSnapshot {
        revision: view.revision,
        stop_id,
        context: root.context,
        stack_frame: frame,
        frame: resolved.presented,
        frame_address: resolved.cfa.ok(),
        target: view.main.image.target(),
        variables: variables.into(),
        completion: budget.completion(),
        usage: budget.usage(),
    })
}

fn capability_module<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    stop_id: StopId,
    context: crate::ExecutionContext,
    module: crate::ModuleId,
    image: crate::ModuleImageId,
) -> Result<(ProcessView<'a>, StackRoot, &'a RuntimeModule)> {
    let root = crate::inspect::runtimes::stack_root(view, stop_id, context)?;
    let process = *view.stopped_root(stop_id, &root)?;
    let module = view
        .modules
        .get(&module)
        .ok_or(Error::ModuleNotLoaded(module))?;
    if module.loaded.image != image {
        return Err(Error::StaleModuleImage);
    }

    Ok((process, root, module))
}

fn loaded_global_named<P: TargetRead>(
    view: &TargetView<'_, P>,
    name: &str,
) -> Result<GlobalVariableReference> {
    let mut matches = Vec::new();
    for module in view.modules.values() {
        match module.image.global_named(name) {
            Ok(global) => matches.push(GlobalVariableReference {
                module: module.loaded.id,
                image: module.loaded.image,
                variable: global.id,
            }),
            Err(Error::VariableNotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }

    match matches.as_slice() {
        [global] => Ok(*global),
        [] => Err(Error::VariableNotFound(name.to_owned())),
        _ => Err(Error::AmbiguousLoadedGlobalVariable {
            selector: name.to_owned(),
            candidates: matches,
        }),
    }
}

pub fn inspect_loaded_global<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: &ResolvedFrame,
    global: GlobalVariableReference,
    budget: &mut InspectionBudget,
) -> Result<crate::Variable> {
    let module = view
        .modules
        .get(&global.module)
        .ok_or(Error::ModuleNotLoaded(global.module))?;
    if module.loaded.image != global.image {
        return Err(Error::StaleModuleImage);
    }

    let context_address = global_context_address(frame, module);
    let mut runtime = frame_runtime(view, process, root, frame, module);
    let mut variable = module.variables.inspect_global(
        global.variable,
        context_address,
        variable_context(
            public_stop_id(process),
            root.context,
            frame.id,
            module,
            context_address,
        ),
        &mut runtime,
        budget,
    )?;
    variable.global = Some(global);

    Ok(variable)
}

pub fn range_page<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    inspected: &InspectedValue,
    start: i128,
    end: i128,
    budget: &mut InspectionBudget,
) -> Result<crate::ValueChildPage> {
    let length = validate_range_length(start, end)?;
    let empty = |offset, total| crate::ValueChildPage {
        stop_id,
        offset,
        total,
        children: Arc::from([]),
        completion: budget.completion(),
        usage: budget.usage(),
    };

    let invalid = |why: String| Err(Error::InvalidValueRange(why.into()));
    let (lower_bound, count, reference) = match &inspected.state {
        VariableState::Available {
            value: crate::VariableValue::Array { dimensions, .. },
            children: crate::ValueChildren::Available(reference),
            ..
        } => {
            let [dimension] = dimensions.as_ref() else {
                return invalid("ranges currently require a one-dimensional array".into());
            };

            (dimension.lower_bound, dimension.count, reference)
        }

        VariableState::Available {
            value: crate::VariableValue::Slice { length, .. },
            children: crate::ValueChildren::Available(reference),
            ..
        } => (0, *length, reference),
        VariableState::Available { .. } => {
            return Err(Error::IndexAccessOnNonIndexable {
                type_name: inspected
                    .type_info
                    .as_ref()
                    .map_or_else(|| Arc::from("<unknown>"), |info| Arc::clone(&info.name)),
            });
        }
        VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(_)) => {
            return Ok(empty(0, 0));
        }
        VariableState::Unavailable(reason) => {
            return invalid(format!("the selected aggregate is unavailable: {reason}"));
        }
        VariableState::Malformed(reason) => {
            return invalid(format!(
                "the selected aggregate is malformed: {}",
                reason.description
            ));
        }
        VariableState::Invalid { reason, .. } => {
            return invalid(format!(
                "the selected aggregate has an invalid value: {reason}"
            ));
        }
    };

    let relative = |index: i128| {
        index
            .checked_sub(lower_bound)
            .and_then(|index| u64::try_from(index).ok())
            .filter(|index| *index <= count)
    };

    let out_of_bounds = |index| Error::ValueIndexOutOfBounds {
        index,
        lower_bound,
        count,
    };

    let offset = relative(start).ok_or_else(|| out_of_bounds(start))?;
    relative(end).ok_or_else(|| out_of_bounds(end.checked_sub(1).unwrap_or(end)))?;
    if length == 0 {
        return Ok(empty(offset, count));
    }

    value_children_with_budget(
        view,
        reference,
        &crate::ValueChildQuery {
            offset,
            limit: u32::try_from(length)
                .map_err(|_| Error::internal("a validated range length fits u32"))?,
        },
        budget,
    )
}

pub fn dereference<P: TargetRead>(
    view: &TargetView<'_, P>,
    reference: &crate::DereferenceReference,
    limits: crate::InspectionLimits,
) -> Result<crate::DereferencedValue> {
    validate_inspection_limits(limits)?;
    let mut budget = InspectionBudget::new(limits);
    let (process, root, module) = capability_module(
        view,
        reference.stop_id,
        reference.context,
        reference.module,
        reference.image,
    )?;

    let frame = crate::inspect::frames::resolve_frame(view, &process, &root, reference.frame)?;
    let mut runtime = frame_runtime(view, &process, &root, &frame, module);
    let mut value = module
        .variables
        .dereference(reference, &mut runtime, &mut budget)?;

    let scope =
        crate::inspect::evaluation::frame_for(view, &process, reference.stop_id, &root, &frame);
    let mut machine = StopMachine::new(&scope, &mut budget, true);
    machine.present_state(Some(value.type_info.clone()), &mut value.state)?;

    value.completion = budget.completion();
    value.usage = budget.usage();
    Ok(value)
}

pub fn value_children<P: TargetRead>(
    view: &TargetView<'_, P>,
    reference: &crate::ValueChildrenReference,
    query: &crate::ValueChildQuery,
    limits: crate::InspectionLimits,
) -> Result<crate::ValueChildPage> {
    validate_inspection_limits(limits)?;
    let mut budget = InspectionBudget::new(limits);
    value_children_with_budget(view, reference, query, &mut budget)
}

pub fn value_children_with_budget<P: TargetRead>(
    view: &TargetView<'_, P>,
    reference: &crate::ValueChildrenReference,
    query: &crate::ValueChildQuery,
    budget: &mut InspectionBudget,
) -> Result<crate::ValueChildPage> {
    let (process, root, module) = capability_module(
        view,
        reference.stop_id,
        reference.context,
        reference.module,
        reference.image,
    )?;
    if !(1..=MAX_VALUE_CHILD_PAGE_LIMIT).contains(&query.limit) {
        return Err(Error::InvalidValueChildPageLimit(query.limit));
    }

    if let Some(viewed) = &reference.view {
        if let Some(children) = viewed
            .bound
            .as_ref()
            .and_then(|bound| bound.downcast_ref::<super::interpreted::InterpretedChildren>())
        {
            return crate::inspect::interpreted::interpreted_children(
                view, &process, &root, reference, children, query, budget,
            );
        }

        return crate::inspect::presentation::view_children(
            view,
            reference,
            viewed,
            query.offset,
            query.limit,
            budget,
        );
    }

    let frame = crate::inspect::frames::resolve_frame(view, &process, &root, reference.frame)?;
    let mut runtime = frame_runtime(view, &process, &root, &frame, module);
    let mut page = module.variables.value_children(
        reference,
        query.offset,
        query.limit,
        &mut runtime,
        budget,
    )?;

    let scope =
        crate::inspect::evaluation::frame_for(view, &process, reference.stop_id, &root, &frame);
    let mut machine = StopMachine::new(&scope, budget, true);
    let mut children = page.children.to_vec();

    for child in &mut children {
        machine.dynamic = !matches!(child.relationship, crate::ValueChildRelationship::Base(_));
        machine.present_state(Some(child.type_info.clone()), &mut child.state)?;
    }

    page.children = children.into();
    page.completion = budget.completion();
    page.usage = budget.usage();

    Ok(page)
}

pub fn globals<P: TargetRead>(
    view: &TargetView<'_, P>,
    query: &GlobalVariableQuery,
) -> Result<GlobalVariablePage> {
    if !(1..=256).contains(&query.limit) {
        return Err(Error::InvalidGlobalPageLimit(query.limit));
    }

    let running = view.process.as_ref().is_some();
    let mut matches = view
        .modules
        .values()
        .flat_map(|module| {
            module
                .image
                .globals()
                .filter(|global| {
                    query.filter.as_ref().is_none_or(|filter| {
                        global.name.contains(filter)
                            || global.qualified_name.contains(filter)
                            || global
                                .linkage_name
                                .as_ref()
                                .is_some_and(|linkage| linkage.contains(filter))
                    })
                })
                .map(|global| LoadedGlobalVariableInfo {
                    module: running.then_some(module.loaded),
                    image: module.image.id(),
                    selector: module.image.global_selector(&global),
                    variable: global,
                })
        })
        .collect::<Vec<_>>();

    matches.sort_by(|left, right| {
        left.variable
            .qualified_name
            .cmp(&right.variable.qualified_name)
            .then_with(|| left.image.cmp(&right.image))
            .then_with(|| left.variable.id.cmp(&right.variable.id))
    });

    let total = matches.len() as u64;
    let start = usize::try_from(query.offset)
        .unwrap_or(usize::MAX)
        .min(matches.len());
    let end = start
        .saturating_add(query.limit as usize)
        .min(matches.len());
    let variables = matches
        .get(start..end)
        .ok_or_else(|| Error::internal("a page of globals lies within the matches"))?
        .to_vec()
        .into();

    Ok(GlobalVariablePage {
        revision: view.revision,
        offset: query.offset,
        total,
        variables,
    })
}

pub const fn variable_context(
    stop_id: StopId,
    context: crate::ExecutionContext,
    frame: StackFrameId,
    module: &RuntimeModule,
    address: Option<ImageAddress>,
) -> VariableContext {
    VariableContext {
        stop_id,
        context,
        frame,
        module: module.loaded.id,
        image: module.loaded.image,
        address,
    }
}

fn public_stop_id(process: &ProcessView<'_>) -> StopId {
    process.stop.map_or_else(|| StopId::new(0), |stop| stop.id)
}

pub fn global_context_address(
    frame: &ResolvedFrame,
    module: &RuntimeModule,
) -> Option<ImageAddress> {
    frame
        .code
        .filter(|(code_module, _)| *code_module == module.loaded.id)
        .map(|(_, address)| address)
}

pub struct TargetVariableRuntime<'a, P: TargetRead> {
    pub ptrace: &'a P,

    pub pid: Pid,

    pub thread: Option<Pid>,
    pub loaded_module: LoadedModule,

    pub image_range: AddressRange<ImageAddress>,
    pub breakpoints: &'a BTreeMap<VirtualAddress, BreakpointSite>,
    pub registers: &'a FrameRegisters,
    pub floating: Option<std::result::Result<FloatingRegisters, Arc<str>>>,
    pub cfa: std::result::Result<VirtualAddress, VariableRuntimeError>,
    pub tls: Option<TlsModule>,
    pub frame: FrameAt,

    pub callers: Option<Rc<Callers<'a, P>>>,

    pub below_stack_pointer: Option<std::ops::Range<u64>>,
}

impl<P: TargetRead> VariableRuntime for TargetVariableRuntime<'_, P> {
    fn function_at(&self, address: VirtualAddress) -> Option<Arc<str>> {
        self.callers.as_ref()?.function_at(address)
    }

    fn register(
        &mut self,
        register: crate::unwind::DwarfRegister,
    ) -> std::result::Result<VariableRegister, VariableRuntimeError> {
        let native = match self.registers {
            FrameRegisters::Thread(native) => native,
            FrameRegisters::Caller(registers) => {
                return crate::arch::caller_variable_register(
                    self.ptrace.target().architecture,
                    registers,
                    register,
                );
            }
            FrameRegisters::Discarded => {
                return Err(VariableUnavailableReason::CallFrameUnavailable(
                    crate::CallFrameUnavailableReason::TailCall,
                )
                .into());
            }
        };

        if let Some(value) = native.variable_register(register) {
            return Ok(value);
        }

        let arch = native.architecture();
        if FloatingRegisters::is_floating_register(arch, register) {
            let floating = self.floating.get_or_insert_with(|| {
                self.ptrace
                    .floating_registers(self.pid)
                    .map_err(|error| Arc::<str>::from(error.to_string()))
            });
            return floating
                .as_ref()
                .map_err(|error| {
                    VariableRuntimeError::Unavailable(
                        VariableUnavailableReason::RegisterUnavailable(
                            format!("floating-point register {register} ({error})").into(),
                        ),
                    )
                })
                .and_then(|floating| {
                    floating.variable_register(register).ok_or_else(|| {
                        VariableRuntimeError::Unavailable(
                            VariableUnavailableReason::RegisterUnavailable(
                                format!("floating-point register {register}").into(),
                            ),
                        )
                    })
                });
        }

        Err(VariableRuntimeError::Unavailable(
            crate::UnsupportedVariableFeature::RegisterClass.into(),
        ))
    }

    fn call_frame_cfa(&self) -> std::result::Result<VirtualAddress, VariableRuntimeError> {
        self.cfa.clone()
    }

    fn tls_address(
        &mut self,
        offset: u64,
    ) -> std::result::Result<VirtualAddress, VariableUnavailableReason> {
        let module = self.tls.ok_or(VariableUnavailableReason::TlsUnavailable(
            TlsUnavailableReason::ModuleIdentityUnavailable,
        ))?;
        let thread = self
            .thread
            .ok_or(VariableUnavailableReason::TlsUnavailable(
                TlsUnavailableReason::NoThread,
            ))?;

        self.ptrace
            .tls_address(thread, module, offset)
            .map_err(|reason| {
                VariableUnavailableReason::TlsUnavailable(TlsUnavailableReason::LookupFailed(
                    reason,
                ))
            })
    }

    fn relocate(&self, address: ImageAddress) -> std::result::Result<VirtualAddress, Arc<str>> {
        self.loaded_module
            .virtual_address(address)
            .map_err(|error| error.to_string().into())
    }

    fn image_address(&self, address: VirtualAddress) -> Option<ImageAddress> {
        self.loaded_module
            .image_address(address)
            .ok()
            .filter(|address| self.image_range.contains(*address))
    }

    fn read_memory(
        &mut self,
        address: VirtualAddress,
        size: usize,
    ) -> std::result::Result<Arc<[u8]>, VariableRuntimeError> {
        let end = address
            .get()
            .saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
        if let Some(below) = &self.below_stack_pointer
            && address.get() < below.end
            && below.start < end
        {
            return Err(VariableRuntimeError::Unavailable(
                VariableUnavailableReason::BelowStackPointer { address },
            ));
        }

        let read = read_logical_memory(self.ptrace, self.pid, self.breakpoints, address, size)
            .map_err(|error| match error {
                Error::AddressOverflow => {
                    VariableRuntimeError::Unavailable(VariableUnavailableReason::ValueAccess(
                        crate::ValueAccessUnavailableReason::AddressOverflow,
                    ))
                }
                error => VariableRuntimeError::Fatal(error.to_string().into()),
            })?;

        match read.completion {
            MemoryReadCompletion::Complete => Ok(Arc::from(read.bytes)),
            MemoryReadCompletion::Incomplete { next_address, .. } => Err(
                VariableRuntimeError::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                    address,
                    requested: u64::try_from(size).unwrap_or(u64::MAX),
                    completed: u64::try_from(read.bytes.len()).unwrap_or(u64::MAX),
                    next_address,
                }),
            ),
        }
    }

    fn entry_value(
        &mut self,
        parameter: EntryParameter,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<u64, VariableRuntimeError> {
        let callers = self
            .callers
            .as_ref()
            .ok_or(VariableRuntimeError::Unavailable(
                VariableUnavailableReason::EntryValue(crate::EntryValueUnavailableReason::NoCaller),
            ))?;

        callers.entry_value(self.frame, self.loaded_module.id, parameter, budget)
    }
}

fn validate_range_length(start: i128, end: i128) -> Result<i128> {
    let length = end
        .checked_sub(start)
        .filter(|length| *length >= 0)
        .ok_or_else(|| Error::InvalidValueRange("the range end precedes its start".into()))?;
    if length > i128::from(MAX_VALUE_CHILD_PAGE_LIMIT) {
        return Err(Error::InvalidValueRange(
            format!("a range may contain at most {MAX_VALUE_CHILD_PAGE_LIMIT} elements").into(),
        ));
    }

    Ok(length)
}

pub fn validate_inspection_limits(limits: crate::InspectionLimits) -> Result<()> {
    for (resource, value, maximum) in [
        (
            crate::InspectionLimit::Variables,
            limits.variables,
            MAX_INSPECTION_LIMITS.variables,
        ),
        (
            crate::InspectionLimit::ValueNodes,
            limits.value_nodes,
            MAX_INSPECTION_LIMITS.value_nodes,
        ),
        (
            crate::InspectionLimit::AggregateDepth,
            limits.aggregate_depth,
            MAX_INSPECTION_LIMITS.aggregate_depth,
        ),
        (
            crate::InspectionLimit::MemoryReads,
            limits.memory_reads,
            MAX_INSPECTION_LIMITS.memory_reads,
        ),
        (
            crate::InspectionLimit::MemoryBytes,
            limits.memory_bytes,
            MAX_INSPECTION_LIMITS.memory_bytes,
        ),
        (
            crate::InspectionLimit::ExpressionWork,
            limits.expression_work,
            MAX_INSPECTION_LIMITS.expression_work,
        ),
    ] {
        if value == 0 || value > maximum {
            return Err(Error::InvalidInspectionLimit {
                resource,
                value,
                maximum,
            });
        }
    }

    Ok(())
}
