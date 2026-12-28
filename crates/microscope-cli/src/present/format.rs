use std::fmt::Write as _;

use microscope_engine::{
    AddressDescription, Backtrace, ByteOrder, CoreDumpInfo, CoreModuleState, DecodedInstruction,
    FunctionInfo, IndirectTarget, InstructionReferenceKind, InstructionTokenKind,
    LoadedModuleSnapshot, ModuleId, ModuleIdentity, ModuleImage, StackFrame, StackSegment,
    SymbolExtentProvenance, SymbolLocation, TaskSnapshot, Watchpoint, WatchpointInvalidation,
};

use super::frames;
use super::terminal::{Renderer, Role};
use super::value;

pub fn expression_error(text: &str, error: &microscope_engine::ExpressionError) -> String {
    let start = (error.span.start as usize).min(text.len());
    let end = (error.span.end as usize).clamp(start, text.len());
    let column = text.get(..start).map_or(0, |prefix| prefix.chars().count());
    let width = text
        .get(start..end)
        .map_or(0, |span| span.chars().count())
        .max(1);
    let mut output = format!(
        "{}\n    {text}\n    {}{}",
        error.message,
        " ".repeat(column),
        "^".repeat(width)
    );
    if let Some(hint) = &error.hint {
        let _ = write!(output, "\nhint: {hint}");
    }

    output
}

const MAX_ARGUMENTS: usize = 24;

pub fn elide_arguments(name: &str) -> String {
    let mut elided = String::with_capacity(name.len());
    let mut depth = 0_usize;
    let mut opened = 0;
    for (at, character) in name.char_indices() {
        match character {
            '>' if name[..at].ends_with('-') => {}
            '<' => {
                if depth == 0 {
                    opened = at;
                }

                depth += 1;
                continue;
            }
            '>' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let list = &name[opened..=at];
                    if list.chars().count() - 2 > MAX_ARGUMENTS {
                        elided.push_str("<…>");
                    } else {
                        elided.push_str(list);
                    }
                }

                continue;
            }
            _ => {}
        }

        if depth == 0 {
            elided.push(character);
        }
    }

    if depth > 0 {
        return name.to_owned();
    }

    elided
}

pub fn plural(count: u64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

pub fn watch_subject(watchpoint: &Watchpoint) -> String {
    watchpoint.expression.as_ref().map_or_else(
        || format!("{}:{}", watchpoint.address, watchpoint.byte_size),
        ToString::to_string,
    )
}

pub const fn invalidation_text(reason: WatchpointInvalidation) -> &'static str {
    match reason {
        WatchpointInvalidation::ScopeExited => "its frame or block is no longer active",
        WatchpointInvalidation::OwnerThreadExited => "the thread owning it exited",
        WatchpointInvalidation::ModuleUnloaded => "the module owning it was unloaded",
        WatchpointInvalidation::StackMoved => {
            "its runtime moved its stack where the debugger could not follow"
        }
        WatchpointInvalidation::ObjectMoved => {
            "its runtime's collector moved it where the debugger could not follow"
        }
        WatchpointInvalidation::FrameReplaced => {
            "the runtime replaced this frame's code, and the new code stores the value elsewhere"
        }
    }
}

pub fn exception(description: &str, code: u64, renderer: Renderer<'_>) -> String {
    format!("{} ({code:#x})", renderer.paint(Role::Error, description))
}

pub fn task_labels(task: &TaskSnapshot) -> Option<String> {
    let quoted = |text: &str| {
        if !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
        {
            text.to_owned()
        } else {
            format!("{text:?}")
        }
    };

    (!task.labels.is_empty()).then(|| {
        let pairs = task
            .labels
            .iter()
            .map(|(key, value)| format!("{}: {}", quoted(key), quoted(value)))
            .collect::<Vec<_>>();
        format!("{{{}}}", pairs.join(", "))
    })
}

pub fn task_function(task: &TaskSnapshot, trace: &Backtrace) -> Option<String> {
    trace.user_frame().map_or_else(
        || {
            task.entry
                .as_ref()
                .and_then(|entry| entry.function.as_deref())
                .map(str::to_owned)
        },
        |frame| Some(frames::code(frame)),
    )
}

pub fn register_bytes(bytes: &[u8], byte_order: ByteOrder) -> String {
    let digits = |bytes: &mut dyn Iterator<Item = &u8>| {
        bytes.fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
    };

    let digits = match byte_order {
        ByteOrder::Little => digits(&mut bytes.iter().rev()),
        ByteOrder::Big => digits(&mut bytes.iter()),
    };

    format!("0x{digits}")
}

pub fn build_id_text(build_id: &[u8]) -> String {
    build_id.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

pub fn core_module_warnings(core: &CoreDumpInfo) -> Vec<String> {
    core.modules
        .iter()
        .filter_map(|module| match &module.state {
            CoreModuleState::Missing => Some(format!(
                "{} is missing; its frames and unsaved memory are unavailable{}",
                module.recorded_path.display(),
                module
                    .build_id
                    .as_deref()
                    .map(|build_id| format!(" (build-id {})", build_id_text(build_id)))
                    .unwrap_or_default()
            )),
            CoreModuleState::Loaded {
                module: loaded,
                identity: ModuleIdentity::Mismatched { detail },
            } => Some(format!(
                "{} does not match the dump ({detail}); using its metadata anyway",
                loaded.path.display()
            )),
            CoreModuleState::Loaded {
                module: loaded,
                identity: ModuleIdentity::Unverified,
            } => Some(format!(
                "{} could not be verified against the dump; using its metadata anyway",
                loaded.path.display()
            )),
            CoreModuleState::Loaded { .. } => None,
        })
        .collect()
}

pub fn code_name(function: Option<&FunctionInfo>, symbol: Option<&SymbolLocation>) -> String {
    if let Some(function) = function {
        return function.name.to_string();
    }

    let Some(symbol) = symbol else {
        return "<unknown>".to_owned();
    };

    let mut name = symbol
        .demangled_name()
        .unwrap_or_else(|| symbol.name.to_string());
    if symbol.offset != 0 {
        let _ = write!(name, "+{:#x}", symbol.offset);
    }

    if symbol.provenance == SymbolExtentProvenance::Inferred {
        name.push_str(" (unsized symbol)");
    }

    name
}

pub fn instruction_text(
    decoded: &DecodedInstruction,
    stopped: bool,
    module: Option<ModuleId>,
    modules: &LoadedModuleSnapshot,
    renderer: Renderer<'_>,
) -> String {
    let mut text = String::new();

    for token in decoded.tokens.iter() {
        let role = match token.kind {
            InstructionTokenKind::Mnemonic | InstructionTokenKind::Prefix => Some(Role::Command),
            InstructionTokenKind::Register => Some(Role::Type),
            InstructionTokenKind::Number | InstructionTokenKind::Address => Some(Role::Value),
            _ => None,
        };

        match role {
            Some(role) => _ = write!(text, "{}", renderer.paint(role, &token.text)),
            None => _ = write!(text, "{}", token.text),
        }
    }

    let slot = match decoded.indirect_target.as_deref() {
        Some(IndirectTarget::Memory { slot, .. } | IndirectTarget::Unreadable { slot, .. }) => {
            Some(slot.address)
        }
        _ => None,
    };

    for reference in decoded.references.iter() {
        if reference.kind == InstructionReferenceKind::MemoryOperand
            && Some(reference.address) == slot
        {
            continue;
        }

        let Some(name) = reference_name(&reference.description, module, modules) else {
            continue;
        };

        let name = renderer.paint(Role::Name, format!("<{name}>"));

        match reference.kind {
            InstructionReferenceKind::BranchTarget => _ = write!(text, " {name}"),
            InstructionReferenceKind::MemoryOperand => {
                _ = write!(
                    text,
                    "  {} {name}",
                    renderer.paint(Role::Muted, format_args!("# {}", reference.address))
                );
            }
        }
    }

    if let Some(target) = decoded.indirect_target.as_deref() {
        indirect_target_text(&mut text, target, stopped, module, modules, renderer);
    }

    text
}

fn indirect_target_text(
    text: &mut String,
    target: &IndirectTarget,
    stopped: bool,
    module: Option<ModuleId>,
    modules: &LoadedModuleSnapshot,
    renderer: Renderer<'_>,
) {
    let described = |description: &AddressDescription| {
        let mut text = renderer.paint(Role::Muted, description.address).to_string();
        if let Some(name) = reference_name(description, module, modules) {
            let _ = write!(text, " {}", renderer.paint(Role::Name, format!("<{name}>")));
        }

        text
    };

    let arrow = renderer.paint(Role::Muted, "->");
    match target {
        IndirectTarget::Register { target } => {
            _ = write!(
                text,
                "  {} {arrow} {}",
                renderer.paint(Role::Muted, "#"),
                described(target)
            );
        }
        IndirectTarget::Memory { slot, target } => {
            _ = write!(
                text,
                "  {} {} {arrow} {}",
                renderer.paint(Role::Muted, "#"),
                described(slot),
                described(target)
            );
        }

        IndirectTarget::Unreadable {
            slot,
            address,
            reason,
        } => {
            _ = write!(
                text,
                "  {} {} {arrow} {}",
                renderer.paint(Role::Muted, "#"),
                described(slot),
                renderer.paint(Role::Warning, format!("{reason} at {address}"))
            );
        }
        IndirectTarget::NeedsRegisters if stopped => {
            _ = write!(
                text,
                "  {} {arrow} {}",
                renderer.paint(Role::Muted, "#"),
                renderer.paint(
                    Role::Warning,
                    "unknown: a restarted system call replaces a register it uses"
                )
            );
        }
        IndirectTarget::Unsupported => {
            _ = write!(
                text,
                "  {} {arrow} {}",
                renderer.paint(Role::Muted, "#"),
                renderer.paint(Role::Warning, "not computed for this form of branch")
            );
        }
        _ => {}
    }
}

pub fn reference_name(
    description: &AddressDescription,
    from: Option<ModuleId>,
    modules: &LoadedModuleSnapshot,
) -> Option<String> {
    let module = description.module.as_ref()?;
    let mut name = match (&module.image.symbol, &module.image.section) {
        (Some(symbol), _) => code_name(None, Some(symbol)),
        (None, Some(section)) => format!("{}+{:#x}", section.name, section.offset),
        (None, None) => return None,
    };

    if Some(module.module) != from
        && let Some(file) = module_name(modules, module.module)
    {
        let _ = write!(name, " in {file}");
    }

    Some(name)
}

pub fn module_name(modules: &LoadedModuleSnapshot, module: ModuleId) -> Option<String> {
    modules
        .modules
        .iter()
        .find(|record| record.module.id == module)
        .and_then(|record| record.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

pub const fn stack_label(segment: StackSegment) -> &'static str {
    match segment {
        StackSegment::Thread => "on the thread's stack",
        StackSegment::Task => "on the task's stack",
        StackSegment::System => "on the runtime's stack",
        StackSegment::Signal => "on the signal stack",
        StackSegment::Future => "in the future the next frame drives",
        StackSegment::Unplaced => "interpreted, where in the stack unknown",
        StackSegment::Awaiting => "async callers, suspended in await",
    }
}

pub fn awaited(image: Option<&ModuleImage>, ty: microscope_engine::TypeReference) -> String {
    let name = image
        .filter(|image| image.id() == ty.image)
        .and_then(|image| image.type_info(ty))
        .map_or_else(
            || "a future".to_owned(),
            microscope_engine::TypeInfo::qualified_name,
        );

    format!("awaiting {name}")
}

pub fn awaited_frame(image: Option<&ModuleImage>, frame: &StackFrame) -> Option<String> {
    let microscope_engine::FrameKind::Awaited { ty, .. } = frame.kind else {
        return None;
    };

    let name = awaited(image, ty);

    Some(match &frame.awaiting {
        Some(awaiting) => format!("{name} — {awaiting}"),
        None => name,
    })
}

pub fn log_message(parts: &[microscope_engine::LogPart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            microscope_engine::LogPart::Text(text) => text.to_string(),
            microscope_engine::LogPart::Value {
                type_info, state, ..
            } => value::summary(type_info.as_ref(), state),
            microscope_engine::LogPart::Error { expression, error } => {
                format!("<{expression}: {error}>")
            }
        })
        .collect()
}

pub fn signal_received(
    thread: microscope_engine::ThreadId,
    info: &microscope_engine::ExceptionInfo,
    renderer: Renderer<'_>,
) -> String {
    format!(
        "thread {} received {}",
        renderer.paint(Role::Metadata, thread),
        exception(&info.description, info.code, renderer)
    )
}

pub fn child_released(
    parent: microscope_engine::ProcessId,
    child: microscope_engine::ProcessId,
    renderer: Renderer<'_>,
) -> String {
    format!(
        "process {} started process {}, which runs without microscope",
        renderer.paint(Role::Metadata, parent),
        renderer.paint(Role::Metadata, child),
    )
}

pub fn program_changed(
    process: microscope_engine::ProcessId,
    program: &std::path::Path,
    renderer: Renderer<'_>,
) -> String {
    format!(
        "process {} executed {}",
        renderer.paint(Role::Metadata, process),
        renderer.paint(Role::Metadata, program.display()),
    )
}
