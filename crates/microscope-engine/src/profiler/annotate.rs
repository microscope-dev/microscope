use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use object::{Object as _, ObjectSection as _, ObjectSymbol as _, SymbolKind};

use super::{Granularity, KeyKind, Profile, Query};
use crate::capture::records::{FrameKind, NONE};
use crate::disassembly::{
    AssemblySyntax, BlockCompletion, BoundaryEvidence, CodeRead, CodeSource, ControlFlow, Engine,
    InstructionContent, InstructionDecoder, InstructionReferenceKind, InstructionToken,
    decoder_for,
};
use crate::target::perf_types::SamplingPrecision;
use crate::{
    AddressDescription, AddressRange, ImageAddress, MAX_FUNCTION_INSTRUCTIONS,
    MemoryReadUnavailableReason, SourceLocation, TargetDescription, VirtualAddress,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCost {
    pub file: Option<String>,
    pub line: u32,
    pub own: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCosts {
    pub weight: u64,
    pub lines: Vec<LineCost>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeLine {
    pub function: String,
    pub file: Option<String>,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionCost {
    pub address: u64,

    pub tokens: Vec<InstructionToken>,

    pub target: Option<String>,
    pub own: u64,
    pub total: u64,

    pub lines: Vec<CodeLine>,
}

impl InstructionCost {
    #[must_use]
    pub fn text(&self) -> String {
        self.tokens.iter().map(|token| &*token.text).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeBlock {
    pub symbol: String,
    pub start_address: u64,
    pub code_hash: [u8; 16],
    pub instructions: Vec<InstructionCost>,

    pub stopped: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disassembly {
    pub weight: u64,
    pub module: String,
    pub blocks: Vec<CodeBlock>,

    pub unplaced: Vec<(u64, u64, u64)>,

    pub unlined: Option<String>,

    pub inlined_into: Option<String>,

    pub weights: InstructionWeights,
}

/// What a function's own weight is divided among its instructions by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InstructionWeights {
    /// The instructions its samples name.
    #[default]
    Sampled,

    /// How long each instruction AMD IBS tagged took to complete.
    Stalls,

    /// Where the thread was interrupted, as a precise event tagged none of them.
    Interrupted,

    /// The instruction before the one a timer interrupted.
    Previous,
}

impl Disassembly {
    #[must_use]
    pub fn line_costs(&self) -> Vec<LineCost> {
        let mut costs: BTreeMap<(&str, u32), (u64, u64)> = BTreeMap::new();
        let instructions = self.blocks.iter().flat_map(|block| &block.instructions);

        for instruction in instructions {
            let mut owned: Vec<&str> = Vec::new();
            let mut counted: Vec<(&str, u32)> = Vec::new();

            for line in &instruction.lines {
                let Some(file) = line.file.as_deref().filter(|_| line.line > 0) else {
                    continue;
                };

                let cost = costs.entry((file, line.line)).or_default();
                if !owned.contains(&file) {
                    owned.push(file);
                    cost.0 += instruction.own;
                }

                if !counted.contains(&(file, line.line)) {
                    counted.push((file, line.line));
                    cost.1 += instruction.total;
                }
            }
        }

        costs
            .into_iter()
            .map(|((file, line), (own, total))| LineCost {
                file: Some(file.to_owned()),
                line,
                own,
                total,
            })
            .collect()
    }
}

fn selection(query: &Query) -> Query {
    Query {
        transforms: Vec::new(),
        ..query.clone()
    }
}

impl Profile {
    #[must_use]
    pub fn line_costs(&self, query: &Query, name: &str) -> LineCosts {
        let keys = self.keys(Granularity::Line);
        let capture = &self.capture;
        let costs = keys.functions(&selection(query));
        let mut lines: Vec<LineCost> = costs
            .rows
            .into_iter()
            .filter_map(|cost| match keys.kind(cost.key) {
                KeyKind::Line {
                    function,
                    file,
                    line,
                } if super::function_name(capture, function) == name => Some(LineCost {
                    file: (file != NONE).then(|| capture.string(file).to_owned()),
                    line,
                    own: cost.own,
                    total: cost.total,
                }),
                _ => None,
            })
            .collect();

        lines.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));

        LineCosts {
            weight: costs.weight,
            lines,
        }
    }

    pub fn disassemble(&self, query: &Query, name: &str) -> Result<Disassembly, String> {
        self.disassemble_with_syntax(query, name, AssemblySyntax::Intel)
    }

    pub fn disassemble_with_syntax(
        &self,
        query: &Query,
        name: &str,
        syntax: AssemblySyntax,
    ) -> Result<Disassembly, String> {
        self.disassemble_weighted(query, name, syntax, false)
    }

    /// `stalls` divides the function's weight by the stalls IBS measured, if it did,
    /// rather than by the samples that tagged each instruction.
    pub fn disassemble_weighted(
        &self,
        query: &Query,
        name: &str,
        syntax: AssemblySyntax,
        stalls: bool,
    ) -> Result<Disassembly, String> {
        self.disassemble_with_binaries(query, name, syntax, stalls, &[])
    }

    /// Like [`Self::disassemble_weighted`], searching `binaries` (files or
    /// directories) by content digest or build ID when recorded binaries have
    /// been relocated, and falling back to embedded portable code for
    /// `--self-contained` captures.
    pub fn disassemble_with_binaries(
        &self,
        query: &Query,
        name: &str,
        syntax: AssemblySyntax,
        stalls: bool,
        binaries: &[std::path::PathBuf],
    ) -> Result<Disassembly, String> {
        let keys = self.keys(Granularity::Address);
        let capture = &self.capture;
        let base_query = selection(query);
        let costs = keys.functions(&base_query);
        let function_name = |function: u32| super::function_name(capture, function);

        // Resolve exact, qualified (`name [mod, file:line]`), `file:line`, and
        // `::`-suffix names against sampled functions only, ranked by descending cost.
        let resolved_functions = self.resolve_disassembly_functions(query, name)?;
        let (shown, inlined_into) =
            self.select_shown_functions(&keys, &costs.rows, &resolved_functions);

        let sampled = self.collect_module_weights(&keys, &costs.rows, &shown);
        let (module, mut addresses) = sampled
            .into_iter()
            .max_by_key(|(_, addresses)| addresses.values().map(|(_, total)| total).sum::<u64>())
            .ok_or_else(|| self.no_code(name))?;
        if module == NONE {
            return Err(format!("{name}'s samples ran code outside every module"));
        }

        let weights =
            self.apply_instruction_weights(query, &keys, &shown, module, &mut addresses, stalls);

        let (mut code, unlined) =
            self.decode_module_object(name, module, addresses, syntax, weights, binaries)?;
        code.weight = costs.weight;
        code.inlined_into = inlined_into;
        code.unlined = unlined;
        if code.inlined_into.is_some() {
            let target_names: BTreeSet<&str> = resolved_functions
                .iter()
                .map(|&id| function_name(id))
                .collect();
            filter_and_sort_inlined_blocks(&mut code.blocks, &target_names);
        }
        Ok(code)
    }

    fn physical_function(&self, frame: u32) -> Option<u32> {
        self.capture
            .frame_lines(frame)
            .last()
            .map(|line| line.function)
    }

    fn select_shown_functions(
        &self,
        keys: &super::Keys<'_>,
        rows: &[crate::analysis::Cost],
        resolved_functions: &BTreeSet<u32>,
    ) -> (Vec<u32>, Option<String>) {
        let capture = &self.capture;
        let frames = rows.iter().filter_map(|cost| match keys.kind(cost.key) {
            KeyKind::Address { frame } => Some(frame),
            _ => None,
        });
        let mut shown: Vec<u32> = Vec::new();
        if !frames.clone().any(|frame| {
            self.physical_function(frame)
                .is_some_and(|id| resolved_functions.contains(&id))
        }) {
            for frame in frames {
                let lines = capture.frame_lines(frame);
                let inlined = lines.function.split_last().is_some_and(|(_, inner)| {
                    inner.iter().any(|id| resolved_functions.contains(id))
                });
                if let Some(outer) = self
                    .physical_function(frame)
                    .filter(|outer| inlined && !shown.contains(outer))
                {
                    shown.push(outer);
                }
            }
            shown.sort_unstable();
        }
        let mut shown_names: Vec<&str> = shown
            .iter()
            .map(|&id| super::function_name(capture, id))
            .collect();
        shown_names.sort_unstable();
        shown_names.dedup();
        let inlined_into = (!shown_names.is_empty()).then(|| shown_names.join(", "));
        if shown.is_empty() {
            shown.extend(resolved_functions.iter().copied());
        }
        (shown, inlined_into)
    }

    fn collect_module_weights(
        &self,
        keys: &super::Keys<'_>,
        rows: &[crate::analysis::Cost],
        shown: &[u32],
    ) -> BTreeMap<u32, BTreeMap<u64, (u64, u64)>> {
        let mut sampled: BTreeMap<u32, BTreeMap<u64, (u64, u64)>> = BTreeMap::new();
        for cost in rows {
            let KeyKind::Address { frame } = keys.kind(cost.key) else {
                continue;
            };
            if !self
                .physical_function(frame)
                .is_some_and(|outer| shown.contains(&outer))
            {
                continue;
            }
            let Some(frame) = self.capture.frames.get(frame as usize) else {
                continue;
            };
            let weights = sampled
                .entry(frame.module)
                .or_default()
                .entry(frame.address)
                .or_default();
            weights.0 += cost.own;
            weights.1 += cost.total;
        }
        sampled
    }

    fn apply_instruction_weights(
        &self,
        query: &Query,
        keys: &super::Keys<'_>,
        shown: &[u32],
        module: u32,
        addresses: &mut BTreeMap<u64, (u64, u64)>,
        stalls: bool,
    ) -> InstructionWeights {
        let mut apply = |event: u32| {
            let costs = keys.functions(&Query {
                event: Some(event),
                ..selection(query)
            });
            let by_address: BTreeMap<u64, u64> = self
                .collect_module_weights(keys, &costs.rows, shown)
                .remove(&module)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(addr, (own, _))| (own > 0).then_some((addr, own)))
                .collect();
            divide_own_weights(addresses, &by_address)
        };
        let events = self.instruction_events(query);
        if self.by_timer(query) {
            InstructionWeights::Previous
        } else if (stalls || events.stalls == query.event) && events.stalls.is_some_and(&mut apply)
        {
            InstructionWeights::Stalls
        } else if events.tagged.is_none_or(&mut apply) {
            InstructionWeights::Sampled
        } else {
            InstructionWeights::Interrupted
        }
    }

    fn decode_module_object(
        &self,
        name: &str,
        module: u32,
        addresses: BTreeMap<u64, (u64, u64)>,
        syntax: AssemblySyntax,
        weights: InstructionWeights,
        binaries: &[std::path::PathBuf],
    ) -> Result<(Disassembly, Option<String>), String> {
        let record = self.capture.modules.get(module as usize).ok_or_else(|| {
            format!("{name}'s samples name module {module}, which the profile lacks")
        })?;
        let path = self.capture.string(record.path).to_owned();
        let build_id = (record.build_id != NONE).then(|| self.capture.string(record.build_id));
        if record.digest == [0; 16] {
            if let Some(decoded) = crate::backend::with_system_cached_object(&path, |file| {
                decode(file, path.clone(), addresses.clone(), syntax, weights)
            }) {
                return Ok((
                    decoded?,
                    Some(format!(
                        "{path} is in the system shared library cache without DWARF line info"
                    )),
                ));
            }
            return Err(format!(
                "the recording could not read {path}, so its code is unknown"
            ));
        }

        if binaries.is_empty()
            && let Some(embedded) = super::portable::decode_portable_module(
                self,
                &path,
                record.digest,
                addresses.clone(),
                syntax,
                weights,
            )
        {
            return embedded;
        }

        let (resolved_path, opened, len, digest) =
            super::portable::resolve_module_binary(&path, build_id, record.digest, name, binaries)?;

        let mut decoded = {
            let cache = crate::debug_info::elf_file::read_cache(&opened, len);
            let file = crate::debug_info::macho::parse_native_read_ref(&cache)
                .map_err(|error| format!("{resolved_path} cannot be parsed: {error}"))?;
            decode(&file, resolved_path.clone(), addresses, syntax, weights)?
        };
        let unlined = place_lines_file(&resolved_path, &opened, len, digest, &mut decoded).err();
        Ok((decoded, unlined))
    }

    /// Whether a software timer took the samples.
    fn by_timer(&self, query: &Query) -> bool {
        let precision = match query.event {
            None | Some(0) => self.setting("precision"),
            Some(event) => self.setting(&format!("precision {event}")),
        };
        query.source == super::Source::Samples
            && precision == Some(SamplingPrecision::SoftwareClock.as_setting())
    }

    fn instruction_events(&self, query: &Query) -> InstructionEvents {
        if query.source != super::Source::Samples {
            return InstructionEvents::default();
        }
        let recorded = self.recorded_events();
        let named = |name: &str| recorded.iter().find(|event| event.name == name);
        let index = query.event.unwrap_or(0);
        let tagged = recorded
            .iter()
            .find(|event| event.index == index)
            .and_then(|event| named(&format!("{}{}", super::TAGGED_EVENT, event.name)))
            .map(|event| event.index);

        // They are of the first event, or are what was asked for.
        let stalls = named(super::IBS_STALLS_EVENT)
            .map(|event| event.index)
            .filter(|stalls| index == 0 || index == *stalls);
        InstructionEvents { tagged, stalls }
    }

    fn resolve_disassembly_functions(
        &self,
        query: &Query,
        name: &str,
    ) -> Result<std::collections::BTreeSet<u32>, String> {
        let fn_keys = self.keys(Granularity::Function);
        let fn_costs = fn_keys.functions(&selection(query));
        let sampled_keys = fn_keys.resolve_named(name, Some(&fn_costs), true, 20)?;
        Ok(fn_keys.functions_of(&sampled_keys))
    }

    fn no_code(&self, name: &str) -> String {
        let capture = &self.capture;
        let mut interpreted = false;
        let mut unmapped = false;

        for (index, frame) in capture.frames.iter().enumerate() {
            let Ok(index) = u32::try_from(index) else {
                break;
            };
            let named = capture.frame_lines(index).last().map_or_else(
                || format!("{:#x}", frame.address) == name,
                |line| super::function_name(capture, line.function) == name,
            );
            if !named {
                continue;
            }

            interpreted |= frame.kind == FrameKind::Interpreted as u8;
            unmapped |= frame.kind == FrameKind::Native as u8 && frame.module == NONE;
        }

        if interpreted {
            format!(
                "{name} is Python or JavaScript, which its runtime interprets or compiles as it runs, so no file holds its instructions; its samples by line are under Source"
            )
        } else if unmapped {
            format!(
                "{name} ran in memory no file holds, as code a JIT compiles does, so the recording kept none of its instructions"
            )
        } else {
            format!("no selected sample ran {name}'s code")
        }
    }
}

/// The events that hold one event's tagged instructions.
#[derive(Default)]
struct InstructionEvents {
    tagged: Option<u32>,
    stalls: Option<u32>,
}

/// Redistributes per-address self (`own`) weights according to `by_address`
/// while preserving the exact total self weight of the disassembled function
/// (via largest-remainder apportionment) and keeping callee (`total - own`)
/// weights intact.
fn divide_own_weights(
    addresses: &mut BTreeMap<u64, (u64, u64)>,
    by_address: &BTreeMap<u64, u64>,
) -> bool {
    let primary_own_sum: u64 = addresses
        .values()
        .fold(0u64, |acc, &(own, _)| acc.saturating_add(own));
    let sum: u128 = by_address.values().map(|&w| u128::from(w)).sum();
    if primary_own_sum == 0 || sum == 0 {
        return false;
    }

    let primary_sum = u128::from(primary_own_sum);
    let mut scaled: BTreeMap<u64, u64> = BTreeMap::new();
    let mut remainders: Vec<(u128, u64)> = Vec::with_capacity(by_address.len());
    let mut allocated: u64 = 0;

    for (&addr, &weight) in by_address {
        let num = u128::from(weight).saturating_mul(primary_sum);
        let floor = u64::try_from(num / sum).unwrap_or(u64::MAX);
        let rem = num % sum;
        scaled.insert(addr, floor);
        remainders.push((rem, addr));
        allocated = allocated.saturating_add(floor);
    }

    let mut leftover = primary_own_sum.saturating_sub(allocated);
    if leftover > 0 {
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for &(_, addr) in &remainders {
            if leftover == 0 {
                break;
            }
            if let Some(entry) = scaled.get_mut(&addr) {
                *entry = entry.saturating_add(1);
                leftover -= 1;
            }
        }
    }

    for (&addr, &new_own) in &scaled {
        let entry = addresses.entry(addr).or_default();
        let callees = entry.1.saturating_sub(entry.0);
        entry.0 = new_own;
        entry.1 = new_own.saturating_add(callees);
    }
    for (&addr, entry) in addresses.iter_mut() {
        if !scaled.contains_key(&addr) {
            let callees = entry.1.saturating_sub(entry.0);
            entry.0 = 0;
            entry.1 = callees;
        }
    }
    true
}

pub(super) struct TextSymbolSpan<'a> {
    pub(super) start: u64,
    pub(super) size: u64,
    pub(super) section_index: object::SectionIndex,
    pub(super) name: &'a str,
}

pub(super) fn collect_text_symbol_spans<'data, R: object::ReadRef<'data>>(
    file: &object::File<'data, R>,
) -> Vec<TextSymbolSpan<'data>> {
    let is_macho = file.format() == object::BinaryFormat::MachO;
    let mut raw: Vec<(object::SectionIndex, u64, u64, &'data str)> = file
        .symbols()
        .chain(file.dynamic_symbols())
        .filter(|sym| sym.is_definition() && sym.kind() == SymbolKind::Text)
        .filter_map(|sym| {
            let sec_idx = sym.section_index()?;
            let sec = file.section_by_index(sec_idx).ok()?;
            let sec_start = sec.address();
            let sec_end = sec_start.saturating_add(sec.size());
            let addr = sym.address();
            // Mach-O linker header symbols (e.g. `__mh_execute_header`) have
            // `n_sect = 1` (`__TEXT,__text`) with an address before the section
            // starts; reject any symbol outside its section's `[start, end)`.
            if addr < sec_start || addr >= sec_end {
                return None;
            }
            let mut name = sym.name().ok().filter(|n| !n.is_empty())?;
            if is_macho {
                name = name.strip_prefix('_').unwrap_or(name);
            }
            let clamped_size = sym.size().min(sec_end.saturating_sub(addr));
            Some((sec_idx, addr, clamped_size, name))
        })
        .collect();
    raw.sort_by_key(|&(sec_idx, addr, size, _)| (sec_idx.0, addr, std::cmp::Reverse(size)));

    let mut out = Vec::with_capacity(raw.len());
    for (idx, &(sec_idx, start, explicit_size, name)) in raw.iter().enumerate() {
        let size = if explicit_size > 0 {
            explicit_size
        } else {
            let Ok(sec) = file.section_by_index(sec_idx) else {
                continue;
            };
            let sec_end = sec.address().saturating_add(sec.size());
            let next_addr = raw
                .get(idx + 1..)
                .unwrap_or_default()
                .iter()
                .take_while(|&&(s, _, _, _)| s == sec_idx)
                .map(|&(_, a, _, _)| a)
                .find(|&a| a > start)
                .unwrap_or(sec_end)
                .min(sec_end);
            next_addr.saturating_sub(start)
        };
        if size > 0 {
            out.push(TextSymbolSpan {
                start,
                size,
                section_index: sec_idx,
                name,
            });
        }
    }
    out
}

pub(super) fn read_symbol_code<'data, R: object::ReadRef<'data>>(
    file: &object::File<'data, R>,
    span: &TextSymbolSpan<'_>,
) -> Option<Vec<u8>> {
    let section = file.section_by_index(span.section_index).ok()?;
    section
        .data_range(span.start, span.size)
        .ok()
        .flatten()
        .map(<[u8]>::to_vec)
}

pub(super) fn target_for_object<'data, R: object::ReadRef<'data>>(
    file: &object::File<'data, R>,
) -> TargetDescription {
    let os = match file.format() {
        object::BinaryFormat::MachO => crate::TargetOs::Macos,
        _ => crate::TargetOs::Linux,
    };
    match file.architecture() {
        object::Architecture::Aarch64 => TargetDescription {
            architecture: crate::Architecture::Aarch64,
            os,
            byte_order: if file.is_little_endian() {
                crate::ByteOrder::Little
            } else {
                crate::ByteOrder::Big
            },
            pointer_width: crate::PointerWidth::Bits64,
        },
        _ => TargetDescription {
            os,
            ..TargetDescription::X86_64
        },
    }
}

/// Moves each instruction's own weight to the one before it, as a timer interrupts once the
/// instruction the processor waited for is done, and so names the next one.
///
/// The weight stays where another instruction may have led there: after a call or a jump, and
/// at a jump's target. It also stays on a `rep` instruction, which is interrupted midway.
pub(super) fn move_weight_back(
    instructions: &mut [InstructionCost],
    flows: &[ControlFlow],
    targets: &BTreeSet<u64>,
) {
    for (index, flow) in flows.iter().enumerate() {
        let Some([previous, here]) = instructions.get_mut(index..index + 2) else {
            break;
        };
        let leads_here = matches!(flow, ControlFlow::Sequential | ControlFlow::ConditionalJump);
        let repeats = here
            .tokens
            .first()
            .is_some_and(|token| token.text.starts_with("rep"));
        if !leads_here || repeats || targets.contains(&here.address) {
            continue;
        }

        let own = std::mem::take(&mut here.own);
        here.total -= own;
        previous.own += own;
        previous.total += own;
    }
}

struct SliceCodeSource<'a> {
    start: u64,
    code: &'a [u8],
}

impl CodeSource for SliceCodeSource<'_> {
    fn read(&mut self, address: VirtualAddress, size: usize) -> crate::Result<CodeRead> {
        let Some(offset) = address
            .get()
            .checked_sub(self.start)
            .and_then(|off| usize::try_from(off).ok())
        else {
            return Ok(CodeRead {
                bytes: Vec::new(),
                unreadable: Some(MemoryReadUnavailableReason::Inaccessible),
            });
        };
        let available = self.code.get(offset..).unwrap_or_default();
        let take = available.len().min(size);
        let bytes = available.get(..take).unwrap_or_default().to_vec();
        let unreadable = (bytes.len() < size).then_some(MemoryReadUnavailableReason::Inaccessible);
        Ok(CodeRead { bytes, unreadable })
    }

    fn instruction_starts(
        &self,
        _range: AddressRange<VirtualAddress>,
    ) -> BTreeMap<VirtualAddress, BoundaryEvidence> {
        BTreeMap::new()
    }

    fn describe(&self, address: VirtualAddress) -> AddressDescription {
        AddressDescription {
            address,
            module: None,
        }
    }

    fn source_location(&self, _address: VirtualAddress) -> Option<SourceLocation> {
        None
    }

    fn registers(&self, _address: VirtualAddress) -> Option<&crate::unwind::RegisterFile> {
        None
    }
}

pub(super) fn decode_symbol_block(
    span: &TextSymbolSpan<'_>,
    code: &[u8],
    decoder: &mut dyn InstructionDecoder,
    block_idx: usize,
    addresses: &mut BTreeMap<u64, (u64, u64)>,
    pending_targets: &mut Vec<(usize, usize, u64)>,
) -> Result<(CodeBlock, Vec<ControlFlow>), String> {
    let start = span.start;
    let end = start + code.len() as u64;
    let mut source = SliceCodeSource { start, code };
    let range = AddressRange {
        start: VirtualAddress::new(start),
        end: VirtualAddress::new(end),
    };
    let disasm_blocks = Engine::new(&mut source, decoder)
        .function(&[range])
        .map_err(|error| error.to_string())?;

    let mut block = CodeBlock {
        symbol: crate::demangle::qualified_name(span.name).unwrap_or_else(|| span.name.to_owned()),
        start_address: start,
        code_hash: twox_hash::XxHash3_128::oneshot(code).to_le_bytes(),
        instructions: Vec::new(),
        stopped: None,
    };
    let mut block_flows = Vec::new();

    if let Some(disasm_block) = disasm_blocks.into_iter().next() {
        for instr in disasm_block.instructions.iter() {
            let address = instr.address.get();
            let InstructionContent::Decoded(op) = &instr.content else {
                block.stopped = Some(format!("the bytes at {address:#x} are no instruction"));
                break;
            };
            let length = instr.bytes.len() as u64;
            let held: Vec<u64> = addresses
                .range(address..address + length)
                .map(|(at, _)| *at)
                .collect();
            let (own, total) = held.iter().fold((0, 0), |(own, total), at| {
                let (more_own, more_total) = addresses.remove(at).unwrap_or_default();
                (own + more_own, total + more_total)
            });

            if let Some(reference) = op
                .references
                .iter()
                .find(|reference| reference.kind == InstructionReferenceKind::BranchTarget)
            {
                pending_targets.push((
                    block_idx,
                    block.instructions.len(),
                    reference.address.get(),
                ));
            }

            block.instructions.push(InstructionCost {
                lines: Vec::new(),
                address,
                tokens: op.tokens.to_vec(),
                target: None,
                own,
                total,
            });
            block_flows.push(op.flow);
        }

        if block.stopped.is_none()
            && matches!(disasm_block.completion, BlockCompletion::Limited { .. })
        {
            block.stopped = Some(format!(
                "{MAX_FUNCTION_INSTRUCTIONS} instructions are shown"
            ));
        }
    }

    Ok((block, block_flows))
}

pub(super) fn resolve_branch_targets_pub(
    all_spans: &[TextSymbolSpan<'_>],
    blocks: &mut [CodeBlock],
    pending_targets: Vec<(usize, usize, u64)>,
) {
    resolve_branch_targets(all_spans, blocks, pending_targets);
}

fn resolve_branch_targets(
    all_spans: &[TextSymbolSpan<'_>],
    blocks: &mut [CodeBlock],
    pending_targets: Vec<(usize, usize, u64)>,
) {
    if pending_targets.is_empty() {
        return;
    }
    let mut target_addrs: Vec<u64> = pending_targets.iter().map(|&(_, _, addr)| addr).collect();
    target_addrs.sort_unstable();
    target_addrs.dedup();
    // Best covering symbol per target address: highest start, largest size.
    let mut best: Vec<Option<(u64, u64, &str)>> = vec![None; target_addrs.len()];
    for span in all_spans {
        let start = span.start;
        let Some(end) = start.checked_add(span.size) else {
            continue;
        };
        let lo = target_addrs.partition_point(|&addr| addr < start);
        let hi = target_addrs.partition_point(|&addr| addr < end);
        if lo >= hi {
            continue;
        }
        for slot in best.get_mut(lo..hi).into_iter().flatten() {
            let replace = match slot {
                None => true,
                Some((prev_start, prev_size, _)) => {
                    start > *prev_start || (start == *prev_start && span.size > *prev_size)
                }
            };
            if replace {
                *slot = Some((start, span.size, span.name));
            }
        }
    }
    let resolved: Vec<Option<String>> = target_addrs
        .iter()
        .zip(best)
        .map(|(&addr, found)| {
            let (sym_start, _, raw_name) = found?;
            let offset = addr - sym_start;
            let name =
                crate::demangle::qualified_name(raw_name).unwrap_or_else(|| raw_name.to_owned());
            Some(if offset == 0 {
                name
            } else {
                format!("{name}+{offset:#x}")
            })
        })
        .collect();
    for (block_idx, instr_idx, target_addr) in pending_targets {
        if let Ok(pos) = target_addrs.binary_search(&target_addr)
            && let Some(block) = blocks.get_mut(block_idx)
            && let Some(instr) = block.instructions.get_mut(instr_idx)
        {
            instr.target = resolved.get(pos).cloned().flatten();
        }
    }
}

fn decode<'data, R: object::ReadRef<'data>>(
    file: &object::File<'data, R>,
    module: String,
    mut addresses: BTreeMap<u64, (u64, u64)>,
    syntax: AssemblySyntax,
    weights: InstructionWeights,
) -> Result<Disassembly, String> {
    let weights = match weights {
        // Only measured on x86-64.
        InstructionWeights::Previous if file.architecture() != object::Architecture::X86_64 => {
            InstructionWeights::Sampled
        }
        weights => weights,
    };
    let all_spans = collect_text_symbol_spans(file);
    let mut matched_symbols: Vec<&TextSymbolSpan<'data>> = all_spans
        .iter()
        .filter(|span| {
            span.start
                .checked_add(span.size)
                .is_some_and(|end| addresses.range(span.start..end).next().is_some())
        })
        .collect();
    matched_symbols.sort_by_key(|span| (span.start, std::cmp::Reverse(span.size)));
    matched_symbols.dedup_by_key(|span| span.start);

    let mut decoder =
        decoder_for(target_for_object(file), syntax).map_err(|error| error.to_string())?;
    let mut blocks = Vec::new();
    let mut flows = Vec::new();
    let mut pending_targets: Vec<(usize, usize, u64)> = Vec::new();

    for span in &matched_symbols {
        let (start, end) = (span.start, span.start + span.size);
        if addresses.range(start..end).next().is_none() {
            continue;
        }
        let code = read_symbol_code(file, span)
            .ok_or_else(|| format!("{module} has no code for {}", span.name))?;
        let block_idx = blocks.len();
        let (block, block_flows) = decode_symbol_block(
            span,
            &code,
            decoder.as_mut(),
            block_idx,
            &mut addresses,
            &mut pending_targets,
        )?;
        blocks.push(block);
        flows.push(block_flows);
    }

    if weights == InstructionWeights::Previous {
        let targets = pending_targets.iter().map(|&(.., target)| target).collect();
        for (block, flows) in blocks.iter_mut().zip(&flows) {
            move_weight_back(&mut block.instructions, flows, &targets);
        }
    }

    resolve_branch_targets(&all_spans, &mut blocks, pending_targets);
    blocks.sort_by_key(block_sort_key);

    Ok(Disassembly {
        weight: 0,
        module,
        blocks,
        unplaced: addresses
            .into_iter()
            .map(|(address, (own, total))| (address, own, total))
            .collect(),
        unlined: None,
        inlined_into: None,
        weights,
    })
}

fn block_weights(block: &CodeBlock) -> (u64, u64) {
    block
        .instructions
        .iter()
        .fold((0u64, 0u64), |(own, total), instr| {
            (
                own.saturating_add(instr.own),
                total.saturating_add(instr.total),
            )
        })
}

fn block_sort_key(block: &CodeBlock) -> (std::cmp::Reverse<u64>, std::cmp::Reverse<u64>, u64) {
    let (own, total) = block_weights(block);
    (
        std::cmp::Reverse(total),
        std::cmp::Reverse(own),
        block.start_address,
    )
}

fn block_matches_target(
    block: &CodeBlock,
    target_names: &std::collections::BTreeSet<&str>,
) -> bool {
    block.instructions.iter().any(|instr| {
        instr
            .lines
            .iter()
            .any(|line| target_names.contains(line.function.as_str()))
    })
}

/// Drops host blocks that contain no instructions attributed to `target_names`
/// whenever at least one decoded host does match (keeping all blocks only as a
/// fallback when debug line info is unavailable), then sorts by target weight.
fn filter_and_sort_inlined_blocks(
    blocks: &mut Vec<CodeBlock>,
    target_names: &std::collections::BTreeSet<&str>,
) {
    if blocks
        .iter()
        .any(|block| block_matches_target(block, target_names))
    {
        blocks.retain(|block| block_matches_target(block, target_names));
    }
    sort_inlined_blocks(blocks, target_names);
}

/// Re-sorts blocks for an inlined target symbol by the weight of instructions
/// attributed to `target_names`, rather than the outer physical caller's weight.
fn sort_inlined_blocks(blocks: &mut [CodeBlock], target_names: &std::collections::BTreeSet<&str>) {
    blocks.sort_by_key(|block| {
        let mut matched = false;
        let mut target_total = 0u64;
        let mut target_own = 0u64;
        let mut outer_total = 0u64;
        let mut outer_own = 0u64;

        for instr in &block.instructions {
            outer_total = outer_total.saturating_add(instr.total);
            outer_own = outer_own.saturating_add(instr.own);
            if instr
                .lines
                .iter()
                .any(|line| target_names.contains(line.function.as_str()))
            {
                matched = true;
                target_total = target_total.saturating_add(instr.total);
                target_own = target_own.saturating_add(instr.own);
            }
        }

        let (primary_total, primary_own) = if matched {
            (target_total, target_own)
        } else {
            (outer_total, outer_own)
        };
        (
            std::cmp::Reverse(matched),
            std::cmp::Reverse(primary_total),
            std::cmp::Reverse(primary_own),
            std::cmp::Reverse(outer_total),
            block.start_address,
        )
    });
}

pub(super) fn place_lines_file(
    path: &str,
    file: &std::fs::File,
    len: u64,
    digest: [u8; 16],
    code: &mut Disassembly,
) -> Result<(), String> {
    let pcs: Vec<ImageAddress> = code
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .map(|instruction| ImageAddress::new(instruction.address))
        .collect();
    let symbolized = crate::debug_info::symbolize_module_file(
        Path::new(path),
        file,
        len,
        digest,
        &pcs,
        None,
        &crate::runtime_extensions::default_debug_file_search(),
    )
    .map_err(|error| format!("{path}'s debug information cannot be read: {error}"))?;

    let mut placed = false;
    for instruction in code
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.instructions)
    {
        instruction.lines = symbolized
            .lines
            .get(&ImageAddress::new(instruction.address))
            .map(|lines| {
                lines
                    .iter()
                    .map(|line| CodeLine {
                        function: line.function().to_owned(),
                        file: line.file().map(str::to_owned),
                        line: line.line(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        placed |= instruction.lines.iter().any(|line| line.line > 0);
    }

    if placed {
        Ok(())
    } else {
        Err(format!(
            "{path}'s debug information has no source lines for this code"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(function: &str, file: Option<&str>, line: u32) -> CodeLine {
        CodeLine {
            function: function.to_owned(),
            file: file.map(str::to_owned),
            line,
        }
    }

    fn instruction(own: u64, total: u64, lines: Vec<CodeLine>) -> InstructionCost {
        InstructionCost {
            address: 0,
            tokens: Vec::new(),
            target: None,
            own,
            total,
            lines,
        }
    }

    #[test]
    fn lazy_symbolization_matches_full_image_symbolization_on_fixture() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../build/test-programs/profile-stacks-gcc-o0"
        );
        let bytes = std::fs::read(path).expect("the fixture");
        let search = crate::runtime_extensions::default_debug_file_search();
        let full = crate::debug_info::load_module_bytes(
            Path::new(path),
            &bytes,
            crate::ModuleImageId::new(0),
            &search,
        )
        .expect("full debug info");
        let mut pcs = Vec::new();
        for symbol in full.image.symbols() {
            if let Some(extent) = symbol.extent() {
                pcs.push(extent.range.start);
                if extent.range.end.get() > extent.range.start.get() + 4 {
                    pcs.push(ImageAddress::new(extent.range.start.get() + 4));
                }
            }
        }
        pcs.sort_unstable();
        pcs.dedup();
        pcs.truncate(64);
        assert!(!pcs.is_empty());

        let lazy =
            crate::debug_info::symbolize_module_bytes(Path::new(path), &bytes, &pcs, None, &search)
                .expect("lazy symbolize");

        for &pc in &pcs {
            let expected = super::super::record::symbolize(&full.image, pc);
            let actual = lazy.lines.get(&pc).expect("pc symbolized");
            let norm = |lines: &[super::super::record::OwnedLine]| -> Vec<_> {
                lines
                    .iter()
                    .map(|l| {
                        (
                            l.function().to_owned(),
                            l.file().map(str::to_owned),
                            l.line(),
                            l.column(),
                            l.declared().map(|(f, n)| (f.to_owned(), n)),
                            crate::capture::records::role_number(l.role()),
                        )
                    })
                    .collect()
            };
            assert_eq!(norm(actual), norm(&expected), "mismatch at {pc:?}");
        }
    }

    fn cost(file: &str, line: u32, own: u64, total: u64) -> LineCost {
        LineCost {
            file: Some(file.to_owned()),
            line,
            own,
            total,
        }
    }

    #[test]
    fn instructions_weigh_their_innermost_line_in_each_file_and_every_line_they_pass() {
        let code = Disassembly {
            weight: 100,
            module: "app".to_owned(),
            blocks: vec![CodeBlock {
                symbol: "scan".to_owned(),
                start_address: 1,
                code_hash: [0; 16],
                instructions: vec![
                    instruction(
                        5,
                        5,
                        vec![line("step", Some("f.c"), 8), line("scan", Some("f.c"), 14)],
                    ),
                    instruction(
                        2,
                        2,
                        vec![line("get", Some("h.h"), 3), line("scan", Some("f.c"), 14)],
                    ),
                    instruction(0, 7, vec![line("scan", Some("f.c"), 15)]),
                    instruction(
                        1,
                        1,
                        vec![line("walk", Some("f.c"), 20), line("walk", Some("f.c"), 20)],
                    ),
                    instruction(4, 4, vec![line("scan", Some("f.c"), 0)]),
                    instruction(3, 3, vec![line("scan", None, 9)]),
                ],
                stopped: None,
            }],
            unplaced: Vec::new(),
            unlined: None,
            inlined_into: None,
            weights: InstructionWeights::Sampled,
        };

        assert_eq!(
            code.line_costs(),
            vec![
                cost("f.c", 8, 5, 5),
                cost("f.c", 14, 2, 7),
                cost("f.c", 15, 0, 7),
                cost("f.c", 20, 1, 1),
                cost("h.h", 3, 2, 2),
            ]
        );
    }

    #[test]
    fn a_timers_weight_moves_back_only_to_an_instruction_that_led_there() {
        use ControlFlow::{Call, ConditionalJump, Return, Sequential};

        // The text, the weight sampled there, the weight of its callees, the own weight shown.
        let code = [
            ("mov", Sequential, 1, 0, 1 + 2),
            ("call", Call, 2, 100, 0),
            ("add", Sequential, 4, 0, 4),
            ("rep stosb", Sequential, 8, 0, 8 + 16),
            ("cmp", Sequential, 16, 0, 32),
            ("jne", ConditionalJump, 32, 0, 64),
            ("inc", Sequential, 64, 0, 0),
            ("ret", Return, 128, 0, 128),
        ];
        let target = code.len() as u64 - 1;

        let flows = code.map(|(_, flow, ..)| flow);
        let mut instructions: Vec<InstructionCost> = (0..)
            .zip(code)
            .map(|(address, (text, _, own, callees, _))| InstructionCost {
                address,
                tokens: vec![InstructionToken {
                    kind: crate::disassembly::InstructionTokenKind::Mnemonic,
                    text: text.into(),
                }],
                target: None,
                own,
                total: own + callees,
                lines: Vec::new(),
            })
            .collect();
        super::move_weight_back(&mut instructions, &flows, &[target].into());

        for (instruction, (text, _, _, callees, own)) in instructions.iter().zip(code) {
            let shown = (instruction.own, instruction.total);
            assert_eq!(shown, (own, own + callees), "{text}");
        }
    }

    #[test]
    fn stall_weighting_preserves_total_own_cycles_and_callee_weights() {
        // Simulate AMD IBS on a cache-miss load + 4 nops + call instruction:
        // Primary dispatch counts are spread across mov (200) and nops (800),
        // while call has 100 own + 5000 callee cycles.
        let mut addresses = BTreeMap::from([
            (0x1000, (200, 200)),  // mov (stalling load)
            (0x1004, (400, 400)),  // nop 1
            (0x1005, (400, 400)),  // nop 2
            (0x1006, (100, 5100)), // call (100 self + 5000 callees)
        ]);
        // IBS tag-to-complete stalls concentrate 99.9% on mov, 0 on nops, tiny on call.
        let stalls = BTreeMap::from([(0x1000, 999_000), (0x1006, 1_000)]);

        assert!(divide_own_weights(&mut addresses, &stalls));
        let sum_own: u64 = addresses.values().map(|&(own, _)| own).sum();
        assert_eq!(sum_own, 1100, "function self cycles must be conserved");
        assert_eq!(addresses[&0x1000], (1099, 1099));
        assert_eq!(addresses[&0x1004], (0, 0));
        assert_eq!(addresses[&0x1005], (0, 0));
        assert_eq!(
            addresses[&0x1006],
            (1, 5001),
            "callee cycles must remain intact"
        );

        // Empty stalls leaves primary weights untouched.
        let mut unchanged = BTreeMap::from([(0x2000, (50, 50))]);
        assert!(!divide_own_weights(&mut unchanged, &BTreeMap::new()));
        assert_eq!(unchanged[&0x2000], (50, 50));
    }

    #[test]
    fn decode_orders_blocks_hottest_first_instead_of_by_address() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../build/test-programs/profile-stacks-gcc-o0"
        );
        let (opened, len) =
            crate::debug_info::elf_file::open_checked(Path::new(path)).expect("open fixture");
        let cache = crate::debug_info::elf_file::read_cache(&opened, len);
        let file = crate::debug_info::macho::parse_native_read_ref(&cache).expect("parse fixture");

        let mut text_syms: Vec<(u64, String)> = collect_text_symbol_spans(&file)
            .into_iter()
            .map(|span| (span.start, span.name.to_owned()))
            .collect();
        text_syms.sort_by_key(|(addr, _)| *addr);
        text_syms.dedup_by_key(|(addr, _)| *addr);
        assert!(text_syms.len() >= 3, "need at least 3 text symbols");

        let (low_addr, low_name) = &text_syms[0];
        let (mid_addr, mid_name) = &text_syms[1];
        let (high_addr, high_name) = &text_syms[2];

        // Assign highest weight to highest address and lowest weight to lowest address.
        let addresses = BTreeMap::from([
            (*low_addr, (10, 10)),
            (*mid_addr, (50, 100)),
            (*high_addr, (200, 500)),
        ]);
        let decoded = decode(
            &file,
            path.to_owned(),
            addresses,
            AssemblySyntax::default(),
            InstructionWeights::Sampled,
        )
        .expect("decode blocks");

        let ordered_names: Vec<&str> = decoded.blocks.iter().map(|b| b.symbol.as_str()).collect();
        let norm =
            |raw: &str| crate::demangle::qualified_name(raw).unwrap_or_else(|| raw.to_owned());
        assert_eq!(
            ordered_names,
            vec![norm(high_name), norm(mid_name), norm(low_name)],
            "blocks must be sorted by descending weight, not ascending address"
        );
    }

    #[test]
    fn sort_inlined_blocks_ranks_by_target_symbol_weight_not_outer_caller() {
        let mut blocks = vec![
            // Outer caller is huge (900), but inlined `put_slot` inside it is tiny (20).
            CodeBlock {
                symbol: "create_transfer".to_owned(),
                start_address: 0x1000,
                code_hash: [0; 16],
                instructions: vec![
                    instruction(880, 880, vec![line("create_transfer", Some("sm.zig"), 10)]),
                    instruction(20, 20, vec![line("put_slot", Some("tm.zig"), 793)]),
                ],
                stopped: None,
            },
            // Outer caller is smaller overall (600), but inlined `put_slot` is dominant (550).
            CodeBlock {
                symbol: "account_event".to_owned(),
                start_address: 0x2000,
                code_hash: [0; 16],
                instructions: vec![
                    instruction(50, 50, vec![line("account_event", Some("sm.zig"), 200)]),
                    instruction(550, 550, vec![line("put_slot", Some("tm.zig"), 793)]),
                ],
                stopped: None,
            },
        ];

        let targets = std::collections::BTreeSet::from(["put_slot"]);
        sort_inlined_blocks(&mut blocks, &targets);

        let ordered: Vec<&str> = blocks.iter().map(|b| b.symbol.as_str()).collect();
        assert_eq!(ordered, vec!["account_event", "create_transfer"]);
    }

    #[test]
    fn filter_and_sort_inlined_blocks_drops_unrelated_homonymous_hosts() {
        let make_blocks = || {
            vec![
                // Unrelated generic instantiation sharing short name `ensure_next`
                // with huge outer weight but zero instructions of `beats`.
                CodeBlock {
                    symbol: "ensure_next<u64>".to_owned(),
                    start_address: 0x1000,
                    code_hash: [0; 16],
                    instructions: vec![instruction(
                        10_000,
                        10_000,
                        vec![line("ensure_next", Some("tm.zig"), 366)],
                    )],
                    stopped: None,
                },
                // Real host where `beats` is inlined, smaller outer weight.
                CodeBlock {
                    symbol: "ensure_next<u128>".to_owned(),
                    start_address: 0x2000,
                    code_hash: [0; 16],
                    instructions: vec![
                        instruction(200, 200, vec![line("ensure_next", Some("tm.zig"), 366)]),
                        instruction(300, 300, vec![line("beats", Some("merge.zig"), 187)]),
                    ],
                    stopped: None,
                },
            ]
        };

        let targets = std::collections::BTreeSet::from(["beats"]);

        // `sort_inlined_blocks` alone must still rank matched blocks ahead of unmatched ones.
        let mut sorted_only = make_blocks();
        sort_inlined_blocks(&mut sorted_only, &targets);
        let sorted_names: Vec<&str> = sorted_only.iter().map(|b| b.symbol.as_str()).collect();
        assert_eq!(sorted_names, vec!["ensure_next<u128>", "ensure_next<u64>"]);

        // `filter_and_sort_inlined_blocks` excludes unmatched hosts once at least one matches.
        let mut filtered = make_blocks();
        filter_and_sort_inlined_blocks(&mut filtered, &targets);
        let filtered_names: Vec<&str> = filtered.iter().map(|b| b.symbol.as_str()).collect();
        assert_eq!(filtered_names, vec!["ensure_next<u128>"]);

        // When no block has line info matching the target, keep blocks as fallback.
        let mut unlined = vec![CodeBlock {
            symbol: "ensure_next<u64>".to_owned(),
            start_address: 0x1000,
            code_hash: [0; 16],
            instructions: vec![instruction(10_000, 10_000, Vec::new())],
            stopped: None,
        }];
        filter_and_sort_inlined_blocks(&mut unlined, &targets);
        assert_eq!(unlined.len(), 1);
    }
}
