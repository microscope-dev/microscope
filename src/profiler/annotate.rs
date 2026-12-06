use std::collections::BTreeMap;
use std::path::Path;

use object::{Object as _, ObjectSection as _, ObjectSymbol as _, SymbolKind};

use super::{Granularity, KeyKind, Profile, Query};
use crate::capture::records::{FrameKind, NONE};
use crate::debug_info::DebugFileSearch;
use crate::disassembly::{
    AssemblySyntax, InstructionReferenceKind, InstructionToken, RawDecode, decoder_for,
};
use crate::{ImageAddress, MAX_FUNCTION_INSTRUCTIONS, TargetDescription};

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

    /// True when per-instruction self weights were redistributed using AMD IBS
    /// tag-to-complete stall latency (`ibs-stalls`) scaled to the function's
    /// true cycle count.
    pub stall_weighted: bool,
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
        self.disassemble_with_stalls(query, name, syntax, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "resolves functions, aggregates primary and optional IBS stall weights, decodes instructions, and places source lines"
    )]
    pub fn disassemble_with_stalls(
        &self,
        query: &Query,
        name: &str,
        syntax: AssemblySyntax,
        stall_event: Option<u32>,
    ) -> Result<Disassembly, String> {
        let keys = self.keys(Granularity::Address);
        let capture = &self.capture;

        let costs = keys.functions(&selection(query));
        let function_name = |function: u32| super::function_name(capture, function);
        let frames: Vec<(u32, u64, u64)> = costs
            .rows
            .iter()
            .filter_map(|cost| match keys.kind(cost.key) {
                KeyKind::Address { frame } => Some((frame, cost.own, cost.total)),
                _ => None,
            })
            .collect();

        // Resolve exact, qualified (`name [mod, file:line]`), `file:line`, and
        // `::`-suffix names against sampled functions only, ranked by descending cost.
        let resolved_functions = self.resolve_disassembly_functions(query, name)?;

        let mut shown: Vec<u32> = Vec::new();
        let physical_fn = |frame: u32| {
            capture
                .frame_lines(frame)
                .last()
                .map(|line| line.function.get())
        };
        if !frames.iter().any(|&(frame, ..)| {
            physical_fn(frame).is_some_and(|id| resolved_functions.contains(&id))
        }) {
            for &(frame, ..) in &frames {
                let lines = capture.frame_lines(frame);
                let inlined = lines.split_last().is_some_and(|(_, inner)| {
                    inner
                        .iter()
                        .any(|line| resolved_functions.contains(&line.function.get()))
                });
                if let Some(outer) =
                    physical_fn(frame).filter(|outer| inlined && !shown.contains(outer))
                {
                    shown.push(outer);
                }
            }
            shown.sort_unstable();
        }
        let mut shown_names: Vec<&str> = shown.iter().map(|&id| function_name(id)).collect();
        shown_names.sort_unstable();
        shown_names.dedup();
        let inlined_into = (!shown_names.is_empty()).then(|| shown_names.join(", "));
        if shown.is_empty() {
            shown.extend(resolved_functions.iter().copied());
        }

        let mut sampled: BTreeMap<u32, BTreeMap<u64, (u64, u64)>> = BTreeMap::new();
        for (frame, own, total) in frames {
            if !physical_fn(frame).is_some_and(|outer| shown.contains(&outer)) {
                continue;
            }

            let Some(frame) = capture.frames.get(frame as usize) else {
                continue;
            };
            let weights = sampled
                .entry(frame.module.get())
                .or_default()
                .entry(frame.address.get())
                .or_default();
            weights.0 += own;
            weights.1 += total;
        }

        let (module, mut addresses) = sampled
            .into_iter()
            .max_by_key(|(_, addresses)| addresses.values().map(|(_, total)| total).sum::<u64>())
            .ok_or_else(|| self.no_code(name))?;
        if module == NONE {
            return Err(format!("{name}'s samples ran code outside every module"));
        }

        let stall_weighted = stall_event.is_some_and(|stall_idx| {
            let stall_query = Query {
                event: Some(stall_idx),
                ..selection(query)
            };
            let stall_costs = keys.functions(&stall_query);
            let mut stall_by_addr: BTreeMap<u64, u64> = BTreeMap::new();
            for cost in stall_costs.rows {
                let KeyKind::Address { frame } = keys.kind(cost.key) else {
                    continue;
                };
                if !physical_fn(frame).is_some_and(|outer| shown.contains(&outer)) {
                    continue;
                }
                let Some(frame) = capture.frames.get(frame as usize) else {
                    continue;
                };
                if frame.module.get() != module {
                    continue;
                }
                if cost.own > 0 {
                    *stall_by_addr.entry(frame.address.get()).or_default() += cost.own;
                }
            }
            apply_stall_weights(&mut addresses, &stall_by_addr)
        });

        let record = capture.modules.get(module as usize).ok_or_else(|| {
            format!("{name}'s samples name module {module}, which the profile lacks")
        })?;
        let path = capture.string(record.path.get()).to_owned();
        if record.digest == [0; 16] {
            return Err(format!(
                "the recording could not read {path}, so its code is unknown"
            ));
        }

        let bytes =
            std::fs::read(&path).map_err(|error| format!("{path} cannot be read: {error}"))?;
        if twox_hash::XxHash3_128::oneshot(&bytes).to_le_bytes() != record.digest {
            return Err(format!("{path} has changed since it was recorded"));
        }

        let file = object::File::parse(bytes.as_slice())
            .map_err(|error| format!("{path} cannot be parsed: {error}"))?;
        let mut code = decode(&file, path.clone(), addresses, syntax)?;
        code.weight = costs.weight;
        code.inlined_into = inlined_into;
        code.stall_weighted = stall_weighted;
        code.unlined = place_lines(&path, &bytes, &mut code).err();
        Ok(code)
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
                || format!("{:#x}", frame.address.get()) == name,
                |line| super::function_name(capture, line.function.get()) == name,
            );
            if !named {
                continue;
            }

            interpreted |= frame.kind == FrameKind::Interpreted as u8;
            unmapped |= frame.kind == FrameKind::Native as u8 && frame.module.get() == NONE;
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

/// Redistributes per-address self (`own`) weights according to `stall_by_addr`
/// while preserving the exact total self weight of the disassembled function
/// (via largest-remainder apportionment) and keeping callee (`total - own`)
/// weights intact.
fn apply_stall_weights(
    addresses: &mut BTreeMap<u64, (u64, u64)>,
    stall_by_addr: &BTreeMap<u64, u64>,
) -> bool {
    let primary_own_sum: u64 = addresses
        .values()
        .fold(0u64, |acc, &(own, _)| acc.saturating_add(own));
    let stall_sum: u128 = stall_by_addr.values().map(|&w| u128::from(w)).sum();
    if primary_own_sum == 0 || stall_sum == 0 {
        return false;
    }

    let primary_sum = u128::from(primary_own_sum);
    let mut scaled: BTreeMap<u64, u64> = BTreeMap::new();
    let mut remainders: Vec<(u128, u64)> = Vec::with_capacity(stall_by_addr.len());
    let mut allocated: u64 = 0;

    for (&addr, &stall) in stall_by_addr {
        let num = u128::from(stall).saturating_mul(primary_sum);
        let floor = u64::try_from(num / stall_sum).unwrap_or(u64::MAX);
        let rem = num % stall_sum;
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

fn target_for_object(file: &object::File<'_>) -> TargetDescription {
    match file.architecture() {
        object::Architecture::Aarch64 => TargetDescription {
            architecture: crate::Architecture::Aarch64,
            byte_order: if file.is_little_endian() {
                crate::ByteOrder::Little
            } else {
                crate::ByteOrder::Big
            },
            pointer_width: crate::PointerWidth::Bits64,
        },
        _ => TargetDescription::X86_64,
    }
}

fn decode(
    file: &object::File<'_>,
    module: String,
    mut addresses: BTreeMap<u64, (u64, u64)>,
    syntax: AssemblySyntax,
) -> Result<Disassembly, String> {
    let mut symbols: Vec<object::Symbol<'_, '_>> = file
        .symbols()
        .chain(file.dynamic_symbols())
        .filter(|symbol| symbol.kind() == SymbolKind::Text && symbol.size() > 0)
        .collect();
    symbols.sort_by_key(|symbol| (symbol.address(), std::cmp::Reverse(symbol.size())));
    symbols.dedup_by_key(|symbol| symbol.address());
    let named = |address: u64| {
        let index = symbols.partition_point(|symbol| symbol.address() <= address);
        let symbol = symbols.get(..index)?.last()?;
        let offset = address - symbol.address();
        (offset < symbol.size()).then_some(())?;
        let name = symbol.name().ok()?;
        let name = crate::demangle::qualified_name(name).unwrap_or_else(|| name.to_owned());
        Some(if offset == 0 {
            name
        } else {
            format!("{name}+{offset:#x}")
        })
    };

    let mut decoder =
        decoder_for(target_for_object(file), syntax).map_err(|error| error.to_string())?;
    let mut blocks = Vec::new();

    for symbol in &symbols {
        let (start, end) = (symbol.address(), symbol.address() + symbol.size());
        if addresses.range(start..end).next().is_none() {
            continue;
        }

        let code = symbol
            .section_index()
            .and_then(|index| file.section_by_index(index).ok())
            .and_then(|section| section.data_range(start, symbol.size()).ok().flatten())
            .ok_or_else(|| format!("{module} has no code for {}", symbol.name().unwrap_or("?")))?;
        let name = symbol.name().unwrap_or("?");
        let mut block = CodeBlock {
            symbol: crate::demangle::qualified_name(name).unwrap_or_else(|| name.to_owned()),
            start_address: start,
            code_hash: twox_hash::XxHash3_128::oneshot(code).to_le_bytes(),
            instructions: Vec::new(),
            stopped: None,
        };

        let mut offset = 0;

        while offset < code.len() {
            if block.instructions.len() == MAX_FUNCTION_INSTRUCTIONS {
                block.stopped = Some(format!(
                    "{MAX_FUNCTION_INSTRUCTIONS} instructions are shown"
                ));
                break;
            }

            let address = start + offset as u64;
            let RawDecode::Instruction {
                length,
                tokens,
                references,
                ..
            } = decoder.decode(address, code.get(offset..).unwrap_or_default(), None)
            else {
                block.stopped = Some(format!("the bytes at {address:#x} are no instruction"));
                break;
            };

            let held: Vec<u64> = addresses
                .range(address..address + length as u64)
                .map(|(at, _)| *at)
                .collect();

            let (own, total) = held.iter().fold((0, 0), |(own, total), at| {
                let (more_own, more_total) = addresses.remove(at).unwrap_or_default();
                (own + more_own, total + more_total)
            });

            block.instructions.push(InstructionCost {
                lines: Vec::new(),
                address,
                tokens,
                target: references
                    .iter()
                    .find(|(kind, _)| *kind == InstructionReferenceKind::BranchTarget)
                    .and_then(|&(_, target)| named(target)),
                own,
                total,
            });
            offset += length;
        }

        blocks.push(block);
    }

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
        stall_weighted: false,
    })
}

fn place_lines(path: &str, bytes: &[u8], code: &mut Disassembly) -> Result<(), String> {
    let pcs: Vec<ImageAddress> = code
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .map(|instruction| ImageAddress::new(instruction.address))
        .collect();
    let symbolized = crate::debug_info::symbolize_module_bytes(
        Path::new(path),
        bytes,
        &pcs,
        None,
        &DebugFileSearch::default(),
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
                    .map(|line| {
                        let line = line.input();
                        CodeLine {
                            function: line.function.to_owned(),
                            file: line.file.map(str::to_owned),
                            line: line.line,
                        }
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
            "/build/test-programs/profile-stacks-gcc-o0"
        );
        let bytes = std::fs::read(path).expect("the fixture");
        let search = DebugFileSearch::default();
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
                        let i = l.input();
                        (
                            i.function.to_owned(),
                            i.file.map(str::to_owned),
                            i.line,
                            i.column,
                            i.declared.map(|(f, n)| (f.to_owned(), n)),
                            i.role,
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
            stall_weighted: false,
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

        assert!(apply_stall_weights(&mut addresses, &stalls));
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
        assert!(!apply_stall_weights(&mut unchanged, &BTreeMap::new()));
        assert_eq!(unchanged[&0x2000], (50, 50));
    }
}
