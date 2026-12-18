use super::{
    AddressRange, Arc, Architecture, BaseAddresses, ByteOrder, CfaRule, DebugFrame, DwarfError,
    DwarfRegister, DwarfUnwindInfo, EhFrame, Encoding, EvaluationResult, FramePointerRule,
    ImageAddress, IntoParallelRefIterator, Location, MemoryReader, Object, ObjectSection,
    ObjectSymbol, ParallelIterator, Reader, RegisterFile, RegisterRule, RunTimeEndian,
    TargetDescription, UnwindContext, UnwindExpression, UnwindInfo, UnwindSection, UnwindStep,
    UnwindTermination, Value, VirtualAddress, code_bytes, lazy_unwind,
};
use microscope_core::TargetOs;
use object::ObjectSegment as _;

#[expect(clippy::too_many_arguments)]
pub(in crate::debug_info) fn load_unwind_info(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    target: TargetDescription,
    go_code: Vec<AddressRange<ImageAddress>>,
    go: Option<crate::image::unwind::GoTableData>,
    most: u64,
    defer_large_undescribed: bool,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> std::result::Result<crate::image::unwind::Unwind, DwarfError> {
    let data_in =
        |object: &object::File<'_>, name: &str| -> std::result::Result<Arc<[u8]>, DwarfError> {
            Ok(crate::debug_info::compressed::read_one(object.section_by_name(name), most)?.into())
        };

    let section_data = |name| data_in(object, name);
    let any_section_data =
        |obj: &object::File<'_>, names: &[&str]| -> std::result::Result<Arc<[u8]>, DwarfError> {
            for &name in names {
                let bytes = data_in(obj, name)?;
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
            }
            Ok(Arc::from([]))
        };

    let debug_frame = match any_section_data(object, &[".debug_frame", "__debug_frame"])? {
        frame if frame.is_empty() => match debug_object {
            Some(debug_object) => {
                any_section_data(debug_object, &[".debug_frame", "__debug_frame"])?
            }
            None => frame,
        },
        frame => frame,
    };

    let eh_frame = any_section_data(object, &[".eh_frame", "__eh_frame"])?;
    let compact_unwind = section_data("__unwind_info")?;

    let address = |name| {
        object
            .section_by_name(name)
            .map(|section| section.address())
    };
    let text_base = if object.format() == object::BinaryFormat::MachO {
        object
            .segments()
            .find(|segment| segment.name() == Ok(Some("__TEXT")))
            .map(|segment| segment.address())
            .or_else(|| address("__text"))
            .or_else(|| address(".text"))
    } else {
        address(".text")
    };

    let mut unwind = crate::image::unwind::Unwind {
        eh_frame,
        debug_frame,
        compact_unwind,
        bases: crate::image::unwind::Bases {
            eh_frame: address(".eh_frame").or_else(|| address("__eh_frame")),
            text: text_base,
            got: address(".got"),
        },
        big_endian: target.byte_order == ByteOrder::Big,
        address_size: target.pointer_width.bytes(),
        go_code,
        go,
        ..Default::default()
    };

    let sections = UnwindSections::of(&unwind, target.architecture);
    let indexes = (
        fde_index(&sections.eh_frame(), &sections.bases),
        fde_index(&sections.debug_frame(), &sections.bases),
    );
    (unwind.eh_frame_index, unwind.debug_frame_index) = indexes;
    unwind.stub_frames = crate::debug_info::elf::plt_frames(object, |address| {
        [&unwind.eh_frame_index, &unwind.debug_frame_index]
            .iter()
            .all(|index| {
                crate::image::index::containing(&index.entries, address)
                    .next()
                    .is_none()
            })
    });

    if target.architecture == Architecture::X86_64 {
        let code: Vec<(u64, &[u8])> = object
            .sections()
            .filter(|section| section.kind() == object::SectionKind::Text)
            .filter_map(|section| Some((section.address(), section.data().ok()?)))
            .collect();
        let sections = UnwindSections::of(&unwind, target.architecture);
        let mut restored = restored_returns(&sections.eh_frame(), &sections.bases, &code);
        restored.extend(restored_returns(
            &sections.debug_frame(),
            &sections.bases,
            &code,
        ));
        unwind.restored = restored;
        let mut functions = Vec::new();
        unwind.proved_frames = proved_frames(
            object,
            debug_object,
            &unwind,
            defer_large_undescribed,
            extensions,
            &mut functions,
        );
        unwind.proved_functions = functions;
    }

    Ok(unwind)
}

pub(super) fn proved_frames(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    unwind: &crate::image::unwind::Unwind,
    defer_large_undescribed: bool,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
    functions: &mut Vec<AddressRange<ImageAddress>>,
) -> Vec<(AddressRange<ImageAddress>, u32)> {
    let mut builtins = Vec::new();
    for ext in extensions {
        for range in ext.unwind_builtins(object, debug_object) {
            if let Some(code) = code_bytes(object, range.start.get(), range.end.get()) {
                builtins.push((range.start.get(), code));
            }
        }
    }

    let described = |address: u64| {
        [&unwind.eh_frame_index, &unwind.debug_frame_index]
            .iter()
            .any(|index| {
                crate::image::index::containing(&index.entries, ImageAddress::new(address))
                    .next()
                    .is_some()
            })
    };
    let mut frames = Vec::new();
    let mut starts: std::collections::BTreeSet<u64> =
        builtins.iter().map(|(address, _)| *address).collect();
    if !builtins.is_empty() {
        runtime_proved_frames(
            object,
            debug_object,
            builtins,
            &described,
            &mut starts,
            &mut frames,
        );
    }

    let entry = object.entry();
    if !described(entry)
        && let Some(range) = object
            .sections()
            .filter(|section| section.kind() == object::SectionKind::Text)
            .find_map(|section| {
                let code = section.data().ok()?;
                let offset = usize::try_from(entry.checked_sub(section.address())?).ok()?;
                crate::debug_info::x86_64::frames::entry_frame(code.get(offset..)?, entry)
            })
        && let Some(value) = crate::debug_info::x86_64::frames::CodeFrame::Outermost.encode()
    {
        frames.push((range, value));
        starts.insert(entry);
    }

    if !(defer_large_undescribed && lazy_unwind::should_defer_undescribed(object, unwind)) {
        let scan = scanned(object, unwind);
        undescribed_frames(
            (object, debug_object),
            unwind,
            &described,
            &starts,
            scan,
            (&mut frames, functions),
        );
    }

    let clones = clone_returns(object, unwind, &described);
    if let Some(value) = crate::debug_info::x86_64::frames::CodeFrame::Clone.encode() {
        frames.retain(|(range, _)| {
            clones
                .iter()
                .all(|clone| range.end <= clone.start || clone.end <= range.start)
        });
        frames.extend(clones.into_iter().map(|range| (range, value)));
    }
    frames
}

pub(super) fn clone_returns(
    object: &object::File<'_>,
    unwind: &crate::image::unwind::Unwind,
    described: &dyn Fn(u64) -> bool,
) -> Vec<AddressRange<ImageAddress>> {
    const LOAD: u64 = 5;

    let sections: Vec<(u64, &[u8])> = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .filter_map(|section| Some((section.address(), section.data().ok()?)))
        .collect();
    [&unwind.eh_frame_index, &unwind.debug_frame_index]
        .iter()
        .flat_map(|index| index.entries.iter())
        .filter_map(|entry| {
            let from = entry.end.get().checked_sub(LOAD)?;
            let (start, code) = sections
                .iter()
                .find(|(start, code)| *start <= from && from - start < code.len() as u64)?;
            let code = code.get(usize::try_from(from - start).ok()?..)?;
            crate::debug_info::x86_64::frames::clone_return(code, from)
        })
        .filter(|range| !described(range.start.get()))
        .collect()
}

pub(super) fn runtime_proved_frames(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    builtins: Vec<(u64, &[u8])>,
    described: &dyn Fn(u64) -> bool,
    starts: &mut std::collections::BTreeSet<u64>,
    frames: &mut Vec<(AddressRange<ImageAddress>, u32)>,
) {
    for (address, code) in builtins {
        if !described(address) {
            crate::debug_info::x86_64::frames::runtime_frames(code, address, true, frames);
        }
    }

    let symbols = debug_object
        .filter(|_| object.symbols().next().is_none())
        .unwrap_or(object);
    let mut functions: Vec<(u64, u64)> = symbols
        .symbols()
        .filter(|symbol| symbol.kind() == object::SymbolKind::Text)
        .map(|symbol| (symbol.address(), symbol.size()))
        .collect();
    functions.sort_unstable();
    functions.dedup_by_key(|(address, _)| *address);
    for (at, &(address, size)) in functions.iter().enumerate() {
        if starts.contains(&address) || described(address) {
            continue;
        }
        let end = match size {
            0 => match functions.get(at + 1) {
                Some((next, _)) => *next,
                None => continue,
            },
            size => match address.checked_add(size) {
                Some(end) => end,
                None => continue,
            },
        };
        if let Some(code) = code_bytes(object, address, end) {
            crate::debug_info::x86_64::frames::runtime_frames(code, address, false, frames);
            starts.insert(address);
        }
    }
}

pub(super) type ProvedFrames = Vec<(AddressRange<ImageAddress>, u32)>;

pub(super) const SCANNED_CODE: u64 = 64 * 1024;

pub(super) fn scanned(object: &object::File<'_>, unwind: &crate::image::unwind::Unwind) -> bool {
    let code = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .map(|section| section.size())
        .fold(0, u64::saturating_add);

    if code <= SCANNED_CODE {
        return true;
    }

    let described = [&unwind.eh_frame_index, &unwind.debug_frame_index]
        .iter()
        .flat_map(|index| index.entries.iter())
        .map(|entry| entry.end.get().saturating_sub(entry.start.get()))
        .fold(0, u64::saturating_add);
    described.saturating_mul(2) < code
}

pub(super) fn function_entries(
    (object, debug_object): (&object::File<'_>, Option<&object::File<'_>>),
    sections: &[(u64, &[u8])],
    scan: bool,
) -> Vec<u64> {
    let mut entries: Vec<u64> = if scan {
        sections
            .par_iter()
            .flat_map_iter(|(address, code)| {
                crate::debug_info::x86_64::frames::code_entries(code, *address)
            })
            .collect()
    } else {
        Vec::new()
    };
    entries.extend(
        object
            .symbols()
            .chain(object.dynamic_symbols())
            .filter(|symbol| symbol.kind() == object::SymbolKind::Text)
            .map(|symbol| symbol.address()),
    );
    if let Some(debug_object) = debug_object {
        entries.extend(
            debug_object
                .symbols()
                .filter(|symbol| symbol.kind() == object::SymbolKind::Text)
                .map(|symbol| symbol.address()),
        );
    }
    entries.extend(
        object
            .sections()
            .filter(|section| matches!(section.name(), Ok(".init" | ".fini")))
            .map(|section| section.address()),
    );
    entries.extend(
        object
            .dynamic_relocations()
            .into_iter()
            .flatten()
            .filter_map(|(_, relocation)| {
                matches!(
                    relocation.flags(),
                    object::RelocationFlags::Elf {
                        r_type: object::elf::R_X86_64_RELATIVE
                    }
                )
                .then(|| relocation.addend().cast_unsigned())
            }),
    );
    entries.retain(|&address| {
        sections
            .iter()
            .any(|(start, code)| *start <= address && address - start < code.len() as u64)
    });
    entries
}

pub(super) fn undescribed_frames(
    (object, debug_object): (&object::File<'_>, Option<&object::File<'_>>),
    unwind: &crate::image::unwind::Unwind,
    described: &(dyn Fn(u64) -> bool + Sync),
    starts: &std::collections::BTreeSet<u64>,
    scan: bool,
    (frames, functions): (&mut ProvedFrames, &mut Vec<AddressRange<ImageAddress>>),
) {
    let sections: Vec<(u64, &[u8])> = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .filter_map(|section| Some((section.address(), section.data().ok()?)))
        .collect();
    let mut entries = function_entries((object, debug_object), &sections, scan);

    let mut bounds = entries.clone();
    bounds.extend(
        [&unwind.eh_frame_index, &unwind.debug_frame_index]
            .iter()
            .flat_map(|index| index.entries.iter())
            .map(|entry| entry.start.get()),
    );
    bounds.extend(starts.iter().copied());
    bounds.sort_unstable();
    bounds.dedup();
    entries.sort_unstable();
    entries.dedup();

    let found: Vec<((u64, u64), ProvedFrames)> = entries
        .par_iter()
        .filter(|&&address| !starts.contains(&address))
        .filter_map(|&address| {
            let (start, code) = sections
                .iter()
                .find(|(start, code)| *start <= address && address - start < code.len() as u64)?;
            let section_end = start + code.len() as u64;
            let next = bounds.partition_point(|&bound| bound <= address);
            let end = bounds
                .get(next)
                .copied()
                .unwrap_or(section_end)
                .min(section_end);
            if described(address) && (!scan || described(end.saturating_sub(1))) {
                return None;
            }
            let offset = usize::try_from(address - start).ok()?;
            let length = usize::try_from(end - address).ok()?;
            let code = code.get(offset..offset.checked_add(length)?)?;
            if let Some(frames) = crate::debug_info::x86_64::frames::musl_clone(code, address) {
                return Some(((address, end), frames));
            }
            let convention = code.starts_with(&crate::debug_info::x86_64::frames::PROLOGUE);
            let mut frames = Vec::new();
            crate::debug_info::x86_64::frames::runtime_frames(
                code,
                address,
                convention,
                &mut frames,
            );
            Some(((address, end), frames))
        })
        .collect();
    functions.extend(found.iter().map(|&((start, end), _)| AddressRange {
        start: ImageAddress::new(start),
        end: ImageAddress::new(end),
    }));
    frames.extend(found.into_iter().flat_map(|(_, found)| found));
}

/// Repairs epilogue CFI where GCC/Clang pop callee-saved registers and advance
/// CFA without emitting `DW_CFA_restore`.
///
/// Without repair, stale `Offset` rules point below `RSP` (outside `perf`'s
/// copied stack window); proving register preservation to `ret` lets the
/// unwinder keep their live values.
pub(super) fn restored_returns<'data, S>(
    section: &S,
    bases: &BaseAddresses,
    code: &[(u64, &[u8])],
) -> Vec<(AddressRange<ImageAddress>, u32)>
where
    S: UnwindSection<Reader<'data>>,
{
    let bytes = |start: u64, end: u64| {
        code.iter().find_map(|&(address, data)| {
            let from = usize::try_from(start.checked_sub(address)?).ok()?;
            let to = usize::try_from(end.checked_sub(address)?).ok()?;
            data.get(from..to)
        })
    };

    let mut restored = Vec::new();
    let mut context = UnwindContext::new();
    let mut epilogues = crate::debug_info::x86_64::Epilogues::new();
    let mut walk = section.entries(bases);

    while let Ok(Some(entry)) = walk.next() {
        let gimli::CieOrFde::Fde(partial) = entry else {
            continue;
        };
        let Ok(fde) = partial.parse(S::cie_from_offset) else {
            continue;
        };
        let Ok(mut rows) = fde.rows(section, bases, &mut context) else {
            continue;
        };

        let mut before: Option<(u64, bool)> = None;

        while let Ok(Some(row)) = rows.next_row() {
            let (start, end) = (row.start_address(), row.end_address());
            let gone = matches!(
                row.cfa(),
                CfaRule::RegisterAndOffset { register, offset: 8 } if register.0 == crate::unwind::x86_64::RSP.number()
            );
            let (mut slotted, mut below) = (0_u32, 0_u32);
            for (register, rule) in row.registers() {
                let RegisterRule::Offset(offset) = rule else {
                    continue;
                };
                if let Some(index) = crate::unwind::x86_64::CALLEE_SAVED_REGISTERS
                    .iter()
                    .position(|saved| *saved == DwarfRegister::from(*register))
                {
                    slotted |= 1 << index;
                    if *offset == -16 {
                        below |= 1 << index;
                    }
                }
            }

            let proved = (gone && slotted != 0)
                .then(|| bytes(start, end))
                .flatten()
                .and_then(|code| {
                    if let Some(end) = epilogues.runs_to_return(code, start) {
                        return Some((end, crate::debug_info::x86_64::ALL_CALLEE_SAVED));
                    }

                    let (from, _) = before.filter(|(_, gone)| !gone)?;
                    let popped = crate::debug_info::x86_64::restored_by(bytes(from, start)?, from)?;
                    (below & popped != 0).then(|| (epilogues.keeps(code, start, popped), popped))
                });

            if let Some((end, registers)) = proved.filter(|(end, _)| *end > start) {
                let range = AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(end),
                };
                restored.push((range, registers));
            }

            before = Some((start, gone));
        }
    }

    restored
}

pub(super) struct UnwindSections<'data> {
    pub(super) eh_frame: &'data [u8],
    pub(super) debug_frame: &'data [u8],
    pub(super) endian: RunTimeEndian,
    pub(super) address_size: u8,
    pub(super) architecture: Architecture,
    pub(super) bases: BaseAddresses,
}

impl<'data> UnwindSections<'data> {
    pub(super) fn of(
        unwind: &'data crate::image::unwind::Unwind,
        architecture: Architecture,
    ) -> Self {
        Self::new(
            &unwind.eh_frame,
            &unwind.debug_frame,
            unwind.big_endian,
            unwind.address_size,
            architecture,
            unwind.bases,
        )
    }

    pub(super) fn in_image(
        view: crate::image::unwind::UnwindView<'data>,
        architecture: Architecture,
    ) -> Self {
        Self::new(
            view.eh_frame(),
            view.debug_frame(),
            view.big_endian(),
            view.address_size(),
            architecture,
            crate::image::unwind::Bases {
                eh_frame: view.eh_frame_base(),
                text: view.text_base(),
                got: view.got_base(),
            },
        )
    }

    pub(super) fn new(
        eh_frame: &'data [u8],
        debug_frame: &'data [u8],
        big_endian: bool,
        address_size: u8,
        architecture: Architecture,
        bases: crate::image::unwind::Bases,
    ) -> Self {
        let mut gimli_bases = BaseAddresses::default();
        if let Some(address) = bases.eh_frame {
            gimli_bases = gimli_bases.set_eh_frame(address);
        }

        if let Some(address) = bases.text {
            gimli_bases = gimli_bases.set_text(address);
        }

        if let Some(address) = bases.got {
            gimli_bases = gimli_bases.set_got(address);
        }

        Self {
            eh_frame,
            debug_frame,
            endian: if big_endian {
                RunTimeEndian::Big
            } else {
                RunTimeEndian::Little
            },
            address_size,
            architecture,
            bases: gimli_bases,
        }
    }

    pub(super) fn eh_frame(&self) -> EhFrame<Reader<'data>> {
        let mut section = EhFrame::new(self.eh_frame, self.endian);
        section.set_address_size(self.address_size);
        if self.architecture == Architecture::Aarch64 {
            section.set_vendor(gimli::Vendor::AArch64);
        }
        section
    }

    pub(super) fn debug_frame(&self) -> DebugFrame<Reader<'data>> {
        let mut section = DebugFrame::new(self.debug_frame, self.endian);
        section.set_address_size(self.address_size);
        if self.architecture == Architecture::Aarch64 {
            section.set_vendor(gimli::Vendor::AArch64);
        }
        section
    }
}

pub(super) fn fde_index<'data, S>(
    section: &S,
    bases: &BaseAddresses,
) -> crate::image::unwind::FdeIndex
where
    S: UnwindSection<Reader<'data>>,
{
    let mut first_error = None;
    let mut entries = Vec::new();
    let mut walk = section.entries(bases);

    loop {
        let partial = match walk.next() {
            Ok(Some(gimli::CieOrFde::Fde(partial))) => partial,
            Ok(Some(gimli::CieOrFde::Cie(_))) => continue,
            Ok(None) => break,
            Err(error) => {
                first_error.get_or_insert((crate::image::unwind::WHOLE_SECTION, error));
                break;
            }
        };

        match partial.parse(S::cie_from_offset) {
            Ok(fde) => entries.push((
                AddressRange {
                    start: ImageAddress::new(fde.initial_address()),
                    end: ImageAddress::new(fde.end_address()),
                },
                u32::try_from(fde.offset()).unwrap_or(u32::MAX),
            )),
            Err(error) => {
                first_error.get_or_insert_with(|| (partial.offset() as u64, error));
            }
        }
    }

    crate::image::unwind::FdeIndex {
        entries: crate::image::index::intervals(entries),
        first_error: first_error.map(|(offset, error)| (offset, error.to_string())),
    }
}

impl crate::image::unwind::Unwind {
    pub(in crate::debug_info) fn function_ranges(&self) -> Vec<AddressRange<ImageAddress>> {
        let mut ranges: Vec<AddressRange<ImageAddress>> = self
            .eh_frame_index
            .entries
            .iter()
            .chain(&self.debug_frame_index.entries)
            .map(|fde| AddressRange {
                start: ImageAddress::new(fde.start.get()),
                end: ImageAddress::new(fde.end.get()),
            })
            .collect();
        if !self.compact_unwind.is_empty() {
            ranges.extend(crate::unwind::compact::function_ranges(
                &self.compact_unwind,
                self.bases.text.unwrap_or(0),
            ));
        }
        ranges
    }
}

impl DwarfUnwindInfo {
    pub(super) fn view(&self) -> crate::image::unwind::UnwindView<'_> {
        crate::image::unwind::UnwindView::new(&self.tables)
    }

    pub(super) fn go(&self) -> Option<&crate::debug_info::gopclntab::GoUnwind> {
        self.go
            .get_or_init(|| {
                let view = self.view();
                let (bytes, facts) = view.go()?;

                let table =
                    crate::debug_info::gopclntab::GoTable::reparse(bytes.into(), facts).ok()?;
                Some(crate::debug_info::gopclntab::GoUnwind::new(
                    Arc::new(table),
                    view.frame_saves().collect(),
                    self.tables.target().architecture,
                ))
            })
            .as_ref()
    }

    pub(super) fn row(
        &self,
        debug: bool,
        address: ImageAddress,
        find: impl FnOnce() -> std::result::Result<FrameRow, UnwindTermination>,
    ) -> std::result::Result<Arc<FrameRow>, UnwindTermination> {
        let key = (debug, address.get());
        let rows = || {
            self.rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some(row) = rows().get(&key) {
            return Ok(Arc::clone(row));
        }

        let row = Arc::new(find()?);
        let mut rows = rows();
        if rows.len() < MOST_FRAME_ROWS {
            rows.insert(key, Arc::clone(&row));
        }
        drop(rows);
        Ok(row)
    }

    pub(super) fn lazy_proved_frame(
        &self,
        view: crate::image::unwind::UnwindView<'_>,
        address: ImageAddress,
    ) -> Option<crate::debug_info::x86_64::frames::CodeFrame> {
        let lazy = self
            .lazy_proved
            .get_or_init(|| lazy_unwind::LazyProved::open(&self.path, &self.tables))
            .as_ref()?;
        lazy.frame(view, address)
    }

    pub(super) fn call_clobbered_registers(
        &self,
        address: ImageAddress,
    ) -> &'static [DwarfRegister] {
        let arch = self.tables.target().architecture;
        if self.view().is_go_code(address) || self.go().is_some_and(|go| go.is_go(address)) {
            crate::unwind::go_call_clobbered_registers(arch)
        } else {
            crate::unwind::call_clobbered_registers(arch)
        }
    }
}

impl UnwindInfo for DwarfUnwindInfo {
    fn cfa(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        let target = self.tables.target();
        let view = self.view();
        if target.architecture == Architecture::Aarch64
            && target.os == TargetOs::Macos
            && !view.compact_unwind().is_empty()
        {
            match crate::unwind::compact::unwind_arm64(
                view.compact_unwind(),
                view.text_base().unwrap_or(0),
                address,
                target,
                registers,
                self.call_clobbered_registers(address),
                memory,
                |_| None,
            ) {
                crate::unwind::compact::CompactUnwindResult::Unwound(step) => return Ok(step.cfa),
                crate::unwind::compact::CompactUnwindResult::Error(err) => return Err(err),
                crate::unwind::compact::CompactUnwindResult::UseDwarf { .. }
                | crate::unwind::compact::CompactUnwindResult::NoEntry => {}
            }
        }
        let sections = UnwindSections::in_image(view, target.architecture);
        let result = cfa_from_section(
            &sections.eh_frame(),
            view.eh_frame_index(),
            &sections.bases,
            address,
            registers,
            memory,
        );
        if !matches!(result, Err(UnwindTermination::NoUnwindInfo { .. })) {
            return result;
        }

        let result = cfa_from_section(
            &sections.debug_frame(),
            view.debug_frame_index(),
            &sections.bases,
            address,
            registers,
            memory,
        );
        if !matches!(result, Err(UnwindTermination::NoUnwindInfo { .. })) {
            return result;
        }

        if target.architecture == Architecture::X86_64 {
            if let Some(pushed) = view.stub_pushes(address) {
                return stub_cfa(pushed, registers);
            }

            if let Some(frame) =
                proved_frame(view, address).or_else(|| self.lazy_proved_frame(view, address))
            {
                return crate::debug_info::x86_64::frames::frame_cfa(frame, registers);
            }
        }

        if let Some(go_cfa) = self.go().and_then(|go| go.cfa(address, registers)) {
            return go_cfa;
        }
        if target.architecture == Architecture::Aarch64 && target.os == TargetOs::Macos {
            return crate::debug_info::runtime_code::aarch64_darwin_leaf_or_frame_cfa(
                target, registers, memory,
            );
        }

        result
    }

    /// Unwinds one frame using Mach-O `__unwind_info` (on `AArch64` macOS),
    /// `.eh_frame`, `.debug_frame`, stub push rules, statically proved `x86_64`
    /// frames, Go `.gopclntab`, and Darwin leaf/FP fallback.
    #[expect(
        clippy::too_many_lines,
        reason = "ordered fallback chain across compact-unwind, DWARF, x86 stubs, Go, and Darwin leaf/FP"
    )]
    fn unwind(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> std::result::Result<UnwindStep, UnwindTermination> {
        let target = self.tables.target();
        let view = self.view();
        let clobbered = self.call_clobbered_registers(address);
        if target.architecture == Architecture::Aarch64
            && target.os == TargetOs::Macos
            && !view.compact_unwind().is_empty()
        {
            match crate::unwind::compact::unwind_arm64(
                view.compact_unwind(),
                view.text_base().unwrap_or(0),
                address,
                target,
                registers,
                clobbered,
                memory,
                |_| None,
            ) {
                crate::unwind::compact::CompactUnwindResult::Unwound(step) => return Ok(*step),
                crate::unwind::compact::CompactUnwindResult::Error(err) => return Err(err),
                crate::unwind::compact::CompactUnwindResult::UseDwarf { .. }
                | crate::unwind::compact::CompactUnwindResult::NoEntry => {}
            }
        }
        let sections = UnwindSections::in_image(view, target.architecture);
        let restored = || view.restored(address);
        let eh_frame = sections.eh_frame();
        let result = self
            .row(false, address, || {
                frame_row(&eh_frame, view.eh_frame_index(), &sections.bases, address)
            })
            .and_then(|row| {
                unwind_by_row(
                    &eh_frame,
                    &row,
                    target,
                    registers,
                    (clobbered, &restored),
                    memory,
                )
            });
        let result = if matches!(result, Err(UnwindTermination::NoUnwindInfo { .. })) {
            let debug_frame = sections.debug_frame();
            self.row(true, address, || {
                frame_row(
                    &debug_frame,
                    view.debug_frame_index(),
                    &sections.bases,
                    address,
                )
            })
            .and_then(|row| {
                unwind_by_row(
                    &debug_frame,
                    &row,
                    target,
                    registers,
                    (clobbered, &restored),
                    memory,
                )
            })
        } else {
            result
        };

        let result = match result {
            Err(UnwindTermination::NoUnwindInfo { .. })
                if target.architecture == Architecture::X86_64 =>
            {
                view.stub_pushes(address).map_or(result, |pushed| {
                    unwind_stub(pushed, registers, clobbered, memory)
                })
            }
            result => result,
        };

        let result = match result {
            Err(UnwindTermination::NoUnwindInfo { .. })
                if target.architecture == Architecture::X86_64 =>
            {
                proved_frame(view, address)
                    .or_else(|| self.lazy_proved_frame(view, address))
                    .map_or(result, |frame| {
                        crate::debug_info::x86_64::frames::frame_caller(frame, registers, memory)
                    })
            }
            result => result,
        };

        let result = if let Some(go) = self.go() {
            let result = match result {
                Err(UnwindTermination::NoUnwindInfo { .. }) => go
                    .unwind(address, registers, clobbered, memory)
                    .unwrap_or(result),
                result => result,
            };
            result.map(|mut step| {
                go.recover_frame_pointer(address, registers, &mut step, memory);
                step
            })
        } else {
            result
        };

        match result {
            Err(UnwindTermination::NoUnwindInfo { .. })
                if target.architecture == Architecture::Aarch64 && target.os == TargetOs::Macos =>
            {
                crate::debug_info::runtime_code::aarch64_darwin_leaf_or_frame_caller(
                    target, registers, clobbered, memory,
                )
            }
            other => other,
        }
    }

    fn frame_pointer_rule(&self, address: ImageAddress) -> FramePointerRule {
        self.go()
            .and_then(|go| go.frame_pointer_rule(address))
            .unwrap_or_else(|| {
                crate::unwind::frame_pointer_rule_for(self.tables.target(), self, address)
            })
    }

    fn task_register(&self, address: ImageAddress) -> Option<DwarfRegister> {
        let reg = match self.tables.target().architecture {
            Architecture::X86_64 => DwarfRegister::new(14),
            Architecture::Aarch64 => crate::unwind::aarch64::GO_TASK_REGISTER,
        };
        self.go()
            .is_some_and(|go| go.compiled(address))
            .then_some(reg)
    }

    fn lsda(&self, address: ImageAddress) -> Option<crate::debug_info::lsda::Lsda> {
        let view = self.view();
        let sections = UnwindSections::in_image(view, self.tables.target().architecture);
        if let Ok(offset) = view.eh_frame_index().lookup(address.get())
            && let Ok(fde) = sections.eh_frame().fde_from_offset(
                &sections.bases,
                gimli::EhFrameOffset(offset),
                EhFrame::cie_from_offset,
            )
            && let Some(gimli::Pointer::Direct(lsda)) = fde.lsda()
        {
            return Some(crate::debug_info::lsda::Lsda {
                address: ImageAddress::new(lsda),
                function_start: ImageAddress::new(fde.initial_address()),
            });
        }
        if !view.compact_unwind().is_empty() {
            return crate::unwind::compact::lookup_lsda(
                view.compact_unwind(),
                view.text_base().unwrap_or(0),
                address,
            );
        }
        None
    }
}

pub(super) fn proved_frame(
    view: crate::image::unwind::UnwindView<'_>,
    address: ImageAddress,
) -> Option<crate::debug_info::x86_64::frames::CodeFrame> {
    view.proved_frame(address)
        .and_then(crate::debug_info::x86_64::frames::CodeFrame::decode)
}

pub(super) fn cfa_from_section<'data, S>(
    section: &S,
    index: crate::image::unwind::FdeLookup<'_>,
    bases: &BaseAddresses,
    address: ImageAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> std::result::Result<VirtualAddress, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let mut context = UnwindContext::new();
    let (fde, row) = unwind_row(section, index, bases, address, &mut context)?;
    cfa_from_rule(row.cfa(), registers, section, fde.cie().encoding(), memory)
}

pub(super) fn unwind_row<'data, 'context, S>(
    section: &S,
    index: crate::image::unwind::FdeLookup<'_>,
    bases: &BaseAddresses,
    address: ImageAddress,
    context: &'context mut UnwindContext<usize>,
) -> std::result::Result<
    (
        gimli::FrameDescriptionEntry<Reader<'data>>,
        &'context gimli::UnwindTableRow<usize>,
    ),
    UnwindTermination,
>
where
    S: UnwindSection<Reader<'data>>,
{
    let offset = index.lookup(address.get()).map_err(|miss| match miss {
        crate::image::unwind::FdeMiss::NoEntry => UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address.get()),
        },
        crate::image::unwind::FdeMiss::Malformed(description) => {
            UnwindTermination::CorruptUnwindInfo {
                description: description.into(),
            }
        }
    })?;
    let fde = section
        .fde_from_offset(bases, offset.into(), S::cie_from_offset)
        .map_err(|error| cfi_error(error, address))?;
    let row = fde
        .unwind_info_for_address(section, bases, context, address.get())
        .map_err(|error| cfi_error(error, address))?;
    Ok((fde, row))
}

#[derive(Debug)]
pub(super) struct FrameRow {
    pub(super) cfa: CfaRule<usize>,
    pub(super) rules: Box<[(gimli::Register, RegisterRule<usize>)]>,
    pub(super) return_register: DwarfRegister,
    pub(super) encoding: Encoding,
    pub(super) signal_frame: bool,
}

pub(super) const MOST_FRAME_ROWS: usize = 1 << 16;

pub(super) fn frame_row<'data, S>(
    section: &S,
    index: crate::image::unwind::FdeLookup<'_>,
    bases: &BaseAddresses,
    address: ImageAddress,
) -> std::result::Result<FrameRow, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let mut context = UnwindContext::new();
    let (fde, row) = unwind_row(section, index, bases, address, &mut context)?;
    Ok(FrameRow {
        cfa: row.cfa().clone(),
        rules: row.registers().cloned().collect(),
        return_register: DwarfRegister::from(fde.cie().return_address_register()),
        encoding: fde.cie().encoding(),
        signal_frame: fde.cie().is_signal_trampoline(),
    })
}

#[cfg(test)]
pub(super) fn unwind_from_section<'data, S>(
    section: &S,
    index: crate::image::unwind::FdeLookup<'_>,
    bases: &BaseAddresses,
    address: ImageAddress,
    registers: &RegisterFile,
    (clobbered, restored): (&[DwarfRegister], u32),
    memory: &mut dyn MemoryReader,
) -> std::result::Result<UnwindStep, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let row = frame_row(section, index, bases, address)?;
    unwind_by_row(
        section,
        &row,
        TargetDescription::X86_64,
        registers,
        (clobbered, &|| restored),
        memory,
    )
}

pub(super) fn unwind_by_row<'data, S>(
    section: &S,
    row: &FrameRow,
    target: TargetDescription,
    registers: &RegisterFile,
    (clobbered, restored): (&[DwarfRegister], &dyn Fn() -> u32),
    memory: &mut dyn MemoryReader,
) -> std::result::Result<UnwindStep, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let return_register = row.return_register;
    let cfa = cfa_from_rule(&row.cfa, registers, section, row.encoding, memory)?;
    let mut caller = registers.clone();

    let clobbered_bits = low_register_bits(clobbered.iter().copied());
    let described_bits = low_register_bits(
        row.rules
            .iter()
            .map(|(register, _)| DwarfRegister::from(*register)),
    );
    caller.retain(|register| {
        if register.number() < 64 {
            let bit = 1 << register.number();
            return clobbered_bits & bit == 0 || described_bits & bit != 0;
        }

        !clobbered.contains(&register)
            || row
                .rules
                .iter()
                .any(|(described, _)| DwarfRegister::from(*described) == register)
    });

    let rules = RuleContext {
        current: registers,
        cfa,
        section,
        encoding: row.encoding,
    };

    let callee_saved = crate::unwind::callee_saved_registers(target.architecture);
    for &(register, ref rule) in &row.rules {
        let register = DwarfRegister::from(register);
        match rules.apply(&mut caller, memory, register, rule) {
            Err(UnwindTermination::MemoryReadFailed { .. }) if register != return_register => {
                let proved = callee_saved
                    .iter()
                    .position(|saved| *saved == register)
                    .is_some_and(|index| restored() & (1 << index) != 0);
                if !proved || clobbered.contains(&register) {
                    caller.remove(register);
                }
            }
            result => result?,
        }
    }

    caller.set(crate::unwind::stack_pointer(target.architecture), cfa.get());

    let Some(return_address) = caller.get(return_register) else {
        return Err(UnwindTermination::Complete);
    };
    caller.set(
        crate::unwind::program_counter(target.architecture),
        crate::unwind::strip_code_address(target, return_address),
    );

    Ok(UnwindStep {
        registers: caller,
        cfa,
        signal_frame: row.signal_frame,
    })
}

pub(super) fn low_register_bits(registers: impl Iterator<Item = DwarfRegister>) -> u64 {
    registers
        .filter(|register| register.number() < 64)
        .fold(0, |bits, register| bits | 1 << register.number())
}

pub(super) fn stub_cfa(
    pushed: u32,
    registers: &RegisterFile,
) -> std::result::Result<VirtualAddress, UnwindTermination> {
    let stack = registers
        .get(crate::unwind::STACK_POINTER)
        .ok_or_else(|| register_unavailable(crate::unwind::STACK_POINTER))?;
    let cfa = (u64::from(pushed) + 1)
        .checked_mul(8)
        .and_then(|bytes| stack.checked_add(bytes))
        .ok_or_else(|| UnwindTermination::InvalidCaller {
            description: "a PLT stub's frame ends past the address space".into(),
        })?;
    Ok(VirtualAddress::new(cfa))
}

pub(super) fn unwind_stub(
    pushed: u32,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    memory: &mut dyn MemoryReader,
) -> std::result::Result<UnwindStep, UnwindTermination> {
    let cfa = stub_cfa(pushed, registers)?;
    let slot = VirtualAddress::new(cfa.get() - 8);
    let return_address = memory
        .read_u64(slot)
        .ok_or(UnwindTermination::MemoryReadFailed { address: slot })?;
    let mut caller = registers.clone();
    for &register in clobbered {
        caller.remove(register);
    }

    caller.set(crate::unwind::PROGRAM_COUNTER, return_address);
    caller.set(crate::unwind::STACK_POINTER, cfa.get());
    Ok(UnwindStep {
        registers: caller,
        cfa,
        signal_frame: false,
    })
}

pub(super) fn cfa_from_rule<'data, S>(
    rule: &CfaRule<usize>,
    registers: &RegisterFile,
    section: &S,
    encoding: Encoding,
    memory: &mut dyn MemoryReader,
) -> std::result::Result<VirtualAddress, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    match rule {
        CfaRule::RegisterAndOffset { register, offset } => {
            let register = DwarfRegister::from(*register);
            let value = registers
                .get(register)
                .ok_or_else(|| register_unavailable(register))?;
            Ok(VirtualAddress::new(
                checked_add(value, *offset).ok_or_else(|| UnwindTermination::InvalidCaller {
                    description: "CFA arithmetic overflow".into(),
                })?,
            ))
        }
        CfaRule::Expression(expression) => {
            match evaluate_unwind_expression(
                expression, section, encoding, registers, memory, None, "CFA",
            )? {
                Evaluated::Address(address) => Ok(VirtualAddress::new(address)),
                Evaluated::Value(_) => Err(UnwindTermination::UnsupportedUnwindInfo {
                    feature: "CFA expression: non-address result".into(),
                }),
            }
        }
    }
}

pub(super) const MAX_UNWIND_EXPRESSION_ITERATIONS: u32 = 10_000;

pub(super) enum Evaluated {
    Address(u64),
    Value(u64),
}

pub(super) fn evaluate_unwind_expression<'data, S>(
    expression: &UnwindExpression<usize>,
    section: &S,
    encoding: Encoding,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
    initial: Option<u64>,
    rule: &str,
) -> std::result::Result<Evaluated, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let unsupported = |feature: &str| UnwindTermination::UnsupportedUnwindInfo {
        feature: format!("{rule} expression: {feature}").into(),
    };

    let corrupt = |error: gimli::Error| UnwindTermination::CorruptUnwindInfo {
        description: format!("{rule} expression: {error}").into(),
    };

    let expression = expression.get(section).map_err(corrupt)?;
    let mut evaluation = expression.evaluation(encoding);
    evaluation.set_max_iterations(MAX_UNWIND_EXPRESSION_ITERATIONS);
    if let Some(initial) = initial {
        evaluation.set_initial_value(initial);
    }

    let mut result = evaluation.evaluate().map_err(corrupt)?;

    loop {
        result = match result {
            EvaluationResult::Complete => break,
            EvaluationResult::RequiresRegister { register, .. } => {
                let register = DwarfRegister::from(register);
                let value = registers
                    .get(register)
                    .ok_or_else(|| register_unavailable(register))?;
                evaluation
                    .resume_with_register(Value::Generic(value))
                    .map_err(corrupt)?
            }
            EvaluationResult::RequiresMemory { space: Some(_), .. } => {
                return Err(unsupported("non-default memory address space"));
            }
            EvaluationResult::RequiresMemory { address, size, .. } => {
                if size == 0 || u32::from(size) > 8 {
                    return Err(unsupported("unsupported memory operand size"));
                }

                let address = VirtualAddress::new(address);
                let word = memory
                    .read_u64(address)
                    .ok_or(UnwindTermination::MemoryReadFailed { address })?;
                let bits = u32::from(size) * 8;
                let value = if bits == 64 {
                    word
                } else {
                    word & ((1 << bits) - 1)
                };

                evaluation
                    .resume_with_memory(Value::Generic(value))
                    .map_err(corrupt)?
            }
            EvaluationResult::RequiresFrameBase => return Err(unsupported("frame base")),
            EvaluationResult::RequiresTls(_) => return Err(unsupported("TLS")),
            EvaluationResult::RequiresCallFrameCfa => {
                return Err(unsupported("recursive CFA"));
            }
            _ => return Err(unsupported("unsupported expression operation")),
        };
    }

    let pieces = evaluation.result();
    let [piece] = pieces.as_slice() else {
        return Err(unsupported("compound location"));
    };

    match piece.location {
        Location::Address { address } => Ok(Evaluated::Address(address)),
        Location::Value {
            value: Value::Generic(value),
        } => Ok(Evaluated::Value(value)),
        _ => Err(unsupported(
            "a result that is neither an address nor a word",
        )),
    }
}

pub(super) struct RuleContext<'a, S> {
    pub(super) current: &'a RegisterFile,
    pub(super) cfa: VirtualAddress,
    pub(super) section: &'a S,
    pub(super) encoding: Encoding,
}

impl<'data, S: UnwindSection<Reader<'data>>> RuleContext<'_, S> {
    pub(super) fn apply(
        &self,
        caller: &mut RegisterFile,
        memory: &mut dyn MemoryReader,
        register: DwarfRegister,
        rule: &RegisterRule<usize>,
    ) -> std::result::Result<(), UnwindTermination> {
        let cfa = self.cfa;
        let value = match rule {
            RegisterRule::Undefined => {
                caller.remove(register);
                return Ok(());
            }
            RegisterRule::SameValue => self
                .current
                .get(register)
                .ok_or_else(|| register_unavailable(register))?,
            RegisterRule::Offset(offset) => {
                let address =
                    VirtualAddress::new(checked_add(cfa.get(), *offset).ok_or_else(|| {
                        UnwindTermination::InvalidCaller {
                            description: "saved-register address overflow".into(),
                        }
                    })?);
                memory
                    .read_u64(address)
                    .ok_or(UnwindTermination::MemoryReadFailed { address })?
            }
            RegisterRule::ValOffset(offset) => {
                checked_add(cfa.get(), *offset).ok_or_else(|| UnwindTermination::InvalidCaller {
                    description: "register value overflow".into(),
                })?
            }
            RegisterRule::Register(source) => self
                .current
                .get(DwarfRegister::from(*source))
                .ok_or_else(|| register_unavailable(DwarfRegister::from(*source)))?,
            RegisterRule::Constant(value) => *value,
            RegisterRule::Expression(expression) => match self.evaluate(expression, memory)? {
                Evaluated::Address(address) => {
                    let address = VirtualAddress::new(address);
                    memory
                        .read_u64(address)
                        .ok_or(UnwindTermination::MemoryReadFailed { address })?
                }
                Evaluated::Value(_) => {
                    return Err(UnwindTermination::CorruptUnwindInfo {
                        description: "register expression: a value where a saved \
                                          register's address belongs"
                            .into(),
                    });
                }
            },
            RegisterRule::ValExpression(expression) => match self.evaluate(expression, memory)? {
                Evaluated::Address(value) | Evaluated::Value(value) => value,
            },
            RegisterRule::Architectural => {
                if register == crate::unwind::aarch64::RA_SIGN_STATE {
                    caller.set(register, 1);
                    return Ok(());
                }
                return Err(UnwindTermination::UnsupportedUnwindInfo {
                    feature: "architectural register rule".into(),
                });
            }
        };

        caller.set(register, value);
        Ok(())
    }

    fn evaluate(
        &self,
        expression: &UnwindExpression<usize>,
        memory: &mut dyn MemoryReader,
    ) -> std::result::Result<Evaluated, UnwindTermination> {
        evaluate_unwind_expression(
            expression,
            self.section,
            self.encoding,
            self.current,
            memory,
            Some(self.cfa.get()),
            "register",
        )
    }
}

pub(super) fn register_unavailable(register: DwarfRegister) -> UnwindTermination {
    UnwindTermination::RegisterUnavailable {
        register: format!("DWARF register {register}").into(),
    }
}

pub(super) const fn checked_add(value: u64, offset: i64) -> Option<u64> {
    if offset < 0 {
        value.checked_sub(offset.unsigned_abs())
    } else {
        value.checked_add(offset.unsigned_abs())
    }
}

pub(super) fn cfi_error(error: gimli::Error, address: ImageAddress) -> UnwindTermination {
    if error == gimli::Error::NoUnwindInfoForAddress {
        UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address.get()),
        }
    } else {
        UnwindTermination::CorruptUnwindInfo {
            description: error.to_string().into(),
        }
    }
}
