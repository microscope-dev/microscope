use std::collections::BTreeMap;

use nix::unistd::Pid;

use crate::backend::linux::BreakpointSite;
use crate::backend::linux::native::InspectionOps;
use crate::disassembly::{CodeRead, CodeSource, Engine, decoder_for};
use crate::protocol::StopId;
use crate::unwind::{RegisterFile, UnwindModule, unwind_module_for};
use crate::{
    AddressDescription, AddressRange, BoundaryEvidence, DisassembledFunction, Disassembly,
    DisassemblyQuery, DisassemblyRange, DisassemblyView, Error, FunctionOrigin, MAX_WINDOW_AFTER,
    MAX_WINDOW_BEFORE, Result, SourceLocation, VirtualAddress,
};

use super::memory::read_logical_memory;
use super::{TargetView, describe_address_in_modules};

pub fn disassemble<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    pid: Pid,
    query: DisassemblyQuery,
) -> Result<Disassembly> {
    let process = view.stopped_process(stop_id, pid)?;
    if let DisassemblyRange::Window { before, after, .. } = query.range
        && (before > MAX_WINDOW_BEFORE || after > MAX_WINDOW_AFTER || before + after == 0)
    {
        return Err(Error::InvalidDisassemblyWindow { before, after });
    }

    let target = view.main.image.target();
    let mut decoder = decoder_for(target, query.syntax)?;
    let modules = view.unwind_modules(process);
    let native = view.ptrace.registers(pid)?;
    let mut source = TargetCode {
        ptrace: view.ptrace,
        pid,
        breakpoints: process.breakpoints,
        modules: &modules,
        program_counter: native.program_counter(),
        registers: native.next_instruction_file(),
    };

    let view_result = match query.range {
        DisassemblyRange::Function(address) => {
            let (function, ranges) = function_ranges(&modules, address)?;
            let blocks = Engine::new(&mut source, decoder.as_mut()).function(&ranges)?;
            DisassemblyView::Function {
                function,
                blocks: blocks.into(),
            }
        }

        DisassemblyRange::Window {
            address,
            before,
            after,
        } => {
            let window =
                Engine::new(&mut source, decoder.as_mut()).window(address, before, after)?;
            DisassemblyView::Window {
                address,
                boundary: window.boundary,
                leading: window.shortfall,
                block: window.block,
            }
        }
    };

    Ok(Disassembly {
        revision: view.revision,
        stop_id,
        target,
        syntax: query.syntax,
        view: view_result,
    })
}

fn function_ranges(
    modules: &[UnwindModule<'_>],
    address: VirtualAddress,
) -> Result<(DisassembledFunction, Vec<AddressRange<VirtualAddress>>)> {
    let not_found = || Error::NoFunctionContainsAddress(address);
    let (module, image_address) = unwind_module_for(modules, address).ok_or_else(not_found)?;
    let image = module.image;
    let to_virtual = |range: AddressRange<crate::ImageAddress>| {
        Ok(AddressRange {
            start: module.loaded.virtual_address(range.start)?,
            end: module.loaded.virtual_address(range.end)?,
        })
    };

    let instance = image
        .locate(image_address)
        .physical_instance
        .and_then(|id| image.code_instance(id));
    if let Some(instance) = instance
        && let Some(function) = image.function(instance.function())
    {
        let mut ranges = instance
            .ranges()
            .map(to_virtual)
            .collect::<Result<Vec<_>>>()?;
        ranges.sort_by_key(|range| (range.start, range.end));

        return Ok((
            DisassembledFunction {
                module: module.loaded.id,
                name: function.name().into(),
                origin: FunctionOrigin::DebugInfo {
                    instance: instance.id(),
                },
            },
            ranges,
        ));
    }

    let symbol = image.symbolize(image_address).ok_or_else(not_found)?;
    let extent = image
        .symbol(symbol.symbol)
        .and_then(crate::image::symbols::Symbol::extent)
        .ok_or_else(|| Error::internal("a code symbol has an extent"))?;

    Ok((
        DisassembledFunction {
            module: module.loaded.id,
            name: symbol.name,
            origin: FunctionOrigin::Symbol {
                symbol: symbol.symbol,
                provenance: symbol.provenance,
            },
        },
        vec![to_virtual(extent.range)?],
    ))
}

struct TargetCode<'a, P> {
    ptrace: &'a P,
    pid: Pid,
    breakpoints: &'a BTreeMap<VirtualAddress, BreakpointSite>,
    modules: &'a [UnwindModule<'a>],
    program_counter: VirtualAddress,

    registers: RegisterFile,
}

impl<P: InspectionOps> CodeSource for TargetCode<'_, P> {
    fn read(&mut self, address: VirtualAddress, size: usize) -> Result<CodeRead> {
        let room = usize::try_from(u64::MAX - address.get()).unwrap_or(usize::MAX);
        let read = read_logical_memory(
            self.ptrace,
            self.pid,
            self.breakpoints,
            address,
            size.min(room),
        )?;

        let unreadable = match read.completion {
            crate::MemoryReadCompletion::Complete => {
                (size > room).then_some(crate::MemoryReadUnavailableReason::Inaccessible)
            }
            crate::MemoryReadCompletion::Incomplete { reason, .. } => Some(reason),
        };

        Ok(CodeRead {
            bytes: read.bytes,
            unreadable,
        })
    }

    fn instruction_starts(
        &self,
        range: AddressRange<VirtualAddress>,
    ) -> BTreeMap<VirtualAddress, BoundaryEvidence> {
        let mut starts = BTreeMap::new();
        let mut insert = |address: VirtualAddress, evidence: BoundaryEvidence| {
            starts
                .entry(address)
                .and_modify(|current: &mut BoundaryEvidence| *current = (*current).min(evidence))
                .or_insert(evidence);
        };

        if range.contains(self.program_counter) {
            insert(self.program_counter, BoundaryEvidence::ProgramCounter);
        }

        for module in self.modules {
            let bias = module.loaded.load_bias;
            let image_range = AddressRange {
                start: bias
                    .unload(range.start)
                    .unwrap_or(crate::ImageAddress::new(0)),
                end: bias
                    .unload(range.end)
                    .unwrap_or(crate::ImageAddress::new(0)),
            };

            for (address, evidence) in module.image.instruction_starts(image_range) {
                if let Ok(address) = module.loaded.virtual_address(address)
                    && range.contains(address)
                {
                    insert(address, evidence);
                }
            }
        }

        starts
    }

    fn describe(&self, address: VirtualAddress) -> AddressDescription {
        describe_address_in_modules(self.modules, address)
    }

    fn source_location(&self, address: VirtualAddress) -> Option<SourceLocation> {
        let (module, image_address) = unwind_module_for(self.modules, address)?;
        module.image.source_location(image_address)
    }

    fn registers(&self, address: VirtualAddress) -> Option<&RegisterFile> {
        (address == self.program_counter).then_some(&self.registers)
    }
}
