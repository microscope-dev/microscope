//! Static ELF/DWARF inspection and disassembly without a live inferior.
//!
//! Reads code bytes directly from an on-disk ELF image and pairs them with a
//! `ModuleImage` so `disassemble`, `ptype`, `whatis`, and `address` work before
//! `run`, and inlined subroutines in LTO builds can be disassembled by name.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use object::{Object as _, ObjectSection as _, ObjectSegment as _};

use super::{
    AssemblySyntax, BoundaryEvidence, CodeRead, CodeSource, DisassembledFunction, Disassembly,
    DisassemblyView, Engine, FunctionOrigin, MAX_WINDOW_AFTER, decoder_for,
};
use crate::ModuleImage;
use crate::image::functions::{CodeInstance, Function};
use crate::image::symbols::Symbol;
use microscope_core::{
    AddressDescription, AddressRange, Error, ImageAddress, LoadBias, MemoryReadUnavailableReason,
    ModuleAddress, ModuleId, Result, SourceLocation, StopId, TypeInfo, VirtualAddress,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticDisassemblyTarget<'a> {
    Address(VirtualAddress),
    Symbol(&'a str),
}

#[must_use]
pub fn static_module_snapshot(
    executable: std::path::PathBuf,
    image: &ModuleImage,
) -> (microscope_core::LoadedModuleSnapshot, ModuleId) {
    let module_id = ModuleId::new(0);
    let snapshot = microscope_core::LoadedModuleSnapshot {
        revision: 0,
        modules: std::sync::Arc::from([microscope_core::LoadedModuleRecord {
            module: microscope_core::LoadedModule {
                id: module_id,
                image: image.id(),
                load_bias: LoadBias::new(0),
                window: None,
            },
            path: std::sync::Arc::new(executable),
        }]),
        main: module_id,
    };
    (snapshot, module_id)
}

pub fn static_type_info(image: &ModuleImage, name: &str) -> Result<TypeInfo> {
    let trimmed = name.trim();
    let stripped = ["struct ", "enum ", "union ", "class "]
        .iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
        .map_or(trimmed, str::trim);

    let pick = |candidates: Vec<microscope_core::TypeReference>| -> Option<TypeInfo> {
        let mut fallback = None;
        for reference in candidates {
            let Some(info) = image.type_info(reference) else {
                continue;
            };
            if info.byte_size.is_some() {
                return Some(info.clone());
            }
            if fallback.is_none() {
                fallback = Some(info.clone());
            }
        }
        fallback
    };

    for candidate in [trimmed, stripped] {
        if let Some(info) = pick(image.types_named(candidate)) {
            return Ok(info);
        }
        if let Some(info) = pick(image.types_with_base(candidate)) {
            return Ok(info);
        }
    }

    if let Ok(global) = image.global_named(trimmed)
        && let microscope_core::GlobalVariableType::Resolved(info) = global.type_info
    {
        return Ok(info);
    }

    Err(Error::SymbolNotFound(trimmed.to_owned()))
}

pub fn static_symbol_address(image: &ModuleImage, name: &str) -> Result<ImageAddress> {
    for function in matching_functions(image, name) {
        if let Some(address) = out_of_line_entry(function) {
            return Ok(address);
        }
    }

    if let Some(symbol) = matching_symbol(image, name) {
        return Ok(symbol.address());
    }

    for function in matching_functions(image, name) {
        if let Some(range) = function
            .instances()
            .filter(|instance| !instance.is_out_of_line())
            .flat_map(CodeInstance::ranges)
            .min_by_key(|range| range.start)
        {
            return Ok(range.start);
        }
    }

    Err(Error::SymbolNotFound(name.to_owned()))
}

pub fn disassemble_image(
    executable: &Path,
    image: &ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
    target: StaticDisassemblyTarget<'_>,
    count: Option<u32>,
    syntax: AssemblySyntax,
) -> Result<Disassembly> {
    if let Some(after) = count
        && (after == 0 || after > MAX_WINDOW_AFTER)
    {
        return Err(Error::InvalidDisassemblyWindow { before: 0, after });
    }

    let bytes = std::fs::read(executable)
        .map_err(|error| Error::internal(format!("reading {}: {error}", executable.display())))?;
    let file = crate::debug_info::macho::parse_native_object(&bytes)
        .map_err(|error| Error::internal(format!("parsing {}: {error}", executable.display())))?;

    let target_desc = image.target();
    let mut decoder = decoder_for(target_desc, syntax)?;
    let mut source = StaticCode {
        file: &file,
        image,
        module_id,
        load_bias,
    };

    let view = match target {
        StaticDisassemblyTarget::Address(address) => {
            if let Some(after) = count {
                let window =
                    Engine::new(&mut source, decoder.as_mut()).window(address, 0, after)?;
                DisassemblyView::Window {
                    address,
                    boundary: window.boundary,
                    leading: window.shortfall,
                    block: window.block,
                }
            } else {
                let (function, ranges) =
                    address_function_ranges(image, module_id, load_bias, address)?;
                let blocks = Engine::new(&mut source, decoder.as_mut()).function(&ranges)?;
                DisassemblyView::Function {
                    function,
                    blocks: blocks.into(),
                }
            }
        }
        StaticDisassemblyTarget::Symbol(name) => {
            let (function, ranges) = symbol_function_ranges(image, module_id, load_bias, name)?;
            if let Some(after) = count {
                let start = ranges
                    .first()
                    .map(|range| range.start)
                    .ok_or_else(|| Error::SymbolNotFound(name.to_owned()))?;
                let window = Engine::new(&mut source, decoder.as_mut()).window(start, 0, after)?;
                DisassemblyView::Window {
                    address: start,
                    boundary: window.boundary,
                    leading: window.shortfall,
                    block: window.block,
                }
            } else {
                let blocks = Engine::new(&mut source, decoder.as_mut()).function(&ranges)?;
                DisassemblyView::Function {
                    function,
                    blocks: blocks.into(),
                }
            }
        }
    };

    Ok(Disassembly {
        revision: 0,
        stop_id: StopId::new(0),
        target: target_desc,
        syntax,
        view,
    })
}

pub fn disassemble_inlined_symbol(
    executable: &Path,
    image: &ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
    name: &str,
    count: Option<u32>,
    syntax: AssemblySyntax,
) -> Result<Option<Disassembly>> {
    let Some((function, ranges)) = inlined_function_ranges(image, module_id, load_bias, name)?
    else {
        return Ok(None);
    };

    if let Some(after) = count
        && (after == 0 || after > MAX_WINDOW_AFTER)
    {
        return Err(Error::InvalidDisassemblyWindow { before: 0, after });
    }

    let bytes = std::fs::read(executable)
        .map_err(|error| Error::internal(format!("reading {}: {error}", executable.display())))?;
    let file = crate::debug_info::macho::parse_native_object(&bytes)
        .map_err(|error| Error::internal(format!("parsing {}: {error}", executable.display())))?;

    let target_desc = image.target();
    let mut decoder = decoder_for(target_desc, syntax)?;
    let mut source = StaticCode {
        file: &file,
        image,
        module_id,
        load_bias,
    };

    let view = if let Some(after) = count {
        let start = ranges
            .first()
            .map(|range| range.start)
            .ok_or_else(|| Error::SymbolNotFound(name.to_owned()))?;
        let window = Engine::new(&mut source, decoder.as_mut()).window(start, 0, after)?;
        DisassemblyView::Window {
            address: start,
            boundary: window.boundary,
            leading: window.shortfall,
            block: window.block,
        }
    } else {
        let blocks = Engine::new(&mut source, decoder.as_mut()).function(&ranges)?;
        DisassemblyView::Function {
            function,
            blocks: blocks.into(),
        }
    };

    Ok(Some(Disassembly {
        revision: 0,
        stop_id: StopId::new(0),
        target: target_desc,
        syntax,
        view,
    }))
}

fn matching_functions<'a>(image: &'a ModuleImage, name: &str) -> Vec<Function<'a>> {
    let exact: Vec<_> = image.functions_named(name).collect();
    if !exact.is_empty() {
        return exact;
    }

    image
        .functions()
        .filter(|function| {
            function.name() == name
                || function.linkage_name() == Some(name)
                || microscope_core::demangle::qualified_name(function.name()).as_deref()
                    == Some(name)
                || function
                    .linkage_name()
                    .and_then(microscope_core::demangle::qualified_name)
                    .as_deref()
                    == Some(name)
        })
        .collect()
}

fn matching_symbol<'a>(image: &'a ModuleImage, name: &str) -> Option<Symbol<'a>> {
    if let Some(symbol) = image
        .symbols_named(name)
        .find(|symbol| symbol.extent().is_some())
        .or_else(|| image.symbols_named(name).next())
    {
        return Some(symbol);
    }

    image.symbols().find(|symbol| {
        symbol.name() == name
            || microscope_core::demangle::qualified_name(symbol.name()).as_deref() == Some(name)
    })
}

fn out_of_line_entry(function: Function<'_>) -> Option<ImageAddress> {
    function
        .instances()
        .filter(|instance| instance.is_out_of_line())
        .find_map(|instance| {
            instance
                .breakpoint_entry()
                .map(|entry| entry.address)
                .or_else(|| instance.ranges().next().map(|range| range.start))
        })
}

fn to_virtual(
    load_bias: LoadBias,
    range: AddressRange<ImageAddress>,
) -> Result<AddressRange<VirtualAddress>> {
    Ok(AddressRange {
        start: load_bias.load(range.start).ok_or(Error::AddressOverflow)?,
        end: load_bias.load(range.end).ok_or(Error::AddressOverflow)?,
    })
}

fn address_function_ranges(
    image: &ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
    address: VirtualAddress,
) -> Result<(DisassembledFunction, Vec<AddressRange<VirtualAddress>>)> {
    let not_found = || Error::NoFunctionContainsAddress(address);
    let image_address = load_bias.unload(address).ok_or_else(not_found)?;
    if !image.contains_address(image_address) {
        return Err(not_found());
    }

    let instance = image
        .locate(image_address)
        .physical_instance
        .and_then(|id| image.code_instance(id));
    if let Some(instance) = instance
        && let Some(function) = image.function(instance.function())
    {
        let mut ranges = instance
            .ranges()
            .map(|range| to_virtual(load_bias, range))
            .collect::<Result<Vec<_>>>()?;
        ranges.sort_by_key(|range| (range.start, range.end));
        return Ok((
            DisassembledFunction {
                module: module_id,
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
        .and_then(Symbol::extent)
        .ok_or_else(|| Error::internal("a code symbol has an extent"))?;

    Ok((
        DisassembledFunction {
            module: module_id,
            name: symbol.name,
            origin: FunctionOrigin::Symbol {
                symbol: symbol.symbol,
                provenance: symbol.provenance,
            },
        },
        vec![to_virtual(load_bias, extent.range)?],
    ))
}

fn symbol_function_ranges(
    image: &ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
    name: &str,
) -> Result<(DisassembledFunction, Vec<AddressRange<VirtualAddress>>)> {
    for function in matching_functions(image, name) {
        if let Some(instance) = function
            .instances()
            .find(|instance| instance.is_out_of_line() && instance.ranges().next().is_some())
        {
            let mut ranges = instance
                .ranges()
                .map(|range| to_virtual(load_bias, range))
                .collect::<Result<Vec<_>>>()?;
            ranges.sort_by_key(|range| (range.start, range.end));
            return Ok((
                DisassembledFunction {
                    module: module_id,
                    name: function.name().into(),
                    origin: FunctionOrigin::DebugInfo {
                        instance: instance.id(),
                    },
                },
                ranges,
            ));
        }
    }

    if let Some(symbol) = matching_symbol(image, name)
        && let Some(extent) = symbol.extent()
    {
        return Ok((
            DisassembledFunction {
                module: module_id,
                name: symbol.name().into(),
                origin: FunctionOrigin::Symbol {
                    symbol: symbol.id(),
                    provenance: extent.provenance,
                },
            },
            vec![to_virtual(load_bias, extent.range)?],
        ));
    }

    if let Some(inlined) = inlined_function_ranges(image, module_id, load_bias, name)? {
        return Ok(inlined);
    }

    Err(Error::SymbolNotFound(name.to_owned()))
}

fn inlined_function_ranges(
    image: &ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
    name: &str,
) -> Result<Option<(DisassembledFunction, Vec<AddressRange<VirtualAddress>>)>> {
    let mut first_instance = None;
    let mut display_name: Option<String> = None;
    let mut outers = BTreeSet::new();
    let mut ranges = Vec::new();

    for function in matching_functions(image, name) {
        for instance in function
            .instances()
            .filter(|instance| !instance.is_out_of_line())
        {
            let mut instance_ranges = instance.ranges().peekable();
            if instance_ranges.peek().is_none() {
                continue;
            }
            if first_instance.is_none() {
                first_instance = Some(instance.id());
                let raw = function.name();
                display_name = Some(
                    microscope_core::demangle::qualified_name(raw)
                        .unwrap_or_else(|| raw.to_owned()),
                );
            }
            if let Some(outer) = enclosing_physical_name(image, instance) {
                outers.insert(outer);
            }
            for range in instance_ranges {
                ranges.push(to_virtual(load_bias, range)?);
            }
        }
    }

    let Some(instance) = first_instance else {
        return Ok(None);
    };

    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<AddressRange<VirtualAddress>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => {
                if range.end > last.end {
                    last.end = range.end;
                }
            }
            _ => merged.push(range),
        }
    }

    let base = display_name.unwrap_or_else(|| name.to_owned());
    let label = if outers.is_empty() {
        format!("{base} (inlined)")
    } else {
        let joined: Vec<_> = outers.into_iter().collect();
        format!("{base} (inlined into {})", joined.join(", "))
    };

    Ok(Some((
        DisassembledFunction {
            module: module_id,
            name: label.into(),
            origin: FunctionOrigin::DebugInfo { instance },
        },
        merged,
    )))
}

fn enclosing_physical_name<'a>(
    image: &'a ModuleImage,
    mut instance: CodeInstance<'a>,
) -> Option<String> {
    let mut hops = 0usize;
    while let Some(parent_id) = instance.parent() {
        hops += 1;
        if hops > 256 {
            break;
        }
        let parent = image.code_instance(parent_id)?;
        instance = parent;
        if instance.is_out_of_line() {
            let function = image.function(instance.function())?;
            let raw = function.name();
            return Some(
                microscope_core::demangle::qualified_name(raw).unwrap_or_else(|| raw.to_owned()),
            );
        }
    }
    None
}

struct StaticCode<'a> {
    file: &'a object::File<'a>,
    image: &'a ModuleImage,
    module_id: ModuleId,
    load_bias: LoadBias,
}

impl CodeSource for StaticCode<'_> {
    fn read(&mut self, address: VirtualAddress, size: usize) -> Result<CodeRead> {
        let Some(image_address) = self.load_bias.unload(address) else {
            return Ok(CodeRead {
                bytes: Vec::new(),
                unreadable: Some(MemoryReadUnavailableReason::Inaccessible),
            });
        };
        let bytes = read_elf_bytes(self.file, image_address.get(), size);
        let unreadable = (bytes.len() < size).then_some(MemoryReadUnavailableReason::Inaccessible);
        Ok(CodeRead { bytes, unreadable })
    }

    fn instruction_starts(
        &self,
        range: AddressRange<VirtualAddress>,
    ) -> BTreeMap<VirtualAddress, BoundaryEvidence> {
        let mut starts = BTreeMap::new();
        let image_range = AddressRange {
            start: self
                .load_bias
                .unload(range.start)
                .unwrap_or(ImageAddress::new(0)),
            end: self
                .load_bias
                .unload(range.end)
                .unwrap_or(ImageAddress::new(0)),
        };

        for (image_address, evidence) in self.image.instruction_starts(image_range) {
            if let Some(virtual_address) = self.load_bias.load(image_address)
                && range.contains(virtual_address)
            {
                starts
                    .entry(virtual_address)
                    .and_modify(|current: &mut BoundaryEvidence| {
                        *current = (*current).min(evidence);
                    })
                    .or_insert(evidence);
            }
        }
        starts
    }

    fn describe(&self, address: VirtualAddress) -> AddressDescription {
        let module = self
            .load_bias
            .unload(address)
            .filter(|&image_address| self.image.contains_address(image_address))
            .map(|image_address| ModuleAddress {
                module: self.module_id,
                path: self.image.path_arc(),
                image: self.image.describe(image_address),
            });
        AddressDescription { address, module }
    }

    fn source_location(&self, address: VirtualAddress) -> Option<SourceLocation> {
        let image_address = self.load_bias.unload(address)?;
        self.image.source_location(image_address)
    }

    fn registers(&self, _address: VirtualAddress) -> Option<&crate::unwind::RegisterFile> {
        None
    }
}

fn read_elf_bytes(file: &object::File<'_>, address: u64, size: usize) -> Vec<u8> {
    for segment in file.segments() {
        let seg_start = segment.address();
        let seg_end = seg_start.saturating_add(segment.size());
        if address >= seg_start
            && address < seg_end
            && let Ok(data) = segment.data()
            && let Ok(offset) = usize::try_from(address - seg_start)
            && let Some(slice) = data.get(offset..)
        {
            let available = slice.len().min(size);
            if let Some(bytes) = slice.get(..available) {
                return bytes.to_vec();
            }
        }
    }

    for section in file.sections() {
        let sec_start = section.address();
        let sec_end = sec_start.saturating_add(section.size());
        if address >= sec_start
            && address < sec_end
            && let Ok(Some(slice)) = section.data_range(address, size as u64)
        {
            return slice.to_vec();
        }
    }

    Vec::new()
}
