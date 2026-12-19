use super::*;

pub(in crate::debug_info) fn is_executable<'data, R: object::ReadRef<'data>>(
    elf: &object::read::elf::ElfFile64<'data, object::Endianness, R>,
) -> bool {
    let endian = elf.endian();
    if elf.elf_header().e_type(endian) == elf::ET_EXEC
        || elf
            .elf_program_headers()
            .iter()
            .any(|header| header.p_type(endian) == elf::PT_INTERP)
    {
        return true;
    }

    elf.elf_section_table()
        .dynamic(endian, elf.data())
        .ok()
        .flatten()
        .is_some_and(|(entries, _)| {
            entries.iter().any(|entry| {
                entry.d_tag(endian) == elf::DT_FLAGS_1
                    && entry.d_val(endian) & u64::from(elf::DF_1_PIE) != 0
            })
        })
}

pub(super) fn collect_embedded<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    section: &object::Section<'data, '_, R>,
    sections: &ImageSections<'_>,
    raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
) -> EmbeddedSymbolTable {
    let data = match section
        .data()
        .map_err(|error| Arc::from(format!("the section is unreadable: {error}")))
        .and_then(|compressed| decompress(compressed, EMBEDDED_TABLE_LIMIT))
    {
        Ok(data) => data,
        Err(reason) => return EmbeddedSymbolTable::Unusable { reason },
    };

    match object::File::parse(data.as_slice()) {
        Ok(embedded) if embedded.architecture() == object.architecture() => {
            collect(&embedded, embedded.symbols(), sections, false, raw);
            EmbeddedSymbolTable::Loaded
        }
        Ok(_) => unusable("the embedded object targets another architecture"),
        Err(error) => unusable(&format!("the embedded object is malformed: {error}")),
    }
}

fn unusable(reason: &str) -> EmbeddedSymbolTable {
    EmbeddedSymbolTable::Unusable {
        reason: reason.into(),
    }
}

#[must_use]
pub fn has_thread_local_storage(object: &object::File<'_>) -> bool {
    fn any_tls<Elf: FileHeader>(file: &ElfFile<'_, Elf>) -> bool {
        let endian = file.endian();
        file.elf_program_headers().iter().any(|segment| {
            segment.p_type(endian) == elf::PT_TLS && segment.p_memsz(endian).into() != 0
        })
    }

    match object {
        object::File::Elf32(file) => any_tls(file),
        object::File::Elf64(file) => any_tls(file),
        object::File::MachO32(_) | object::File::MachO64(_) => {
            crate::debug_info::macho::has_thread_local_storage(object)
        }
        _ => false,
    }
}

#[must_use]
pub fn load_sections(object: &object::File<'_>) -> Vec<SectionInfo> {
    let mut sections = object
        .sections()
        .filter_map(|section| {
            let (executable, writable) = match section.flags() {
                SectionFlags::Elf { sh_flags } => {
                    if sh_flags & u64::from(elf::SHF_ALLOC) == 0
                        || section.kind() == object::SectionKind::UninitializedTls
                    {
                        return None;
                    }
                    (
                        sh_flags & u64::from(elf::SHF_EXECINSTR) != 0,
                        sh_flags & u64::from(elf::SHF_WRITE) != 0,
                    )
                }
                SectionFlags::MachO { flags } => {
                    if matches!(
                        section.kind(),
                        SectionKind::Debug
                            | SectionKind::Metadata
                            | SectionKind::UninitializedTls
                            | SectionKind::Tls
                    ) || section
                        .segment_name_bytes()
                        .ok()
                        .flatten()
                        .is_some_and(|seg| seg == b"__PAGEZERO" || seg == b"__DWARF")
                    {
                        return None;
                    }
                    (
                        crate::debug_info::macho::is_code_section_flags(flags)
                            || section.kind() == SectionKind::Text,
                        crate::debug_info::macho::is_section_writable(object, &section),
                    )
                }
                _ => return None,
            };

            let start = section.address();
            let end = start.checked_add(section.size())?;
            let name = String::from_utf8_lossy(section.name_bytes().ok()?).into_owned();
            (start < end).then_some((start, end, name, executable, writable))
        })
        .collect::<Vec<_>>();
    sections.sort();

    sections
        .into_iter()
        .zip(0..=u32::MAX)
        .map(
            |((start, end, name, executable, writable), index)| SectionInfo {
                id: SectionId::new(index),
                name: name.into(),
                range: AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(end),
                },
                executable,
                writable,
            },
        )
        .collect()
}

pub(super) struct ImageSections<'data> {
    pub(super) code: Vec<ImageSection<'data>>,
    pub(super) storage: Vec<ImageSection<'data>>,
}

pub(in crate::debug_info) fn executable_ranges<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Vec<AddressRange<ImageAddress>> {
    let range = |start: u64, size: u64| {
        Some(AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(start.checked_add(size)?),
        })
    };

    let sections = image_sections(object, SectionFilter::Code)
        .into_iter()
        .filter_map(|section| range(section.start, section.end - section.start))
        .collect::<Vec<_>>();
    if !sections.is_empty() {
        return sections;
    }

    object
        .segments()
        .filter(|segment| match segment.flags() {
            SegmentFlags::Elf { p_flags } => p_flags & elf::PF_X != 0,
            SegmentFlags::MachO { initprot, .. } => initprot & object::macho::VM_PROT_EXECUTE != 0,
            _ => false,
        })
        .filter_map(|segment| range(segment.address(), segment.size()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionFilter {
    Code,
    Storage,
}

pub(super) const fn is_code(flags: u64) -> bool {
    let required = elf::SHF_ALLOC as u64 | elf::SHF_EXECINSTR as u64;
    flags & required == required
}

pub(super) const fn holds_storage(flags: u64) -> bool {
    flags & elf::SHF_ALLOC as u64 != 0 && flags & elf::SHF_TLS as u64 == 0
}

pub(super) fn image_sections<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    filter: SectionFilter,
) -> Vec<ImageSection<'data>> {
    object
        .sections()
        .filter_map(|section| image_section(&section, filter))
        .collect()
}

pub(super) fn image_section<'data>(
    section: &impl ObjectSection<'data>,
    filter: SectionFilter,
) -> Option<ImageSection<'data>> {
    let accepted = match section.flags() {
        SectionFlags::Elf { sh_flags } => match filter {
            SectionFilter::Code => is_code(sh_flags),
            SectionFilter::Storage => holds_storage(sh_flags),
        },
        SectionFlags::MachO { flags } => match filter {
            SectionFilter::Code => {
                crate::debug_info::macho::is_code_section_flags(flags)
                    || section.kind() == SectionKind::Text
            }
            SectionFilter::Storage => {
                !crate::debug_info::macho::is_tls_section_flags(flags)
                    && !matches!(
                        section.kind(),
                        SectionKind::Debug
                            | SectionKind::Metadata
                            | SectionKind::UninitializedTls
                            | SectionKind::Tls
                    )
                    && section
                        .segment_name_bytes()
                        .ok()
                        .flatten()
                        .is_none_or(|seg| {
                            seg != b"__PAGEZERO" && seg != b"__DWARF" && seg != b"__LINKEDIT"
                        })
            }
        },
        _ => return None,
    };

    if !accepted {
        return None;
    }

    let start = section.address();
    Some(ImageSection {
        name: section.name_bytes().ok()?,
        start,
        end: start.checked_add(section.size())?,
    })
}

pub(super) fn classify_symbol<'data, S: ObjectSymbol<'data>>(
    symbol: &S,
) -> Option<(SymbolKind, SymbolBinding, bool)> {
    match symbol.flags() {
        SymbolFlags::Elf { st_info, .. } => {
            let kind = match st_info & 0xf {
                elf::STT_FUNC => SymbolKind::Function,
                elf::STT_GNU_IFUNC => SymbolKind::IndirectFunction,
                elf::STT_OBJECT | elf::STT_COMMON => SymbolKind::Data,
                elf::STT_NOTYPE => SymbolKind::Unknown,
                _ => return None,
            };
            let binding = match st_info >> 4 {
                elf::STB_GLOBAL | elf::STB_GNU_UNIQUE => SymbolBinding::Global,
                elf::STB_WEAK => SymbolBinding::Weak,
                elf::STB_LOCAL => SymbolBinding::Local,
                _ => return None,
            };
            Some((kind, binding, false))
        }
        SymbolFlags::MachO { .. } => {
            let kind = match symbol.kind() {
                object::SymbolKind::Text => SymbolKind::Function,
                object::SymbolKind::Data | object::SymbolKind::Tls => SymbolKind::Data,
                object::SymbolKind::Unknown => SymbolKind::Unknown,
                _ => return None,
            };
            let binding = if symbol.is_weak() {
                SymbolBinding::Weak
            } else if symbol.scope() == object::SymbolScope::Dynamic {
                SymbolBinding::Global
            } else {
                SymbolBinding::Local
            };
            Some((kind, binding, true))
        }
        _ => None,
    }
}

pub(super) fn normalize_symbol_name(name: &[u8], is_macho: bool) -> &[u8] {
    if is_macho {
        crate::debug_info::macho::strip_leading_underscore(name)
    } else {
        name
    }
}

pub(super) fn decompress(compressed: &[u8], limit: usize) -> Result<Vec<u8>, Arc<str>> {
    struct Bounded {
        data: Vec<u8>,
        limit: usize,
    }

    impl io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.data.len().saturating_add(bytes.len()) > self.limit {
                return Err(io::Error::other(format!(
                    "the decompressed table exceeds {} bytes",
                    self.limit
                )));
            }

            self.data.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = Bounded {
        data: Vec::new(),
        limit,
    };

    lzma_rs::xz_decompress(&mut io::BufReader::new(compressed), &mut output)
        .map_err(|error| Arc::from(format!("the section is not a valid xz stream: {error}")))?;
    Ok(output.data)
}

pub(super) fn collect<'data, R: object::ReadRef<'data>, S>(
    source: &object::File<'data, R>,
    symbols: impl Iterator<Item = S>,
    image_sections: &ImageSections<'_>,
    exported: bool,
    raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
) where
    S: ObjectSymbol<'data>,
{
    for symbol in symbols {
        let SymbolSection::Section(index) = symbol.section() else {
            continue;
        };

        let Some((kind, binding, is_macho)) = classify_symbol(&symbol) else {
            continue;
        };

        let Ok(raw_name) = symbol.name_bytes() else {
            continue;
        };
        let name = normalize_symbol_name(raw_name, is_macho);

        if name.is_empty() {
            continue;
        }

        let defining = source.section_by_index(index).ok();
        let names_code = matches!(kind, SymbolKind::Function | SymbolKind::IndirectFunction)
            || (kind == SymbolKind::Unknown && entry_label(name));
        let code_section = names_code
            .then_some(defining.as_ref())
            .flatten()
            .and_then(|section| image_section(section, SectionFilter::Code))
            .filter(|section| image_sections.code.contains(section))
            .map(|section| (section.start, section.end));
        let storage_section = (kind == SymbolKind::Data)
            .then_some(defining.as_ref())
            .flatten()
            .and_then(|section| image_section(section, SectionFilter::Storage))
            .filter(|section| image_sections.storage.contains(section))
            .map(|section| (section.start, section.end));
        let symbol_exported = exported || (is_macho && binding == SymbolBinding::Global);

        let entry = raw
            .entry((Box::from(name), symbol.address()))
            .or_insert_with(|| RawSymbol {
                kind,
                binding,
                exported: symbol_exported,
                size: symbol.size(),
                code_section,
                storage_section,
                unversioned: false,
                versions: Vec::new(),
            });
        entry.exported |= symbol_exported;

        entry.unversioned |= !exported;
    }
}

pub(super) fn collect_versions<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
) {
    let versions = match object {
        object::File::Elf64(elf) => elf
            .elf_section_table()
            .versions(elf.endian(), elf.data())
            .ok()
            .flatten()
            .map(|versions| (elf.endian(), versions)),
        _ => None,
    };

    for symbol in object.dynamic_symbols() {
        let Ok(name) = symbol.name_bytes() else {
            continue;
        };

        let Some(entry) = raw.get_mut(&(Box::from(name), symbol.address())) else {
            continue;
        };

        let version = versions.as_ref().and_then(|(endian, versions)| {
            let index = versions.version_index(*endian, symbol.index());
            if index.is_local() || index.is_global() {
                return None;
            }

            let version = versions.version(index).ok().flatten()?;
            Some((Box::from(version.name()), !index.is_hidden()))
        });

        match version {
            Some(version) => entry.versions.push(version),
            None => entry.unversioned = true,
        }
    }
}

type Spelled = Vec<((Box<[u8]>, u64), RawSymbol)>;

pub(super) fn distinguish_versions(
    raw: BTreeMap<(Box<[u8]>, u64), RawSymbol>,
) -> BTreeMap<(Box<[u8]>, u64), RawSymbol> {
    fn respell(raw: Spelled, default: bool) -> Spelled {
        let next = raw
            .windows(2)
            .map(|pair| matches!(pair, [((left, _), _), ((right, _), _)] if left == right))
            .chain([false])
            .collect::<Vec<_>>();
        let shared = std::iter::once(false)
            .chain(next.iter().copied())
            .zip(&next)
            .map(|(before, after)| before || *after)
            .collect::<Vec<_>>();
        if !shared.contains(&true) {
            return raw;
        }

        let mut spelled = Vec::with_capacity(raw.len());
        for (((name, address), mut symbol), shared) in raw.into_iter().zip(shared) {
            if !shared {
                spelled.push(((name, address), symbol));
                continue;
            }

            let separator: &[u8] = if default { b"@@" } else { b"@" };
            let (respelled, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut symbol.versions)
                .into_iter()
                .partition(|(_, is_default)| *is_default == default);

            for (version, _) in respelled {
                let spelling = [&name[..], separator, &version].concat().into_boxed_slice();
                spelled.push((
                    (spelling, address),
                    RawSymbol {
                        exported: true,
                        unversioned: true,
                        versions: Vec::new(),
                        ..symbol
                    },
                ));
            }

            symbol.versions = kept;
            if symbol.unversioned || !symbol.versions.is_empty() {
                spelled.push(((name, address), symbol));
            }
        }

        spelled.sort_by(|(left, _), (right, _)| left.cmp(right));
        spelled.dedup_by(|(key, later), (kept_key, kept)| {
            if key != kept_key {
                return false;
            }

            kept.exported |= later.exported;
            kept.unversioned |= later.unversioned;
            kept.versions.append(&mut later.versions);
            true
        });
        spelled
    }

    respell(respell(raw.into_iter().collect(), false), true)
        .into_iter()
        .collect()
}

pub(super) fn got_slots<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Vec<GotSlot> {
    if object.architecture() != object::Architecture::X86_64 {
        return Vec::new();
    }

    let mut slots = Vec::new();
    for (slot, relocation) in object.dynamic_relocations().into_iter().flatten() {
        let object::RelocationFlags::Elf { r_type } = relocation.flags() else {
            continue;
        };

        let target = match (r_type, relocation.target()) {
            (
                elf::R_X86_64_JUMP_SLOT | elf::R_X86_64_GLOB_DAT,
                object::RelocationTarget::Symbol(index),
            ) => object
                .dynamic_symbol_table()
                .and_then(|table| table.symbol_by_index(index).ok())
                .filter(|symbol| symbol.kind() != object::SymbolKind::Data)
                .and_then(|symbol| symbol.name().ok())
                .filter(|name| !name.is_empty())
                .map(|name| GotTarget::Import(Arc::from(name))),
            (elf::R_X86_64_IRELATIVE, _) => u64::try_from(relocation.addend())
                .ok()
                .map(|resolver| GotTarget::Indirect(ImageAddress::new(resolver))),
            _ => None,
        };

        if let Some(target) = target {
            slots.push(GotSlot {
                address: ImageAddress::new(slot),
                target,
            });
        }
    }

    slots
}

pub(super) fn collect_plt<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    slots: &[GotSlot],
    raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
) {
    let object::File::Elf64(elf) = object else {
        return;
    };

    let endian = elf.endian();

    let mut resolvers = BTreeMap::<u64, (bool, &[u8])>::new();

    for ((name, address), symbol) in raw.iter() {
        if symbol.kind != SymbolKind::IndirectFunction {
            continue;
        }

        let candidate = (!symbol.exported, &name[..]);
        resolvers
            .entry(*address)
            .and_modify(|best| *best = (*best).min(candidate))
            .or_insert(candidate);
    }

    let targets = slots
        .iter()
        .filter_map(|slot| {
            let name: Box<[u8]> = match &slot.target {
                GotTarget::Import(name) => Box::from(name.as_bytes()),
                GotTarget::Indirect(resolver) => Box::from(resolvers.get(&resolver.get())?.1),
            };

            Some((slot.address.get(), name))
        })
        .collect::<BTreeMap<_, _>>();

    if targets.is_empty() {
        return;
    }

    for section in elf.sections() {
        let Ok(section_name @ (b".plt" | b".plt.sec" | b".plt.got")) = section.name_bytes() else {
            continue;
        };

        let SectionFlags::Elf { sh_flags } = section.flags() else {
            continue;
        };

        if !is_code(sh_flags) {
            continue;
        }

        let Ok(code) = section.data() else {
            continue;
        };

        let start = section.address();
        let declared = section.elf_section_header().sh_entsize(endian);
        let entry_size = match declared {
            8 | 16 => declared,
            _ if section_name == b".plt.got" => 8,
            _ => 16,
        };

        let Ok(entry_bytes) = usize::try_from(entry_size) else {
            continue;
        };

        let Some(end) = start.checked_add(code.len() as u64) else {
            continue;
        };

        for (index, entry) in code.chunks_exact(entry_bytes).enumerate() {
            let address = start + index as u64 * entry_size;
            let Some(name) = got_slot(entry, address).and_then(|slot| targets.get(&slot)) else {
                continue;
            };

            let mut stub = name.to_vec();
            stub.extend_from_slice(b"@plt");
            raw.entry((stub.into(), address)).or_insert(RawSymbol {
                kind: SymbolKind::Function,
                binding: SymbolBinding::Local,
                exported: false,
                size: entry_size,
                code_section: Some((start, end)),
                storage_section: None,
                unversioned: true,
                versions: Vec::new(),
            });
        }
    }
}

pub fn plt_frames(
    object: &object::File<'_>,
    uncovered: impl Fn(ImageAddress) -> bool,
) -> Vec<(AddressRange<ImageAddress>, u32)> {
    const MOST_STUB_INSTRUCTIONS: usize = 4;
    let object::File::Elf64(elf) = object else {
        return Vec::new();
    };

    let endian = elf.endian();
    let sections = || {
        elf.sections().filter_map(move |section| {
            let name @ (b".plt" | b".plt.sec" | b".plt.got") = section.name_bytes().ok()? else {
                return None;
            };

            let code = section.data().ok()?;
            let declared = section.elf_section_header().sh_entsize(endian);
            let entry_size: usize = match declared {
                8 | 16 => declared.try_into().ok()?,
                _ if name == b".plt.got" => 8,
                _ => 16,
            };

            let header = usize::from(name == b".plt");

            section.address().checked_add(code.len() as u64)?;
            Some((section.address(), code, entry_size, header))
        })
    };

    let entries = sections()
        .map(|(_, code, size, _)| code.len() / size)
        .sum::<usize>();
    let mut frames = Vec::new();

    for (start, code, entry_size, header) in sections() {
        for (index, entry) in code.chunks_exact(entry_size).enumerate().skip(header) {
            let address = start + (index * entry_size) as u64;
            if !uncovered(ImageAddress::new(address)) {
                continue;
            }

            if frames.capacity() == 0 {
                frames.reserve_exact(entries * MOST_STUB_INSTRUCTIONS);
            }

            stub_frames(entry, address, &mut frames);
        }
    }

    frames
}

pub(super) fn stub_frames(
    code: &[u8],
    address: u64,
    frames: &mut Vec<(AddressRange<ImageAddress>, u32)>,
) {
    use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};
    let mut decoder = Decoder::with_ip(64, code, address, DecoderOptions::NONE);
    let mut pushed = 0;
    let first = frames.len();
    let mut jumps = false;

    while decoder.can_decode() {
        let instruction = decoder.decode();
        let range = AddressRange {
            start: ImageAddress::new(instruction.ip()),
            end: ImageAddress::new(instruction.next_ip()),
        };

        let words = match instruction.mnemonic() {
            _ if instruction.is_invalid() => break,
            Mnemonic::Endbr64 | Mnemonic::Nop => 0,
            Mnemonic::Mov
                if instruction.op0_kind() == OpKind::Register
                    && instruction.op0_register().full_register() != Register::RSP
                    && matches!(
                        instruction.op1_kind(),
                        OpKind::Immediate8
                            | OpKind::Immediate16
                            | OpKind::Immediate32
                            | OpKind::Immediate64
                            | OpKind::Immediate32to64
                    ) =>
            {
                0
            }

            Mnemonic::Push
                if matches!(
                    instruction.op0_kind(),
                    OpKind::Immediate8to64 | OpKind::Immediate32to64
                ) || instruction.is_ip_rel_memory_operand() =>
            {
                1
            }
            Mnemonic::Jmp if instruction.is_ip_rel_memory_operand() => {
                frames.push((range, pushed));
                jumps = true;
                continue;
            }
            Mnemonic::Jmp if instruction.flow_control() == FlowControl::UnconditionalBranch => {
                frames.push((range, pushed));
                jumps = true;
                break;
            }
            _ => break,
        };

        frames.push((range, pushed));
        pushed += words;
        if pushed > crate::image::unwind::MOST_STUB_PUSHES {
            jumps = false;
            break;
        }
    }

    if !jumps {
        frames.truncate(first);
    }
}

fn got_slot(code: &[u8], address: u64) -> Option<u64> {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
    let mut decoder = Decoder::with_ip(64, code, address, DecoderOptions::NONE);
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if instruction.is_invalid() {
            return None;
        }

        if instruction.mnemonic() == Mnemonic::Jmp
            && instruction.op0_kind() == OpKind::Memory
            && instruction.is_ip_rel_memory_operand()
        {
            return Some(instruction.ip_rel_memory_address());
        }
    }

    None
}

pub(super) fn normalize(
    raw: BTreeMap<(Box<[u8]>, u64), RawSymbol>,
    unwind_functions: &[AddressRange<ImageAddress>],
) -> Vec<SymbolInfo> {
    let code_starts = raw
        .iter()
        .filter(|(_, symbol)| symbol.code_section.is_some())
        .map(|((_, address), _)| *address)
        .collect::<BTreeSet<_>>();
    normalize_with_code_starts(raw, &code_starts, unwind_functions)
}

pub(super) fn normalize_with_code_starts(
    raw: BTreeMap<(Box<[u8]>, u64), RawSymbol>,
    code_starts: &BTreeSet<u64>,
    unwind_functions: &[AddressRange<ImageAddress>],
) -> Vec<SymbolInfo> {
    let mut unwind_ends = BTreeMap::<u64, u64>::new();
    for range in unwind_functions {
        let end = unwind_ends
            .entry(range.start.get())
            .or_insert_with(|| range.end.get());
        *end = (*end).min(range.end.get());
    }

    let mut symbols = raw
        .into_iter()
        .map(|((name, address), symbol)| {
            let spelling = Arc::<str>::from(String::from_utf8_lossy(&name));
            (address, spelling, name, symbol)
        })
        .collect::<Vec<_>>();

    symbols.sort_unstable_by(|left, right| {
        (left.0, &left.1, &left.2).cmp(&(right.0, &right.1, &right.2))
    });

    debug_assert!(
        u32::try_from(symbols.len()).is_ok(),
        "{} symbols",
        symbols.len()
    );

    symbols
        .into_iter()
        .zip(0..=u32::MAX)
        .map(|((address, name, _, symbol), index)| SymbolInfo {
            id: SymbolId::new(index),
            address: ImageAddress::new(address),
            kind: symbol.kind,
            binding: symbol.binding,
            exported: symbol.exported,
            role: crate::debug_info::roles::symbol_role(&name),
            name,
            extent: symbol.code_section.and_then(|section| {
                extent(address, symbol.size, section, code_starts, &unwind_ends)
            }),
            storage: symbol
                .storage_section
                .and_then(|section| storage(address, symbol.size, section)),
        })
        .collect()
}

pub(super) fn entry_label(name: &[u8]) -> bool {
    crate::debug_info::roles::symbol_role(&String::from_utf8_lossy(name))
        == microscope_core::CodeRole::Outermost
}

fn storage(
    address: u64,
    size: u64,
    (section_start, section_end): (u64, u64),
) -> Option<AddressRange<ImageAddress>> {
    let end = address.checked_add(size)?;
    (section_start <= address && address < section_end && end <= section_end).then_some(
        AddressRange {
            start: ImageAddress::new(address),
            end: ImageAddress::new(end),
        },
    )
}

fn extent(
    address: u64,
    size: u64,
    (section_start, section_end): (u64, u64),
    code_starts: &BTreeSet<u64>,
    unwind_ends: &BTreeMap<u64, u64>,
) -> Option<SymbolExtent> {
    if address < section_start || address >= section_end {
        return None;
    }

    let (end, provenance) = if size == 0 {
        let after = address.checked_add(1)?;
        let mut end = section_end;
        end = end.min(code_starts.range(after..).next().copied().unwrap_or(end));
        end = end.min(
            unwind_ends
                .range(after..)
                .next()
                .map_or(end, |(start, _)| *start),
        );
        end = end.min(unwind_ends.get(&address).copied().unwrap_or(end));
        (end, SymbolExtentProvenance::Inferred)
    } else {
        let end = address.checked_add(size)?;
        if end > section_end {
            return None;
        }

        (end, SymbolExtentProvenance::Declared)
    };

    (address < end).then(|| SymbolExtent {
        range: AddressRange {
            start: ImageAddress::new(address),
            end: ImageAddress::new(end),
        },
        provenance,
    })
}
