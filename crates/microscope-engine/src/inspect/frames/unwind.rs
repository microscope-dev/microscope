use crate::arch::Registers;
use crate::inspect::{ProcessView, TargetView};
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::debug_info::{TailJump, VariableRuntimeError};
use crate::model::FrameMetadata;
use crate::protocol::{FramePresentation, PresentedFrame, StepKind};
use crate::runtime_model::{Crossing, InterpretedFrame, InterpretedFrameRef, futures};
use crate::unwind::{
    CallerProvider, CallerResult, FrameContext, RegisterFile, interrupted_registers_for,
    program_counter, stack_pointer,
};

pub use crate::unwind::{UnwindModule, unwind_module_for};
use crate::{
    AddressDescription, Backtrace, CallFrameUnavailableReason, CodeInstanceId, CodeInstanceKind,
    CodeRole, Error, ExecutionContext, FrameKind, ImageAddress, ImageLocation, InlineFrameLookup,
    LoadedModule, ModuleAddress, ModuleId, ModuleImage, Result, SourceLocation, StackFrame,
    StackFrameId, StackSegment, TypeReference, UnwindTermination, VariableUnavailableReason,
    VirtualAddress,
};

use crate::control::debug_thread_id;
use crate::inspect::memory::PtraceMemory;
use crate::target::traits::TargetRead;

pub fn is_loop_body(image: &ModuleImage, instance: CodeInstanceId) -> bool {
    image
        .code_instance(instance)
        .and_then(|instance| image.function(instance.function()))
        .is_some_and(|function| function.enclosing().is_some())
}

pub(super) fn variable_cfa_error(termination: &UnwindTermination) -> VariableRuntimeError {
    match termination {
        UnwindTermination::CorruptUnwindInfo { .. }
        | UnwindTermination::InvalidCaller { .. }
        | UnwindTermination::CycleDetected => {
            VariableRuntimeError::Malformed(termination.to_string().into())
        }
        _ => VariableUnavailableReason::CallFrameUnavailable(
            CallFrameUnavailableReason::UnwindTerminated(termination.to_string().into()),
        )
        .into(),
    }
}

/// For caller frames (non-zero level and not a signal frame), subtracts 1 so a
/// `call` at the end of a range resolves inside the call site rather than the
/// adjacent block or function.
pub fn frame_lookup_address(level: u32, context: &FrameContext) -> Option<VirtualAddress> {
    if level == 0 || context.signal_frame {
        Some(context.instruction)
    } else {
        context
            .instruction
            .get()
            .checked_sub(1)
            .map(VirtualAddress::new)
    }
}

pub fn make_presentation(
    instruction: VirtualAddress,
    inline_chain: &[CodeInstanceId],
    visible: usize,
) -> Result<FramePresentation> {
    debug_assert!(
        visible <= inline_chain.len(),
        "presenting {visible} inline frames of a chain of {}",
        inline_chain.len()
    );
    let hidden = inline_chain
        .len()
        .checked_sub(visible)
        .ok_or(Error::LocationUnavailable)?;
    let hidden_inline_frames = u32::try_from(hidden).map_err(|_| Error::LocationUnavailable)?;
    let frame = match visible.checked_sub(1) {
        None => PresentedFrame::Physical,
        Some(index) => {
            PresentedFrame::Inline(*inline_chain.get(index).ok_or(Error::LocationUnavailable)?)
        }
    };

    Ok(FramePresentation {
        instruction,
        frame,
        hidden_inline_frames,
    })
}

/// Stopping right at an inlined call's entry hides that inline frame unless
/// `reveal_new_inline` is set (e.g. stepping into source), except for inlined
/// loop bodies which are always shown. A library is not revealed, only what it
/// calls back.
pub fn default_inline_visible_count(
    module_image: &ModuleImage,
    inline_chain: &[CodeInstanceId],
    image_address: ImageAddress,
    reveal_new_inline: bool,
) -> usize {
    inline_chain
        .iter()
        .position(|instance| {
            module_image
                .code_instance(*instance)
                .is_some_and(|instance| {
                    instance.ranges().any(|range| range.start == image_address)
                        || instance
                            .breakpoint_entry()
                            .is_some_and(|entry| entry.address == image_address)
                })
        })
        .map_or(inline_chain.len(), |index| {
            inline_chain
                .iter()
                .skip(index)
                .position(|instance| is_loop_body(module_image, *instance))
                .map_or_else(
                    || {
                        let program = inline_chain
                            .iter()
                            .skip(index)
                            .position(|instance| !is_library(module_image, *instance));
                        match program {
                            Some(inner) if reveal_new_inline => index + inner + 1,
                            _ => index,
                        }
                    },
                    |body| index + body + 1,
                )
        })
}

fn is_library(image: &ModuleImage, instance: CodeInstanceId) -> bool {
    image
        .code_instance(instance)
        .and_then(|instance| image.function(instance.function()))
        .is_some_and(|function| {
            crate::StepRuntime::needed(function.role()) > crate::StepRuntime::Skip
        })
}

pub fn presentation_visible_count(
    location: &ImageLocation,
    presentation: &FramePresentation,
) -> Result<usize> {
    if matches!(presentation.frame, PresentedFrame::Ambiguous(_)) {
        return Err(Error::AmbiguousInlineFrame);
    }

    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return match presentation.frame {
            PresentedFrame::Physical => Ok(0),
            PresentedFrame::Inline(_) | PresentedFrame::Ambiguous(_) => {
                Err(Error::LocationUnavailable)
            }
        };
    };

    let visible = match presentation.frame {
        PresentedFrame::Physical => 0,
        PresentedFrame::Inline(selected) => chain
            .instances
            .iter()
            .position(|instance| *instance == selected)
            .map(|index| index + 1)
            .ok_or(Error::LocationUnavailable)?,
        PresentedFrame::Ambiguous(_) => return Err(Error::AmbiguousInlineFrame),
    };

    let hidden =
        u32::try_from(chain.instances.len() - visible).map_err(|_| Error::LocationUnavailable)?;
    if hidden != presentation.hidden_inline_frames {
        return Err(Error::LocationUnavailable);
    }

    Ok(visible)
}

pub fn apply_presentation(
    module_image: &ModuleImage,
    location: &mut ImageLocation,
    presentation: &FramePresentation,
) -> Result<()> {
    let visible = presentation_visible_count(location, presentation)?;
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return Ok(());
    };

    let selected_instance = visible
        .checked_sub(1)
        .and_then(|index| chain.instances.get(index).copied())
        .or(location.physical_instance);

    location.function = selected_instance
        .and_then(|instance| module_image.code_instance(instance))
        .and_then(|instance| module_image.function(instance.function()))
        .map(crate::Function::info);
    location.source = visible_source(module_image, location, &chain.instances, visible);

    Ok(())
}

pub fn selected_code_instance(
    location: &ImageLocation,
    presentation: &FramePresentation,
) -> Result<Option<CodeInstanceId>> {
    presentation_visible_count(location, presentation)?;

    Ok(match presentation.frame {
        PresentedFrame::Physical => location.physical_instance,
        PresentedFrame::Inline(instance) => Some(instance),
        PresentedFrame::Ambiguous(_) => return Err(Error::AmbiguousInlineFrame),
    })
}

pub fn source_for_code_instance(
    module_image: &ModuleImage,
    location: &ImageLocation,
    selected: CodeInstanceId,
) -> Option<SourceLocation> {
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return (location.physical_instance == Some(selected))
            .then(|| location.source.clone())
            .flatten();
    };

    let visible = if location.physical_instance == Some(selected) {
        0
    } else {
        chain
            .instances
            .iter()
            .position(|instance| *instance == selected)?
            + 1
    };

    visible_source(module_image, location, &chain.instances, visible)
}

pub(super) fn visible_source(
    module_image: &ModuleImage,
    location: &ImageLocation,
    chain: &[CodeInstanceId],
    visible: usize,
) -> Option<SourceLocation> {
    chain.get(visible).map_or_else(
        || location.source.clone(),
        |hidden| module_image.code_instance(*hidden).and_then(call_site),
    )
}

pub(super) fn call_site(instance: crate::CodeInstance<'_>) -> Option<SourceLocation> {
    match instance.kind() {
        CodeInstanceKind::Inline { call_site } => call_site,
        CodeInstanceKind::OutOfLine => None,
    }
}

pub fn code_instance_is_active(location: &ImageLocation, selected: CodeInstanceId) -> bool {
    if location.physical_instance == Some(selected) {
        return true;
    }

    match &location.inline_frames {
        InlineFrameLookup::None => false,
        InlineFrameLookup::Unique(chain) => chain.instances.contains(&selected),
        InlineFrameLookup::Ambiguous(chains) => chains
            .iter()
            .any(|chain| chain.instances.contains(&selected)),
    }
}

pub fn source_step_destination(
    module_image: &ModuleImage,
    location: &ImageLocation,
    kind: StepKind,
) -> bool {
    location.source.is_some()
        && (kind == StepKind::Out
            || module_image
                .line_entry_containing(location.address)
                .is_some_and(|entry| entry.statement))
        || inlined_call_begins(module_image, location)
}

pub(super) fn inlined_call_begins(module_image: &ModuleImage, location: &ImageLocation) -> bool {
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return false;
    };

    chain.instances.iter().any(|instance| {
        module_image
            .code_instance(*instance)
            .and_then(crate::image::functions::CodeInstance::breakpoint_entry)
            .is_some_and(|entry| entry.address == location.address)
    })
}

pub fn source_line_changed(
    start: Option<&SourceLocation>,
    current: Option<&SourceLocation>,
) -> bool {
    current.is_some_and(|current| {
        start.is_none_or(|start| start.file != current.file || start.line != current.line)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameOrigin {
    pub activation: usize,

    pub source: FrameSource,
}

impl FrameOrigin {
    const fn of(activation: usize) -> Self {
        Self {
            activation,
            source: FrameSource::Activation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSource {
    Activation,

    TailCall(ModuleId, ImageAddress),

    Future(usize),

    Interpreted(usize),

    Described {
        runtime: crate::RuntimeId,
        inlined: bool,
        live_registers: bool,
    },
}

pub struct Expanded {
    pub trace: Backtrace,
    pub origins: Vec<FrameOrigin>,

    pub futures: Vec<futures::AsyncFrame>,

    pub interpreted: Vec<crate::inspect::interpreted::Placed>,

    pub awaiting: Vec<(usize, crate::RuntimeId, crate::runtime_model::Awaiting)>,
}

impl Expanded {
    pub fn check_invariants(&self, activations: usize) {
        let frames = &self.trace.frames;
        debug_assert_eq!(
            self.origins.len(),
            frames.len(),
            "every frame has one origin"
        );
        for (level, (frame, origin)) in frames.iter().zip(&self.origins).enumerate() {
            debug_assert!(
                usize::try_from(frame.level).is_ok_and(|claimed| claimed == level),
                "the frame at {level} claims level {}",
                frame.level
            );
            debug_assert_eq!(
                frame.id,
                StackFrameId::new(frame.level),
                "the frame at {level} is not identified by its level"
            );
            debug_assert!(
                origin.activation < activations,
                "the frame at {level} comes from activation {} of {activations}",
                origin.activation
            );
            debug_assert!(
                match origin.source {
                    FrameSource::Future(future) => future < self.futures.len(),
                    FrameSource::Interpreted(frame) => frame < self.interpreted.len(),
                    FrameSource::Activation
                    | FrameSource::TailCall(..)
                    | FrameSource::Described { .. } => true,
                },
                "the frame at {level} is {:?} of {} futures and {} interpreted frames",
                origin.source,
                self.futures.len(),
                self.interpreted.len()
            );
        }

        for note in self.trace.unfollowed.iter() {
            debug_assert!(
                usize::try_from(note.driver.get()).is_ok_and(|driver| driver < frames.len()),
                "a future not followed names frame {} of {}",
                note.driver.get(),
                frames.len()
            );
        }
    }
}

pub(super) fn expand_inline_backtrace(
    stack: &PhysicalStack,
    subject: ExecutionContext,
    modules: &[UnwindModule<'_>],
    presentation: Option<&FramePresentation>,
    tail_jumps: &mut dyn FnMut(usize, (ModuleId, ImageAddress)) -> Vec<TailJump>,
) -> Result<Expanded> {
    let mut frames = Vec::new();
    let mut origins = Vec::new();

    for (activation, physical) in stack.frames.iter().enumerate() {
        let first = frames.len();
        let code = expand_activation(stack, activation, modules, presentation, &mut frames)?;
        origins.resize(frames.len(), FrameOrigin::of(activation));

        if let Some((module, address)) = code
            && !physical.context.signal_frame
        {
            for jump in tail_jumps(activation, (module.loaded.id, address)) {
                let Ok(instruction) = module.loaded.virtual_address(jump.instruction) else {
                    break;
                };

                let lookup = module.loaded.virtual_address(jump.lookup)?;

                push_code_frames(
                    &mut frames,
                    FrameKind::TailCall,
                    module,
                    jump.lookup,
                    instruction,
                    lookup,
                    None,
                )?;
                origins.resize(
                    frames.len(),
                    FrameOrigin {
                        activation,
                        source: FrameSource::TailCall(module.loaded.id, jump.lookup),
                    },
                );
            }
        }

        for frame in frames.iter_mut().skip(first) {
            frame.segment = physical.segment;
        }
    }

    let expanded = Expanded {
        trace: Backtrace {
            context: subject,
            frames: frames.into(),
            termination: stack.termination.clone(),
            unfollowed: Arc::from([]),
        },
        origins,
        futures: Vec::new(),
        interpreted: Vec::new(),
        awaiting: Vec::new(),
    };

    if cfg!(debug_assertions) {
        expanded.check_invariants(stack.frames.len());
    }

    Ok(expanded)
}

pub(super) fn expand_activation<'a>(
    stack: &PhysicalStack,
    activation: usize,
    modules: &[UnwindModule<'a>],
    presentation: Option<&FramePresentation>,
    frames: &mut Vec<StackFrame>,
) -> Result<Option<(UnwindModule<'a>, ImageAddress)>> {
    let context = &stack
        .frames
        .get(activation)
        .ok_or_else(|| Error::internal("an expanded activation was unwound"))?
        .context;
    let kind = if context.signal_frame {
        FrameKind::Signal
    } else {
        FrameKind::Physical
    };

    let lookup = stack.lookup_address(activation);
    let located = lookup.and_then(|address| unwind_module_for(modules, address));
    let (Some(lookup), Some((frame_module, image_address))) = (lookup, located) else {
        let level = frame_level(frames.len())?;
        frames.push(StackFrame::new(level, kind, None, context.instruction));
        return Ok(None);
    };

    let presentation = presentation.filter(|_| {
        activation == 0
            && modules
                .first()
                .is_some_and(|main| main.loaded.id == frame_module.loaded.id)
    });
    push_code_frames(
        frames,
        kind,
        frame_module,
        image_address,
        context.instruction,
        lookup,
        presentation,
    )?;

    Ok(Some((frame_module, image_address)))
}

pub(super) fn frame_level(len: usize) -> Result<u32> {
    u32::try_from(len).map_err(|_| Error::internal("frame count fits in u32"))
}

pub(super) fn push_code_frames(
    frames: &mut Vec<StackFrame>,
    kind: FrameKind,
    frame_module: UnwindModule<'_>,
    image_address: ImageAddress,
    instruction: VirtualAddress,
    lookup: VirtualAddress,
    presentation: Option<&FramePresentation>,
) -> Result<()> {
    let module_image = frame_module.image;
    let location = module_image.locate(image_address);
    let module = Some(frame_module.loaded.id);
    let physical_source = if let InlineFrameLookup::Unique(chain) = &location.inline_frames {
        let visible = match presentation {
            Some(presentation) => presentation_visible_count(&location, presentation)?,
            None => chain.instances.len(),
        };

        let mut source = visible_source(module_image, &location, &chain.instances, visible);

        let shown = chain
            .instances
            .get(..visible)
            .ok_or_else(|| Error::internal("a presentation shows part of its inline chain"))?;
        for &instance_id in shown.iter().rev() {
            let instance = module_image
                .code_instance(instance_id)
                .ok_or_else(|| Error::internal("inline chain references a known instance"))?;
            let function = module_image
                .function(instance.function())
                .map(crate::Function::info);
            let level = frame_level(frames.len())?;
            let role = function
                .as_ref()
                .map_or(CodeRole::Ordinary, |function| function.role);

            frames.push(StackFrame::from_parts(
                level,
                FrameKind::Inline,
                module,
                Some(instruction),
                FrameMetadata {
                    code_instance: Some(instance.id()),
                    function,
                    source,
                    symbol: None,
                    role,
                },
            ));
            source = call_site(instance);
        }

        source
    } else {
        location.source.clone()
    };

    let physical_instance = location
        .physical_instance
        .and_then(|instance| module_image.code_instance(instance));
    let function = physical_instance
        .and_then(|instance| module_image.function(instance.function()))
        .map(crate::Function::info);
    let level = frame_level(frames.len())?;

    frames.push(StackFrame::from_parts(
        level,
        kind,
        module,
        Some(instruction),
        FrameMetadata {
            code_instance: physical_instance.map(crate::image::functions::CodeInstance::id),
            function,
            source: physical_source,
            symbol: location.symbol.map(|mut symbol| {
                symbol.offset += instruction.get() - lookup.get();
                symbol
            }),
            role: module_image.code_role(image_address),
        },
    ));
    Ok(())
}

#[derive(Clone)]
pub struct PhysicalFrame {
    pub context: FrameContext,
    pub registers: RegisterFile,

    pub segment: StackSegment,
}

#[derive(Clone)]
pub struct PhysicalStack {
    pub native: Option<Registers>,

    pub after_call: bool,
    pub frames: Vec<PhysicalFrame>,
    pub termination: UnwindTermination,
}

impl PhysicalStack {
    pub fn lookup_address(&self, activation: usize) -> Option<VirtualAddress> {
        let caller = activation != 0 || self.after_call;
        frame_lookup_address(u32::from(caller), &self.frames.get(activation)?.context)
    }

    pub fn registers(&self, activation: usize) -> Option<FrameRegisters> {
        match self.native {
            Some(native) if activation == 0 => Some(FrameRegisters::Thread(native)),
            _ => self
                .frames
                .get(activation)
                .map(|frame| FrameRegisters::Caller(frame.registers.clone())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StackRoot {
    pub context: ExecutionContext,
    pub origin: RootOrigin,
}

#[derive(Debug, Clone)]
pub enum RootOrigin {
    Thread(Pid),

    Saved {
        registers: Box<RegisterFile>,

        after_call: bool,

        reader: Pid,
    },

    Suspended {
        future: VirtualAddress,
        ty: TypeReference,
        module: LoadedModule,
        reader: Pid,
    },

    Interpreted {
        runtime: crate::RuntimeId,
        frames: Arc<[InterpretedFrame]>,
        end: Option<Arc<str>>,
        reader: Pid,
    },
}

impl StackRoot {
    pub const fn of_thread(pid: Pid) -> Self {
        Self {
            context: ExecutionContext::Thread(debug_thread_id(pid)),
            origin: RootOrigin::Thread(pid),
        }
    }

    pub const fn reader(&self) -> Pid {
        match self.origin {
            RootOrigin::Thread(pid)
            | RootOrigin::Saved { reader: pid, .. }
            | RootOrigin::Suspended { reader: pid, .. }
            | RootOrigin::Interpreted { reader: pid, .. } => pid,
        }
    }

    pub const fn thread(&self) -> Option<Pid> {
        match self.origin {
            RootOrigin::Thread(pid) => Some(pid),
            RootOrigin::Saved { .. }
            | RootOrigin::Suspended { .. }
            | RootOrigin::Interpreted { .. } => None,
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "one per frame the debugger resolves; a register file is inline so that unwinding a sample allocates nothing"
)]
pub enum FrameRegisters {
    Thread(Registers),

    Caller(RegisterFile),

    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameScope {
    Unavailable,

    Function,

    Inline(CodeInstanceId),

    Suspended {
        object: VirtualAddress,
        ty: TypeReference,
        state: u64,
    },

    Interpreted {
        runtime: crate::RuntimeId,
        frame: InterpretedFrameRef,
    },
}

pub(super) fn source_scope(frame: &StackFrame, source: FrameSource, fp: Option<u64>) -> FrameScope {
    match (frame.kind, frame.code_instance, source) {
        (
            _,
            _,
            FrameSource::Described {
                runtime,
                inlined: false,
                live_registers,
            },
        ) => fp.map_or(FrameScope::Unavailable, |fp| FrameScope::Interpreted {
            runtime,
            frame: InterpretedFrameRef {
                address: VirtualAddress::new(fp),
                live_registers,
            },
        }),
        (_, _, FrameSource::Described { inlined: true, .. }) | (_, None, _) => {
            FrameScope::Unavailable
        }
        (FrameKind::Inline, Some(instance), _) => FrameScope::Inline(instance),
        (
            FrameKind::Physical
            | FrameKind::Signal
            | FrameKind::TailCall
            | FrameKind::Async { .. }
            | FrameKind::Awaited { .. }
            | FrameKind::Interpreted { .. },
            Some(_),
            _,
        ) => FrameScope::Function,
    }
}

pub struct ResolvedFrame {
    pub id: StackFrameId,

    pub presented: PresentedFrame,

    pub frame: Option<StackFrame>,

    pub code: Option<(ModuleId, ImageAddress)>,
    pub scope: FrameScope,
    pub registers: FrameRegisters,
    pub cfa: std::result::Result<VirtualAddress, VariableRuntimeError>,

    pub activation: usize,

    pub below_stack_pointer: Option<std::ops::Range<u64>>,
}

pub fn describe_address(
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

pub struct RoleCallerProvider<'a, 'c> {
    pub dwarf: DwarfCallerProvider<'a>,

    pub stacks: Vec<(std::ops::Range<u64>, StackSegment)>,

    pub other: StackSegment,
    pub cross: &'c mut CrossStacks<'c>,

    pub carried: Option<StackSegment>,

    pub dispatched: bool,
}

impl RoleCallerProvider<'_, '_> {
    pub fn segment(&self) -> StackSegment {
        self.carried.unwrap_or_else(|| self.bounded_segment())
    }

    fn bounded_segment(&self) -> StackSegment {
        let sp_reg = stack_pointer(self.dwarf.memory.ptrace.target().architecture);
        self.dwarf
            .registers
            .get(sp_reg)
            .and_then(|pointer| {
                self.stacks
                    .iter()
                    .find_map(|(stack, segment)| stack.contains(&pointer).then_some(*segment))
            })
            .unwrap_or(self.other)
    }

    fn role_at(&self, address: VirtualAddress) -> Option<CodeRole> {
        unwind_module_for(&self.dwarf.modules, address)
            .map(|(module, address)| module.image.code_role(address))
    }

    fn interrupted(&mut self) -> CallerResult {
        let target = self.dwarf.memory.ptrace.target();
        let sp_reg = stack_pointer(target.architecture);
        let pc_reg = program_counter(target.architecture);
        let Some(context) = self.dwarf.registers.get(sp_reg) else {
            return CallerResult::Finished(UnwindTermination::RegisterUnavailable {
                register: match target.architecture {
                    crate::Architecture::X86_64 => "rsp".into(),
                    crate::Architecture::Aarch64 => "sp".into(),
                },
            });
        };

        let registers = match interrupted_registers_for(
            target,
            &self.dwarf.registers,
            &mut self.dwarf.memory,
        ) {
            Ok(registers) => registers,
            Err(address) => {
                return CallerResult::Finished(UnwindTermination::MemoryReadFailed { address });
            }
        };

        let instruction = registers.get(pc_reg).unwrap_or(0);
        self.dwarf.first = false;
        self.dwarf.registers = registers;
        self.carried = None;
        self.dispatched = false;

        CallerResult::Caller(FrameContext {
            instruction: VirtualAddress::new(instruction),
            cfa: Some(VirtualAddress::new(context)),
            signal_frame: true,
        })
    }
}

pub type CrossStacks<'c> = dyn FnMut(ModuleId, &RegisterFile, bool) -> Option<std::result::Result<Crossing, Arc<str>>>
    + 'c;

impl CallerProvider for RoleCallerProvider<'_, '_> {
    fn caller(&mut self, current: &FrameContext) -> CallerResult {
        self.carried = Some(self.segment());

        match self.caller_by_role(current) {
            CallerResult::Caller(caller)
                if self.role_at(caller.instruction) == Some(CodeRole::SignalTrampoline) =>
            {
                CallerResult::Caller(FrameContext {
                    signal_frame: true,
                    ..caller
                })
            }
            result => result,
        }
    }
}

impl RoleCallerProvider<'_, '_> {
    fn caller_by_role(&mut self, current: &FrameContext) -> CallerResult {
        if self.role_at(current.instruction) == Some(CodeRole::SignalTrampoline) {
            return self.interrupted();
        }

        let role = self.dwarf.lookup_address(current).and_then(|lookup| {
            unwind_module_for(&self.dwarf.modules, lookup)
                .map(|(module, address)| (module.loaded.id, module.image.code_role(address)))
        });
        let unresolved = |reason: Arc<str>| {
            CallerResult::Finished(UnwindTermination::UnresolvedStackSwitch { reason })
        };

        match role {
            Some((_, CodeRole::Outermost)) => CallerResult::Finished(UnwindTermination::Complete),
            Some((module, CodeRole::StackSwitch)) => {
                let after_call = !self.dwarf.first && !current.signal_frame;

                match (self.cross)(module, &self.dwarf.registers, after_call) {
                    None => unresolved("no runtime model reads the module's runtime".into()),
                    Some(Err(reason)) => unresolved(reason),
                    Some(Ok(Crossing::Stay)) => self.dwarf.caller(current),
                    Some(Ok(Crossing::Outermost)) => {
                        CallerResult::Finished(UnwindTermination::Complete)
                    }

                    // Stop once unwinding crosses out of a dispatched task back into the scheduler.
                    Some(Ok(Crossing::Resume(_) | Crossing::Continue(_) | Crossing::Begin(_)))
                        if self.dispatched =>
                    {
                        CallerResult::Finished(UnwindTermination::Complete)
                    }
                    Some(Ok(Crossing::Resume(registers))) => {
                        self.dwarf.registers = registers;
                        self.dwarf.stack_start = None;
                        self.carried = None;
                        self.dispatched = false;
                        self.dwarf.caller(current)
                    }
                    Some(Ok(
                        ref crossed @ (Crossing::Continue(ref registers)
                        | Crossing::Begin(ref registers)),
                    )) => {
                        let pc_reg =
                            program_counter(self.dwarf.memory.ptrace.target().architecture);
                        let Some(instruction) = registers.get(pc_reg) else {
                            return unresolved("the task saved no instruction".into());
                        };

                        self.dwarf.first = false;
                        self.dwarf.registers = registers.clone();
                        self.dwarf.stack_start = None;
                        self.carried = None;
                        self.dispatched = false;

                        CallerResult::Caller(FrameContext {
                            instruction: VirtualAddress::new(instruction),
                            cfa: None,
                            // It has yet to run the instruction, as if interrupted there.
                            signal_frame: matches!(crossed, Crossing::Begin(_)),
                        })
                    }
                }
            }
            Some((_, CodeRole::Dispatch)) => {
                self.dispatched = true;
                self.dwarf.caller(current)
            }

            Some((_, CodeRole::TrapEntry)) => match self.dwarf.caller(current) {
                CallerResult::Caller(caller) => CallerResult::Caller(FrameContext {
                    signal_frame: true,
                    ..caller
                }),
                finished @ CallerResult::Finished(_) => finished,
            },
            _ => self.dwarf.caller(current),
        }
    }
}

pub struct DwarfCallerProvider<'a> {
    pub modules: Vec<UnwindModule<'a>>,
    pub registers: RegisterFile,
    pub memory: PtraceMemory<'a>,
    pub first: bool,

    pub stack_start: Option<u64>,

    pub runtime_code: Vec<crate::inspect::runtimes::ProcessCode>,
}

pub fn caller_provider<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtimes: &[crate::inspect::runtimes::BoundRuntime],
    pid: Pid,
    registers: RegisterFile,
    first: bool,
) -> DwarfCallerProvider<'a> {
    DwarfCallerProvider {
        modules: view.unwind_modules(process),
        registers,
        memory: PtraceMemory {
            ptrace: view.ptrace,
            pid,
        },
        first,
        stack_start: process
            .threads
            .stack_start(pid)
            .or_else(|| crate::inspect::stack_start::unseen_stack_start(view, process, pid)),
        runtime_code: crate::inspect::runtimes::runtime_process_code(view, process, runtimes, pid)
            .into_iter()
            .flatten()
            .chain(runtimes.iter().flat_map(|runtime| {
                runtime
                    .model
                    .jit_code()
                    .map_or_else(
                        Vec::new,
                        crate::runtime_model::JitCodeRuntime::frame_pointer_code,
                    )
                    .into_iter()
                    .map(|range| crate::inspect::runtimes::ProcessCode {
                        process: crate::AddressRange {
                            start: VirtualAddress::new(0),
                            end: VirtualAddress::new(0),
                        },
                        image: Some((runtime.module.image, range)),
                    })
            }))
            .collect(),
    }
}

impl DwarfCallerProvider<'_> {
    fn in_runtime_code(
        &self,
        address: VirtualAddress,
        module: &UnwindModule<'_>,
        image_address: ImageAddress,
    ) -> bool {
        let code = Some((module.loaded.image, image_address));
        self.runtime_code
            .iter()
            .any(|range| range.holds(address, code))
    }

    fn lookup_address(&self, current: &FrameContext) -> Option<VirtualAddress> {
        frame_lookup_address(u32::from(!self.first), current)
    }

    fn zero_return_address(&self, cfa: VirtualAddress) -> UnwindTermination {
        // A zero return address above the thread's stack start is a normal thread
        // bottom; inside the thread's own stack it signals broken unwind state.
        let sp_reg = stack_pointer(self.memory.ptrace.target().architecture);
        let floor = self
            .registers
            .get(sp_reg)
            .into_iter()
            .chain(self.stack_start)
            .max();
        if floor.is_none_or(|floor| cfa.get() > floor) {
            return UnwindTermination::Complete;
        }

        UnwindTermination::InvalidCaller {
            description: "the return address is zero, in the thread's own stack".into(),
        }
    }

    fn cfa_at(
        &mut self,
        address: VirtualAddress,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        let (module, image_address) = unwind_module_for(&self.modules, address)
            .ok_or(UnwindTermination::ModuleNotFound { address })?;

        let cfa = module
            .unwind
            .cfa(image_address, &self.registers, &mut self.memory);
        match cfa {
            Err(UnwindTermination::NoUnwindInfo { .. })
                if self.in_runtime_code(address, &module, image_address) =>
            {
                crate::debug_info::runtime_code::cfa_at_for(
                    self.memory.ptrace.target(),
                    address,
                    &self.registers,
                    &mut self.memory,
                )
            }
            cfa => cfa,
        }
        .map_err(|mut termination| {
            if let UnwindTermination::NoUnwindInfo { address: missing } = &mut termination {
                *missing = address;
            }

            termination
        })
    }

    fn unwind_at(
        &mut self,
        address: VirtualAddress,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        let (module, image_address) = unwind_module_for(&self.modules, address)
            .ok_or(UnwindTermination::ModuleNotFound { address })?;

        match module
            .unwind
            .unwind(image_address, &self.registers, &mut self.memory)
        {
            Err(UnwindTermination::NoUnwindInfo { .. })
                if self.in_runtime_code(address, &module, image_address) =>
            {
                crate::debug_info::runtime_code::caller_at_for(
                    self.memory.ptrace.target(),
                    address,
                    &self.registers,
                    &mut self.memory,
                )
            }
            step => step,
        }
        .map_err(|mut termination| {
            if let UnwindTermination::NoUnwindInfo { address: missing } = &mut termination {
                *missing = address;
            }

            termination
        })
    }

    pub fn frame_cfa(
        &mut self,
        current: &FrameContext,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        let lookup = self
            .lookup_address(current)
            .ok_or(UnwindTermination::Complete)?;
        match self.cfa_at(lookup) {
            Err(
                err @ (UnwindTermination::ModuleNotFound { .. }
                | UnwindTermination::NoUnwindInfo { .. }),
            ) if lookup != current.instruction => {
                // Only fall back from `pc - 1` to `pc` when `pc - 1` is unmapped or lacks
                // unwind info, preserving `pc - 1` for normal and `noreturn` calls.
                match self.cfa_at(current.instruction) {
                    Err(
                        UnwindTermination::ModuleNotFound { .. }
                        | UnwindTermination::NoUnwindInfo { .. },
                    ) => Err(err),
                    other => other,
                }
            }
            other => other,
        }
    }
}

impl CallerProvider for DwarfCallerProvider<'_> {
    fn caller(&mut self, current: &FrameContext) -> CallerResult {
        let arch = self.memory.ptrace.target().architecture;
        if self.first
            && let Some(stack) = self.registers.get(stack_pointer(arch))
            && !self.memory.ptrace.memory_written(stack)
        {
            return CallerResult::Finished(UnwindTermination::StackNotSaved {
                address: VirtualAddress::new(stack),
            });
        }

        let Some(lookup) = self.lookup_address(current) else {
            return CallerResult::Finished(UnwindTermination::Complete);
        };

        self.first = false;
        let step = match self.unwind_at(lookup) {
            Ok(step) => step,
            Err(
                err @ (UnwindTermination::ModuleNotFound { .. }
                | UnwindTermination::NoUnwindInfo { .. }),
            ) if lookup != current.instruction => {
                // Only fall back from `pc - 1` to `pc` when `pc - 1` is unmapped or lacks
                // unwind info, preserving `pc - 1` for normal and `noreturn` calls.
                match self.unwind_at(current.instruction) {
                    Ok(step) => step,
                    Err(
                        UnwindTermination::ModuleNotFound { .. }
                        | UnwindTermination::NoUnwindInfo { .. },
                    ) => return CallerResult::Finished(err),
                    Err(termination) => return CallerResult::Finished(termination),
                }
            }
            Err(termination) => return CallerResult::Finished(termination),
        };

        let Some(instruction) = step.registers.get(program_counter(arch)) else {
            return CallerResult::Finished(UnwindTermination::Complete);
        };

        if instruction == 0 {
            return CallerResult::Finished(self.zero_return_address(step.cfa));
        }

        if step.cfa.get() == current.cfa.map_or(0, VirtualAddress::get)
            && instruction == current.instruction.get()
        {
            return CallerResult::Finished(UnwindTermination::InvalidCaller {
                description: "caller did not make progress".into(),
            });
        }

        self.registers = step.registers;
        CallerResult::Caller(FrameContext {
            instruction: VirtualAddress::new(instruction),
            cfa: Some(step.cfa),
            signal_frame: step.signal_frame,
        })
    }
}
