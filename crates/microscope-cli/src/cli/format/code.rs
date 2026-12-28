use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use microscope_engine::{
    AddressDescription, Backtrace, BlockCompletion, BoundaryConflict, BoundaryEvidence, ByteOrder,
    CodeRole, ContextShortfall, CoreDumpInfo, CoreModuleState, DisassembledInstruction,
    Disassembly, DisassemblyBlock, DisassemblyView, FunctionOrigin, GlobalVariablePage, LineNumber,
    LoadedModuleSnapshot, MemoryRead, MemoryReadCompletion, ModuleId, ModuleIdentity, ModuleImage,
    RegisterSnapshot, SourceContext, SourceLine, StackFrame, SymbolExtentProvenance,
    TargetBoundary, Unfollowed, UnwindTermination, VirtualAddress,
};

use super::super::terminal::{Renderer, Role};
use super::super::value::bound_output;
use super::{HEX_DUMP_BYTES_PER_LINE, enabled_mark};
use crate::present::format::{
    awaited, build_id_text, code_name, module_name, plural, register_bytes, stack_label,
};
use crate::present::frames;

pub fn registers(registers: &RegisterSnapshot, renderer: Renderer<'_>) -> String {
    format_register_list(&registers.registers, registers.target.byte_order, renderer)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no register matched '{0}'")]
pub struct RegisterFilterError(String);

pub fn registers_filtered(
    registers: &RegisterSnapshot,
    filters: &[&str],
    renderer: Renderer<'_>,
) -> std::result::Result<String, RegisterFilterError> {
    if filters
        .iter()
        .any(|filter| filter.eq_ignore_ascii_case("all"))
    {
        return Ok(self::registers(registers, renderer));
    }

    if filters.is_empty() {
        let general: Vec<_> = registers
            .registers
            .iter()
            .filter(|value| is_general_purpose_register(&value.register.name.to_ascii_lowercase()))
            .cloned()
            .collect();
        let shown = if general.is_empty() {
            registers.registers.as_ref()
        } else {
            general.as_slice()
        };
        return Ok(format_register_list(
            shown,
            registers.target.byte_order,
            renderer,
        ));
    }

    let mut selected = vec![false; registers.registers.len()];
    for &raw in filters {
        let token = raw.trim_start_matches(['$', '%']);
        let lower = token.to_ascii_lowercase();
        let mut matched = false;
        for (index, value) in registers.registers.iter().enumerate() {
            let name = value.register.name.to_ascii_lowercase();
            let hits = match lower.as_str() {
                "gp" | "gpr" | "general" => is_general_purpose_register(&name),
                "fp" | "fpu" | "float" => is_fpu_register(&name),
                "vec" | "vector" | "simd" => {
                    name.starts_with("xmm")
                        || name.starts_with("ymm")
                        || name.starts_with("zmm")
                        || is_opmask_register(&name)
                }
                "xmm" | "ymm" | "zmm" => name.starts_with(&lower),
                "k" | "opmask" => is_opmask_register(&name),
                _ => name == lower,
            };
            if hits {
                if let Some(slot) = selected.get_mut(index) {
                    *slot = true;
                }
                matched = true;
            }
        }
        if !matched {
            return Err(RegisterFilterError(raw.to_owned()));
        }
    }

    let filtered: Vec<_> = registers
        .registers
        .iter()
        .zip(selected)
        .filter(|&(_, keep)| keep)
        .map(|(value, _)| value.clone())
        .collect();
    Ok(format_register_list(
        &filtered,
        registers.target.byte_order,
        renderer,
    ))
}

fn is_fpu_register(name: &str) -> bool {
    name.starts_with("st")
        || name.starts_with("mm")
        || matches!(
            name,
            "fcw" | "fsw" | "ftw" | "fop" | "frip" | "frdp" | "mxcsr"
        )
}

fn is_opmask_register(name: &str) -> bool {
    matches!(name, "k0" | "k1" | "k2" | "k3" | "k4" | "k5" | "k6" | "k7")
}

fn is_general_purpose_register(name: &str) -> bool {
    !is_fpu_register(name)
        && !name.starts_with("xmm")
        && !name.starts_with("ymm")
        && !name.starts_with("zmm")
        && !is_opmask_register(name)
}

fn format_register_list(
    values: &[microscope_engine::RegisterValue],
    byte_order: ByteOrder,
    renderer: Renderer<'_>,
) -> String {
    let name_width = values
        .iter()
        .map(|value| value.register.name.len())
        .max()
        .unwrap_or(0);

    values
        .iter()
        .map(|value| {
            format!(
                "{} {}",
                renderer.paint(
                    Role::Name,
                    format_args!("{:<name_width$}", value.register.name)
                ),
                value.bytes.as_ref().map_or_else(
                    || renderer.paint(Role::Muted, "<not saved>").to_string(),
                    |bytes| renderer
                        .paint(Role::Value, register_bytes(bytes, byte_order))
                        .to_string()
                )
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn memory_read(read: &MemoryRead, renderer: Renderer<'_>) -> String {
    let address_width = usize::from(read.target.pointer_width.bytes()) * 2;
    let mut lines = Vec::new();

    for (line_index, bytes) in read.bytes.chunks(HEX_DUMP_BYTES_PER_LINE).enumerate() {
        let address = read.address.get() + (line_index * HEX_DUMP_BYTES_PER_LINE) as u64;
        let mut hexadecimal = String::new();

        for index in 0..HEX_DUMP_BYTES_PER_LINE {
            if index == HEX_DUMP_BYTES_PER_LINE / 2 {
                hexadecimal.push(' ');
            }

            match bytes.get(index) {
                Some(byte) => _ = write!(hexadecimal, "{byte:02x} "),
                None => _ = hexadecimal.write_str("   "),
            }
        }

        let ascii = (0..HEX_DUMP_BYTES_PER_LINE)
            .map(|index| match bytes.get(index) {
                Some(byte @ 0x20..=0x7e) => char::from(*byte),
                Some(_) => '.',
                None => ' ',
            })
            .collect::<String>();

        lines.push(format!(
            "{}: {} |{}|",
            renderer.paint(Role::Metadata, format!("0x{address:0address_width$x}")),
            renderer.paint(Role::Value, hexadecimal),
            renderer.paint(Role::Value, ascii)
        ));
    }

    if let MemoryReadCompletion::Incomplete {
        next_address,
        reason,
    } = read.completion
    {
        lines.push(
            renderer
                .paint(
                    Role::Warning,
                    format!(
                        "<incomplete: {reason} at 0x{:0address_width$x}; read {} of {} bytes>",
                        next_address.get(),
                        read.bytes.len(),
                        read.requested
                    ),
                )
                .to_string(),
        );
    }

    bound_output(&lines.join("\n"))
}

pub fn source_context(
    context: &SourceContext,
    breakpoints: &BTreeMap<LineNumber, bool>,
    located: bool,
    text: &dyn Fn(&SourceLine) -> String,
    renderer: Renderer<'_>,
) -> String {
    let line_width = context
        .lines
        .last()
        .map_or(1, |line| line.number.to_string().len());
    let margin = context
        .lines
        .iter()
        .any(|line| breakpoints.contains_key(&line.number));

    let mut lines = Vec::with_capacity(context.lines.len() + 1);

    if located {
        lines.push(format!(
            "{}:{}",
            renderer.paint(Role::Metadata, renderer.path(&context.path)),
            renderer.paint(Role::Current, context.line)
        ));
    }

    for line in context.lines.iter() {
        let current = line.number == context.line;
        let (marker, role) = if current {
            (
                renderer.paint(Role::Current, "=>").to_string(),
                Role::Current,
            )
        } else {
            ("  ".to_owned(), Role::Metadata)
        };

        let breakpoint = match breakpoints.get(&line.number) {
            Some(enabled) => enabled_mark(*enabled, renderer),
            None if margin => " ".to_owned(),
            None => String::new(),
        };

        lines.push(format!(
            "{breakpoint}{marker} {} | {}",
            renderer.paint(role, format_args!("{:>line_width$}", line.number)),
            text(line)
        ));
    }

    lines.join("\n")
}

pub struct ModuleRow {
    pub path: Arc<PathBuf>,

    pub load_bias: Option<microscope_engine::LoadBias>,
    pub image: Option<Arc<microscope_engine::ModuleImage>>,
}

pub fn modules(modules: &[ModuleRow], renderer: Renderer<'_>) -> String {
    let mut lines = Vec::with_capacity(modules.len());

    for module in modules {
        let range = match (&module.image, module.load_bias) {
            (Some(image), Some(bias)) => {
                let range = image.address_range();
                format!(
                    "{:#x}-{:#x}",
                    bias.wrapping_load(range.start),
                    bias.wrapping_load(range.end)
                )
            }
            (_, None) => "not loaded".to_owned(),
            (None, Some(_)) => "?".to_owned(),
        };

        let described = match &module.image {
            Some(image) if image.functions().len() != 0 => "debug",
            Some(image) if image.symbols().next().is_some() => "symbols",
            _ => "none",
        };

        lines.push(format!(
            "{}  {described:<7}  {}",
            renderer.paint(Role::Metadata, format!("{range:<29}")),
            renderer.path(&module.path)
        ));

        match module
            .image
            .as_ref()
            .and_then(|image| image.separate_debug_file())
        {
            Some(microscope_engine::DebugFile::Used(path)) => lines.push(format!(
                "  {} {}",
                renderer.paint(Role::Muted, "debug information from"),
                renderer.path(path)
            )),
            Some(microscope_engine::DebugFile::Unusable { path, reason }) => lines.push(format!(
                "  {} {}: {reason}",
                renderer.paint(Role::Warning, "cannot use the debug file"),
                renderer.path(path)
            )),
            None => {}
        }

        if let Some(problem) = module
            .image
            .as_deref()
            .and_then(crate::present::debug_information::dwarf_problem)
        {
            lines.push(format!("  {}", renderer.paint(Role::Warning, problem)));
        }
    }

    lines.join("\n")
}

pub fn core_dump(core: &CoreDumpInfo, renderer: Renderer<'_>) -> String {
    let mut lines = vec![
        format!(
            "{} {}",
            renderer.paint(Role::Metadata, "core:"),
            core.path.display()
        ),
        format!(
            "{} {} (process {}): {}",
            renderer.paint(Role::Metadata, "process:"),
            renderer.paint(Role::Name, &core.process_name),
            core.process_id,
            core.arguments
        ),
        format!(
            "{} {}",
            renderer.paint(Role::Metadata, "signal:"),
            core.exception
                .as_ref()
                .map_or("none recorded", |exception| exception.description.as_ref())
        ),
    ];

    for core_module in core.modules.iter() {
        let state = match &core_module.state {
            CoreModuleState::Loaded { module, identity } => {
                let identity = match identity {
                    ModuleIdentity::BuildId => "verified by build-id".to_owned(),
                    ModuleIdentity::SavedContent { compared_bytes } => {
                        format!("verified by {compared_bytes} saved bytes")
                    }
                    ModuleIdentity::Mismatched { detail } => renderer
                        .paint(Role::Warning, format!("mismatched: {detail}"))
                        .to_string(),
                    ModuleIdentity::Unverified => {
                        renderer.paint(Role::Warning, "unverified").to_string()
                    }
                    ModuleIdentity::DumpedMemory => "read from the dump".to_owned(),
                };

                let file = if module.path == core_module.recorded_path {
                    String::new()
                } else {
                    format!(" from {}", module.path.display())
                };

                format!("module {}{file} {identity}", module.module.id)
            }
            CoreModuleState::Missing => {
                let build_id = core_module
                    .build_id
                    .as_deref()
                    .map(|build_id| format!(" (build-id {})", build_id_text(build_id)))
                    .unwrap_or_default();
                renderer
                    .paint(Role::Warning, format!("missing{build_id}"))
                    .to_string()
            }
        };

        lines.push(format!(
            "  {} {} {state}",
            renderer.paint(Role::Metadata, core_module.start),
            core_module.recorded_path.display()
        ));
    }

    lines.join("\n")
}

pub fn step_targets(targets: &[microscope_engine::StepTarget], renderer: Renderer<'_>) -> String {
    if targets.is_empty() {
        return "no calls on this line".to_owned();
    }

    let mut text = "calls on this line:".to_owned();

    for target in targets {
        let callee = target.callee.as_deref().map_or_else(
            || {
                if target.target.is_some() {
                    "(unnamed)".to_owned()
                } else {
                    "(indirect)".to_owned()
                }
            },
            |callee| renderer.paint(Role::Name, callee).to_string(),
        );
        let _ = write!(
            text,
            "\n  {}  {callee}",
            renderer.paint(Role::Metadata, format!("{:#018x}", target.call.get()))
        );
    }

    text
}

pub fn address_description(description: &AddressDescription, renderer: Renderer<'_>) -> String {
    let Some(module) = &description.module else {
        return format!(
            "no loaded module contains {}",
            renderer.paint(Role::Metadata, description.address)
        );
    };

    let place = module.image.section.as_ref().map_or_else(
        || {
            format!(
                "of {}",
                renderer.paint(Role::Metadata, module.path.display())
            )
        },
        |section| {
            format!(
                "in section {} of {}",
                renderer.paint(Role::Metadata, &section.name),
                renderer.paint(Role::Metadata, module.path.display())
            )
        },
    );

    module.image.symbol.as_ref().map_or_else(
        || {
            format!(
                "no symbol contains {} {place}",
                renderer.paint(Role::Metadata, description.address)
            )
        },
        |symbol| {
            format!(
                "{} {place}",
                renderer.paint(Role::Name, code_name(None, Some(symbol)))
            )
        },
    )
}

pub fn disassembly_modules(disassembly: &Disassembly) -> BTreeSet<ModuleId> {
    let blocks = match &disassembly.view {
        DisassemblyView::Function { blocks, .. } => blocks,
        DisassemblyView::Window { block, .. } => std::slice::from_ref(block),
    };

    blocks
        .iter()
        .flat_map(|block| block.instructions.iter())
        .filter_map(|instruction| instruction.location.module.as_ref())
        .map(|module| module.module)
        .collect()
}

pub fn disassembly(
    disassembly: &Disassembly,
    program_counter: Option<VirtualAddress>,
    modules: &LoadedModuleSnapshot,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    show_bytes: bool,
    renderer: Renderer<'_>,
) -> String {
    let mut lines = Vec::new();

    match &disassembly.view {
        DisassemblyView::Function { function, blocks } => {
            let origin = match function.origin {
                FunctionOrigin::DebugInfo { .. } => "",
                FunctionOrigin::Symbol {
                    provenance: SymbolExtentProvenance::Declared,
                    ..
                } => " (symbol)",
                FunctionOrigin::Symbol { .. } => " (unsized symbol)",
            };

            let module = module_name(modules, function.module)
                .map(|name| format!(" in {}", renderer.paint(Role::Metadata, name)))
                .unwrap_or_default();
            lines.push(format!(
                "function {}{origin}{module}:",
                renderer.paint(
                    Role::Name,
                    function
                        .demangled_name()
                        .unwrap_or_else(|| function.name.to_string())
                )
            ));

            for (index, block) in blocks.iter().enumerate() {
                if blocks.len() > 1 {
                    lines.push(format!(
                        "range {} of {}: {}..{}",
                        index + 1,
                        blocks.len(),
                        renderer.paint(Role::Metadata, block.range.start),
                        renderer.paint(Role::Metadata, block.range.end)
                    ));
                }

                disassembly_block(
                    &mut lines,
                    block,
                    program_counter,
                    modules,
                    images,
                    show_bytes,
                    renderer,
                );
            }
        }

        DisassemblyView::Window {
            address,
            boundary,
            leading,
            block,
        } => {
            if let Some(note) = target_boundary_note(*address, *boundary) {
                lines.push(renderer.paint(Role::Warning, note).to_string());
            }

            if let Some(shortfall) = leading {
                lines.push(
                    renderer
                        .paint(Role::Muted, context_shortfall_note(*shortfall))
                        .to_string(),
                );
            }

            disassembly_block(
                &mut lines,
                block,
                program_counter,
                modules,
                images,
                show_bytes,
                renderer,
            );
        }
    }

    lines.join("\n")
}

const ALIGNED_INSTRUCTION_BYTES: usize = 8;

fn disassembly_block(
    lines: &mut Vec<String>,
    block: &DisassemblyBlock,
    program_counter: Option<VirtualAddress>,
    modules: &LoadedModuleSnapshot,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    show_bytes: bool,
    renderer: Renderer<'_>,
) {
    let place = |instruction: &DisassembledInstruction| {
        crate::present::disassembly::instruction_symbol(instruction).map_or_else(
            || ":".to_owned(),
            |symbol| format!(" <{}>:", code_name(None, Some(symbol))),
        )
    };

    let place_width = block
        .instructions
        .iter()
        .map(|instruction| place(instruction).len())
        .max()
        .unwrap_or_default();

    let bytes_width = bytes_column_width(block);

    let mut source = None;

    for instruction in block.instructions.iter() {
        let module = instruction.location.module.as_ref();
        let current_source = instruction.source.as_ref().and_then(|location| {
            let file = images.get(&module?.module)?.source_file(location.file)?;
            Some(renderer.location(&file.path, location.line))
        });

        if current_source.is_some() && current_source != source {
            lines.push(
                renderer
                    .paint(
                        Role::Metadata,
                        current_source.as_deref().unwrap_or_default(),
                    )
                    .to_string(),
            );
        }

        source = current_source;

        let marker = if Some(instruction.address) == program_counter {
            renderer.paint(Role::Current, "=>").to_string()
        } else {
            "  ".to_owned()
        };

        let bytes = crate::present::disassembly::instruction_bytes_padded(
            &instruction.bytes,
            show_bytes.then_some(bytes_width),
        );

        let text = crate::present::disassembly::instruction_content_text(
            &instruction.content,
            Some(instruction.address) == program_counter,
            module.map(|module| module.module),
            modules,
            renderer,
            "(truncated by unreadable memory)",
        );

        lines.push(format!(
            "{marker} {}{}{bytes} {text}",
            renderer.paint(
                Role::Metadata,
                format_args!("{:#018x}", instruction.address)
            ),
            renderer.paint(Role::Name, format!("{:<place_width$}", place(instruction))),
        ));

        for conflict in block
            .conflicts
            .iter()
            .filter(|conflict| conflict.instruction == instruction.address)
        {
            lines.push(
                renderer
                    .paint(Role::Warning, conflict_note(conflict))
                    .to_string(),
            );
        }
    }

    match block.completion {
        BlockCompletion::Complete => {}
        BlockCompletion::Unreadable { address, reason } => lines.push(
            renderer
                .paint(Role::Warning, format!("{reason} at {address}"))
                .to_string(),
        ),
        BlockCompletion::Limited { next } => lines.push(
            renderer
                .paint(
                    Role::Muted,
                    format!(
                        "stopped at the instruction limit; continue with `disassemble {next} <instruction-count>`"
                    ),
                )
                .to_string(),
        ),
    }
}

fn bytes_column_width(block: &DisassemblyBlock) -> usize {
    block
        .instructions
        .iter()
        .map(|instruction| instruction.bytes.len().min(ALIGNED_INSTRUCTION_BYTES) * 3)
        .max()
        .unwrap_or_default()
}

fn conflict_note(conflict: &BoundaryConflict) -> String {
    if conflict.evidence == BoundaryEvidence::RangeEnd {
        format!(
            "   this instruction extends past the end of the range at {}",
            conflict.boundary
        )
    } else {
        format!(
            "   this instruction overlaps {}, where {} proves an instruction begins; decoding resumes there",
            conflict.boundary, conflict.evidence
        )
    }
}

fn target_boundary_note(address: VirtualAddress, boundary: TargetBoundary) -> Option<String> {
    match boundary {
        TargetBoundary::Known(_) | TargetBoundary::Reached { .. } => None,
        TargetBoundary::Crossed { from, instruction } => Some(format!(
            "{address} lies inside the instruction at {instruction} when decoding from {from}; it is probably not an instruction start"
        )),
        TargetBoundary::Unverified(shortfall) => Some(format!(
            "{address} is not proven to begin an instruction: {}",
            shortfall_reason(shortfall)
        )),
    }
}

fn context_shortfall_note(shortfall: ContextShortfall) -> String {
    format!(
        "no earlier instructions are shown: {}",
        shortfall_reason(shortfall)
    )
}

fn shortfall_reason(shortfall: ContextShortfall) -> String {
    match shortfall {
        ContextShortfall::NoKnownBoundary => {
            "no known instruction start precedes it closely enough".to_owned()
        }
        ContextShortfall::Desynchronized { boundary } => {
            format!("decoding from the preceding known instruction start overlaps {boundary}")
        }
        ContextShortfall::Unreadable { address } => {
            format!("memory is unreadable at {address}")
        }
    }
}

pub fn backtrace(
    trace: &Backtrace,
    selected: u32,
    limit: Option<usize>,
    modules: Option<&LoadedModuleSnapshot>,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    raw: bool,
    renderer: Renderer<'_>,
) -> String {
    let shown = limit.unwrap_or(usize::MAX).min(trace.frames.len());
    let mut lines = Vec::with_capacity(shown + 1);

    let switches = trace
        .frames
        .windows(2)
        .any(|pair| matches!(pair, [a, b] if a.segment != b.segment));
    let mut segment = None;
    let iterators = trace.loop_iterators();
    let folded = if raw {
        Vec::new()
    } else {
        frames::folds(trace, shown, selected)
    };

    let note = |lines: &mut Vec<String>, frames: std::ops::Range<usize>| {
        for note in trace.unfollowed.iter().filter(|note| {
            usize::try_from(note.driver.get()).is_ok_and(|level| frames.contains(&level))
        }) {
            lines.push(
                renderer
                    .paint(Role::Warning, format_args!("    {}", unfollowed(note)))
                    .to_string(),
            );
        }
    };

    let mut label = |lines: &mut Vec<String>, frame: &StackFrame| {
        if switches && segment != Some(frame.segment) {
            segment = Some(frame.segment);
            lines.push(
                renderer
                    .paint(
                        Role::Metadata,
                        format_args!("    {}:", stack_label(frame.segment)),
                    )
                    .to_string(),
            );
        }
    };

    for (index, (frame, iterates)) in trace.frames.iter().take(shown).zip(iterators).enumerate() {
        if let Some(run) = folded.iter().find(|run| run.contains(&index)) {
            if run.start == index {
                label(&mut lines, frame);
                note(&mut lines, run.clone());
                #[expect(
                    clippy::indexing_slicing,
                    reason = "folds returns runs of two or more of the shown frames"
                )]
                let (first, last) = (&trace.frames[run.start], &trace.frames[run.end - 1]);
                lines.push(
                    renderer
                        .paint(
                            Role::Muted,
                            format_args!(
                                "    … #{}–#{}: {} of the runtime; `bt -r` shows them",
                                first.level,
                                last.level,
                                plural(run.len() as u64, "frame")
                            ),
                        )
                        .to_string(),
                );
            }

            continue;
        }

        label(&mut lines, frame);
        note(&mut lines, index..index + 1);
        lines.push(stack_frame(
            frame,
            iterates,
            modules,
            images,
            frame.level == selected,
            raw,
            renderer,
        ));
    }

    let more = trace.frames.len() - shown;
    if more > 0 {
        let more = plural(more as u64, "more frame");
        lines.push(
            renderer
                .paint(Role::Muted, format!("{more}; `bt` shows every one"))
                .to_string(),
        );
    } else if trace.termination != UnwindTermination::Complete {
        lines.push(format!(
            "{}: {}",
            renderer.paint(Role::Metadata, "unwind stopped"),
            trace.termination
        ));
    }

    lines.join("\n")
}

pub fn unfollowed(note: &Unfollowed) -> String {
    frames::unfollowed(note, &format!("#{}", note.driver.get()))
}

pub fn stack_frame(
    frame: &StackFrame,
    iterates: Option<u32>,
    modules: Option<&LoadedModuleSnapshot>,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    selected: bool,
    raw: bool,
    renderer: Renderer<'_>,
) -> String {
    let place = frame_source(frame, images, renderer).map_or_else(
        || {
            frame
                .module
                .zip(modules)
                .and_then(|(module, modules)| module_name(modules, module))
                .map(|module| format!(" from {}", renderer.paint(Role::Metadata, module)))
                .unwrap_or_default()
        },
        |source| format!(" at {}", renderer.paint(Role::Metadata, source)),
    );

    let iterator = iterates.map_or_else(String::new, |level| {
        format!(
            " {}",
            renderer.paint(
                Role::Metadata,
                format_args!("(the iterator of #{level}'s loop)")
            )
        )
    });

    let tail = if frame.kind == microscope_engine::FrameKind::TailCall {
        format!(" {}", renderer.paint(Role::Metadata, "[tail call]"))
    } else {
        String::new()
    };

    let address = frame
        .instruction
        .map_or_else(|| " ".repeat(18), |address| format!("{address:#018x}"));

    let what = match frame.kind {
        microscope_engine::FrameKind::Awaited { .. } => "",
        microscope_engine::FrameKind::Async { .. } => " in async",
        _ => " in",
    };

    let awaiting = frame
        .awaiting
        .as_ref()
        .map(|awaiting| format!(" — {awaiting}"))
        .unwrap_or_default();

    format!(
        "{} {}{what} {}{tail}{iterator}{place}{awaiting}",
        renderer.paint(
            if selected {
                Role::Current
            } else {
                Role::Metadata
            },
            format_args!("#{:<2}", frame.level)
        ),
        renderer.paint(Role::Metadata, address),
        renderer.paint(
            if frame
                .function
                .as_ref()
                .is_none_or(|function| function.role == CodeRole::Ordinary)
            {
                Role::Name
            } else {
                Role::Metadata
            },
            {
                let name = frame_code(frame, images);

                let rust = matches!(frame.kind, microscope_engine::FrameKind::Awaited { .. })
                    || frame.function.as_ref().is_some_and(|function| {
                        function.language == microscope_engine::SourceLanguage::Rust
                    });
                if raw || !rust {
                    name
                } else {
                    elide_arguments(&name)
                }
            }
        ),
    )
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

pub fn frame_code(frame: &StackFrame, images: &BTreeMap<ModuleId, Arc<ModuleImage>>) -> String {
    if let microscope_engine::FrameKind::Awaited { ty, .. } = frame.kind {
        let image = images.values().find(|image| image.id() == ty.image);
        return awaited(image.map(AsRef::as_ref), ty);
    }

    frames::code(frame)
}

pub fn interpreted_location(frame: &StackFrame, renderer: Renderer<'_>) -> String {
    let name = renderer.paint(Role::Name, frames::code(frame));

    frames::place(frame, None).map_or_else(
        || name.to_string(),
        |place| {
            format!(
                "{name} at {}",
                renderer.paint(Role::Metadata, place_location(frame, &place, renderer))
            )
        },
    )
}

fn place_location(
    frame: &StackFrame,
    place: &frames::FramePlace,
    renderer: Renderer<'_>,
) -> String {
    place
        .column
        .filter(|_| frame.recorded.is_some())
        .map_or_else(
            || renderer.location(&place.path, place.line),
            |column| renderer.location(&place.path, format_args!("{}:{column}", place.line)),
        )
}

pub(super) fn frame_source(
    frame: &StackFrame,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> Option<String> {
    let image = frame.module.and_then(|module| images.get(&module));
    frames::place(frame, image.map(AsRef::as_ref))
        .map(|place| place_location(frame, &place, renderer))
}

/// Where a task waits in `frame`. A macro of another crate, as `select!` is,
/// puts its own lines into the function, which says less than where that is.
pub(super) fn wait_source(
    frame: &StackFrame,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> Option<String> {
    let mut frame = frame.clone();
    if let Some(source) = &mut frame.source
        && let Some(function) = &frame.function
        && let Some(declared) = &function.declaration
        && source.file != declared.file
    {
        source.clone_from(declared);
    }

    frame_source(&frame, images, renderer)
}

pub fn globals(page: &GlobalVariablePage, renderer: Renderer<'_>) -> String {
    let mut lines = page
        .variables
        .iter()
        .map(|entry| {
            let type_name = match &entry.variable.type_info {
                microscope_engine::GlobalVariableType::Resolved(type_info) => {
                    type_info.name.as_ref()
                }
                microscope_engine::GlobalVariableType::Unsupported(_) => "<unsupported type>",
                microscope_engine::GlobalVariableType::Malformed(_) => "<malformed type>",
            };

            format!(
                "{} ({})",
                renderer.paint(Role::Name, &entry.selector),
                renderer.paint(Role::Type, type_name)
            )
        })
        .collect::<Vec<_>>();

    let end = page.offset.saturating_add(page.variables.len() as u64);
    if lines.is_empty() {
        lines.push(
            renderer
                .paint(Role::Metadata, "no matching globals")
                .to_string(),
        );
    } else if end < page.total {
        lines.push(
            renderer
                .paint(
                    Role::Warning,
                    format!(
                        "showing {}..{end} of {}; narrow the filter to see the rest",
                        page.offset, page.total
                    ),
                )
                .to_string(),
        );
    }

    lines.join("\n")
}

pub fn signal_policies(
    os: microscope_engine::TargetOs,
    policies: &[(u64, microscope_engine::SignalPolicy)],
    renderer: Renderer<'_>,
) -> String {
    let yes_no = |value: bool| if value { "yes" } else { "no" };

    std::iter::once(
        renderer
            .paint(Role::Muted, "signal    stop  print  pass")
            .to_string(),
    )
    .chain(policies.iter().map(|(code, policy)| {
        format!(
            "{}  {:<4}  {:<5}  {}",
            renderer.paint(
                Role::Name,
                format_args!(
                    "{:<8}",
                    microscope_engine::signal_name_for(os, *code)
                        .unwrap_or_else(|| code.to_string())
                )
            ),
            yes_no(policy.stop),
            yes_no(policy.print),
            yes_no(policy.pass)
        )
    }))
    .collect::<Vec<_>>()
    .join("\n")
}
