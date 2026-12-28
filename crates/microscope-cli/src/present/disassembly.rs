use std::fmt::Write as _;

use microscope_engine::{
    AssemblySyntax, DisassembledInstruction, DisassemblyQuery, DisassemblyRange, DisassemblyView,
    InstructionContent, LoadedModuleSnapshot, MAX_WINDOW_AFTER, MAX_WINDOW_BEFORE, ModuleId,
    StopView, SymbolLocation, VirtualAddress,
};

use super::format::instruction_text;
use super::terminal::{Renderer, Role};

#[derive(Debug)]
pub struct DisassemblyWindow {
    pub address: u64,
    pub instructions: Vec<DisassembledInstruction>,
    pub anchor: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    #[error(transparent)]
    Debugger(#[from] microscope_engine::Error),
    #[error("internal: a window query returned no window")]
    NotAWindow,
}

/// Decodes a window of at least `before` instructions before `anchor` and
/// `after` instructions starting at or after `anchor`, stitching multiple
/// engine window queries when the requested span exceeds engine limits.
pub async fn decode_window(
    view: &StopView<'_>,
    anchor: VirtualAddress,
    before: usize,
    after: usize,
    syntax: AssemblySyntax,
) -> Result<DisassemblyWindow, WindowError> {
    let query = |address: u64, before: u32, after: u32| DisassemblyQuery {
        range: DisassemblyRange::Window {
            address: VirtualAddress::new(address),
            before,
            after,
        },
        syntax,
    };

    let mut decoded = DisassemblyWindow {
        address: anchor.get(),
        instructions: Vec::new(),
        anchor: 0,
    };

    let disassembly = view
        .disassemble(query(
            anchor.get(),
            window_size(before, MAX_WINDOW_BEFORE),
            window_size(after, MAX_WINDOW_AFTER),
        ))
        .await?;
    let DisassemblyView::Window { block, .. } = disassembly.view else {
        return Err(WindowError::NotAWindow);
    };

    decoded.anchor = block
        .instructions
        .iter()
        .position(|instruction| instruction.address >= anchor)
        .unwrap_or(block.instructions.len());
    decoded.instructions = block.instructions.to_vec();

    while decoded.instructions.len() - decoded.anchor < after {
        let Some(last) = decoded.instructions.last() else {
            break;
        };

        let wanted = after - (decoded.instructions.len() - decoded.anchor);
        let more = view
            .disassemble(query(
                last.end().get(),
                0,
                window_size(wanted, MAX_WINDOW_AFTER),
            ))
            .await?;
        let DisassemblyView::Window { block, .. } = more.view else {
            return Err(WindowError::NotAWindow);
        };

        if block.instructions.is_empty() {
            break;
        }

        decoded
            .instructions
            .extend(block.instructions.iter().cloned());
    }

    while decoded.anchor < before {
        let Some(first) = decoded.instructions.first() else {
            break;
        };

        let wanted = window_size(before - decoded.anchor, MAX_WINDOW_BEFORE);
        let more = view
            .disassemble(query(first.address.get(), wanted, 0))
            .await?;
        let DisassemblyView::Window { block, .. } = more.view else {
            return Err(WindowError::NotAWindow);
        };

        let earlier = block
            .instructions
            .iter()
            .take_while(|instruction| instruction.address < first.address)
            .cloned()
            .collect::<Vec<_>>();
        if earlier.is_empty() {
            break;
        }

        decoded.anchor += earlier.len();
        decoded.instructions.splice(0..0, earlier);
    }

    Ok(decoded)
}

fn window_size(count: usize, max: u32) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX).min(max)
}

/// Formats raw instruction bytes as space-separated lowercase hex (e.g. `"48 89 e5"`).
#[must_use]
pub fn instruction_bytes(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Formats raw instruction bytes for an aligned CLI column of `width` chars, or
/// returns an empty string when byte display is disabled.
#[must_use]
pub fn instruction_bytes_padded(bytes: &[u8], width: Option<usize>) -> String {
    let Some(width) = width else {
        return String::new();
    };

    let mut text = String::with_capacity(bytes.len().saturating_mul(3));
    for byte in bytes {
        let _ = write!(text, "{byte:02x} ");
    }
    format!(" {text:<width$}")
}

/// Renders an instruction's decoded text or fallback label using `renderer`.
#[must_use]
pub fn instruction_content_text(
    content: &InstructionContent,
    at_pc: bool,
    module: Option<ModuleId>,
    modules: &LoadedModuleSnapshot,
    renderer: Renderer<'_>,
    truncated_label: &str,
) -> String {
    match content {
        InstructionContent::Decoded(decoded) => {
            instruction_text(decoded, at_pc, module, modules, renderer)
        }
        InstructionContent::Invalid => renderer.paint(Role::Warning, "(bad)").to_string(),
        InstructionContent::Truncated => renderer.paint(Role::Warning, truncated_label).to_string(),
    }
}

/// Returns the symbol associated with an instruction, if any.
#[must_use]
pub fn instruction_symbol(instruction: &DisassembledInstruction) -> Option<&SymbolLocation> {
    instruction
        .location
        .module
        .as_ref()
        .and_then(|module| module.image.symbol.as_ref())
}

/// Returns the demangled (or raw) symbol name for an instruction, if any.
#[must_use]
pub fn instruction_symbol_name(instruction: &DisassembledInstruction) -> Option<String> {
    instruction_symbol(instruction).map(|symbol| {
        symbol
            .demangled_name()
            .unwrap_or_else(|| symbol.name.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_bytes_formats_hex_pairs() {
        assert_eq!(instruction_bytes(&[]), "");
        assert_eq!(instruction_bytes(&[0x90]), "90");
        assert_eq!(instruction_bytes(&[0x48, 0x89, 0xe5]), "48 89 e5");
    }

    #[test]
    fn instruction_bytes_padded_respects_toggle_and_width() {
        assert_eq!(instruction_bytes_padded(&[0x90], None), "");
        assert_eq!(instruction_bytes_padded(&[0x90], Some(6)), " 90    ");
    }
}
