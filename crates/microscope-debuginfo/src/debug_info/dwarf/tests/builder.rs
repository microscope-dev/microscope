use std::path::Path;

use gimli::write::{
    Address, AttributeValue, DebugInfoRef, Dwarf as WriteDwarf, EndianVec, Expression, LineProgram,
    Range, RangeList, Sections, Unit, UnitEntryId, UnitId,
};
use gimli::{Encoding, Format, LittleEndian};

pub(in crate::debug_info::dwarf) struct DwarfBuilder {
    dwarf: WriteDwarf,
    encoding: Encoding,
}

pub(in crate::debug_info::dwarf) struct UnitBuilder<'a> {
    unit: &'a mut Unit,
}

impl DwarfBuilder {
    pub(in crate::debug_info::dwarf) fn new(version: u16) -> Self {
        Self {
            dwarf: WriteDwarf::new(),
            encoding: Encoding {
                format: Format::Dwarf32,
                version,
                address_size: 8,
            },
        }
    }

    pub(in crate::debug_info::dwarf) fn single(
        version: u16,
        language: gimli::DwLang,
        name: Option<&str>,
        build: impl FnOnce(&mut UnitBuilder<'_>),
    ) -> Self {
        let mut builder = Self::new(version);
        let id = builder.add_unit(Some(language), name);
        build(&mut builder.unit_mut(id));
        builder
    }

    pub(in crate::debug_info::dwarf) fn add_unit(
        &mut self,
        language: Option<gimli::DwLang>,
        name: Option<&str>,
    ) -> UnitId {
        let id = self
            .dwarf
            .units
            .add(Unit::new(self.encoding, LineProgram::none()));
        let mut unit = self.unit_mut(id);
        let root = unit.root();
        if let Some(name) = name {
            unit.set_name(root, name);
        }
        if let Some(language) = language {
            unit.set_language(language);
        }
        id
    }

    pub(in crate::debug_info::dwarf) fn add_unit_with_lines(
        &mut self,
        program: LineProgram,
    ) -> UnitId {
        self.dwarf.units.add(Unit::new(self.encoding, program))
    }

    pub(in crate::debug_info::dwarf) fn unit_mut(&mut self, id: UnitId) -> UnitBuilder<'_> {
        UnitBuilder {
            unit: self.dwarf.units.get_mut(id),
        }
    }

    pub(in crate::debug_info::dwarf) fn write_sections(
        &mut self,
    ) -> Sections<EndianVec<LittleEndian>> {
        let mut sections = Sections::new(EndianVec::new(LittleEndian));
        self.dwarf.write(&mut sections).expect("write test DWARF");
        sections
    }

    pub(in crate::debug_info::dwarf) fn read_sections(&mut self) -> gimli::DwarfSections<Vec<u8>> {
        let sections = self.write_sections();
        gimli::DwarfSections::load(|id| {
            Ok::<_, gimli::Error>(
                sections
                    .get(id)
                    .map_or_else(Vec::new, |sec| sec.slice().to_vec()),
            )
        })
        .expect("load test DWARF sections")
    }

    pub(in crate::debug_info::dwarf) fn into_elf(mut self, address: u64, size: usize) -> Vec<u8> {
        let sections = self.write_sections();
        elf_with_dwarf(address, size, &sections)
    }

    pub(in crate::debug_info::dwarf) fn load_static(&mut self) -> crate::debug_info::DebugInfo {
        use object::write::Object;

        let sections = self.write_sections();
        let mut elf = Object::new(
            object::BinaryFormat::Elf,
            object::Architecture::X86_64,
            object::Endianness::Little,
        );
        let data = elf.add_section(Vec::new(), b".data".to_vec(), object::SectionKind::Data);
        elf.append_section_data(data, &[0; 0x20], 8);
        let text = elf.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
        elf.append_section_data(text, &[0xc3; 0x20], 16);
        sections
            .for_each(|id, section| -> std::result::Result<(), ()> {
                if !section.slice().is_empty() {
                    let debug = elf.add_section(
                        Vec::new(),
                        id.name().as_bytes().to_vec(),
                        object::SectionKind::Debug,
                    );
                    elf.append_section_data(debug, section.slice(), 1);
                }
                Ok(())
            })
            .expect("add the DWARF sections");
        let bytes = elf.write().expect("write the test object");

        crate::debug_info::load_program_static(
            Path::new("test.o"),
            &bytes,
            &crate::debug_info::DebugFileSearch::default(),
        )
        .expect("load the test object")
    }
}

impl UnitBuilder<'_> {
    pub(in crate::debug_info::dwarf) fn root(&self) -> UnitEntryId {
        self.unit.root()
    }

    pub(in crate::debug_info::dwarf) fn raw(&mut self) -> &mut Unit {
        self.unit
    }

    pub(in crate::debug_info::dwarf) fn set_language(&mut self, language: gimli::DwLang) {
        let root = self.root();
        self.unit
            .get_mut(root)
            .set(gimli::DW_AT_language, AttributeValue::Language(language));
    }

    pub(in crate::debug_info::dwarf) fn set_name(&mut self, id: UnitEntryId, name: &str) {
        self.unit.get_mut(id).set(
            gimli::DW_AT_name,
            AttributeValue::String(name.as_bytes().to_vec()),
        );
    }

    pub(in crate::debug_info::dwarf) fn set_pc_range(
        &mut self,
        id: UnitEntryId,
        low: u64,
        len: u64,
    ) {
        let entry = self.unit.get_mut(id);
        entry.set(
            gimli::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(low)),
        );
        entry.set(gimli::DW_AT_high_pc, AttributeValue::Udata(len));
    }

    pub(in crate::debug_info::dwarf) fn set_ranges(
        &mut self,
        id: UnitEntryId,
        ranges: &[(u64, u64)],
    ) {
        let list = self.unit.ranges.add(RangeList(
            ranges
                .iter()
                .map(|&(begin, length)| Range::StartLength {
                    begin: Address::Constant(begin),
                    length,
                })
                .collect(),
        ));
        self.unit
            .get_mut(id)
            .set(gimli::DW_AT_ranges, AttributeValue::RangeListRef(list));
    }

    pub(in crate::debug_info::dwarf) fn set_sibling(&mut self, id: UnitEntryId) {
        self.unit.get_mut(id).set_sibling(true);
    }

    pub(in crate::debug_info::dwarf) fn subprogram(
        &mut self,
        parent: UnitEntryId,
        name: Option<&str>,
        range: Option<(u64, u64)>,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_subprogram);
        if let Some(name) = name {
            self.set_name(id, name);
        }
        if let Some((low, len)) = range {
            self.set_pc_range(id, low, len);
        }
        id
    }

    pub(in crate::debug_info::dwarf) fn inlined(
        &mut self,
        parent: UnitEntryId,
        name: &str,
        low: u64,
        len: u64,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_inlined_subroutine);
        self.set_name(id, name);
        self.set_pc_range(id, low, len);
        id
    }

    pub(in crate::debug_info::dwarf) fn base_type(
        &mut self,
        parent: UnitEntryId,
        name: Option<&str>,
        encoding: gimli::DwAte,
        byte_size: u64,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_base_type);
        let entry = self.unit.get_mut(id);
        if let Some(name) = name {
            entry.set(
                gimli::DW_AT_name,
                AttributeValue::String(name.as_bytes().to_vec()),
            );
        }
        entry.set(gimli::DW_AT_encoding, AttributeValue::Encoding(encoding));
        entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(byte_size));
        id
    }

    pub(in crate::debug_info::dwarf) fn pointer_type(
        &mut self,
        parent: UnitEntryId,
        name: Option<&str>,
        target: Option<UnitEntryId>,
        byte_size: u64,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_pointer_type);
        let entry = self.unit.get_mut(id);
        if let Some(name) = name {
            entry.set(
                gimli::DW_AT_name,
                AttributeValue::String(name.as_bytes().to_vec()),
            );
        }
        if let Some(target) = target {
            entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(target));
        }
        entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(byte_size));
        id
    }

    pub(in crate::debug_info::dwarf) fn typedef(
        &mut self,
        parent: UnitEntryId,
        name: &str,
        target: UnitEntryId,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_typedef);
        let entry = self.unit.get_mut(id);
        entry.set(
            gimli::DW_AT_name,
            AttributeValue::String(name.as_bytes().to_vec()),
        );
        entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(target));
        id
    }

    pub(in crate::debug_info::dwarf) fn populate_struct(
        &mut self,
        id: UnitEntryId,
        name: &str,
        byte_size: u64,
        members: &[(&str, UnitEntryId, u64)],
    ) {
        let entry = self.unit.get_mut(id);
        entry.set(
            gimli::DW_AT_name,
            AttributeValue::String(name.as_bytes().to_vec()),
        );
        entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(byte_size));
        for &(member, ty, offset) in members {
            let die = self.unit.add(id, gimli::DW_TAG_member);
            let entry = self.unit.get_mut(die);
            entry.set(
                gimli::DW_AT_name,
                AttributeValue::String(member.as_bytes().to_vec()),
            );
            entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(ty));
            entry.set(
                gimli::DW_AT_data_member_location,
                AttributeValue::Udata(offset),
            );
        }
    }

    pub(in crate::debug_info::dwarf) fn variable(
        &mut self,
        parent: UnitEntryId,
        name: Option<&str>,
        ty: UnitEntryId,
        addr: Option<u64>,
        external: bool,
        artificial: bool,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_variable);
        let entry = self.unit.get_mut(id);
        if let Some(name) = name {
            entry.set(
                gimli::DW_AT_name,
                AttributeValue::String(name.as_bytes().to_vec()),
            );
        }
        entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(ty));
        if external {
            entry.set(gimli::DW_AT_external, AttributeValue::Flag(true));
        }
        if artificial {
            entry.set(gimli::DW_AT_artificial, AttributeValue::Flag(true));
        }
        if let Some(addr) = addr {
            let mut location = Expression::new();
            location.op_addr(Address::Constant(addr));
            entry.set(gimli::DW_AT_location, AttributeValue::Exprloc(location));
        }
        id
    }

    pub(in crate::debug_info::dwarf) fn formal_param(
        &mut self,
        parent: UnitEntryId,
        name: Option<&str>,
        ty: Option<UnitEntryId>,
        result_param: bool,
    ) -> UnitEntryId {
        let id = self.unit.add(parent, gimli::DW_TAG_formal_parameter);
        let entry = self.unit.get_mut(id);
        if let Some(name) = name {
            entry.set(
                gimli::DW_AT_name,
                AttributeValue::String(name.as_bytes().to_vec()),
            );
        }
        if let Some(ty) = ty {
            entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(ty));
        }
        if result_param {
            entry.set(gimli::DW_AT_variable_parameter, AttributeValue::Flag(true));
        }
        id
    }

    pub(in crate::debug_info::dwarf) fn set_abstract_origin(
        &mut self,
        id: UnitEntryId,
        origin: UnitEntryId,
    ) {
        self.unit.get_mut(id).set(
            gimli::DW_AT_abstract_origin,
            AttributeValue::UnitRef(origin),
        );
    }

    pub(in crate::debug_info::dwarf) fn set_cross_cu_origin(
        &mut self,
        id: UnitEntryId,
        cu: UnitId,
        origin: UnitEntryId,
    ) {
        self.unit.get_mut(id).set(
            gimli::DW_AT_abstract_origin,
            AttributeValue::DebugInfoRef(DebugInfoRef::Entry(cu, origin)),
        );
    }
}

pub(in crate::debug_info::dwarf) fn elf_with_dwarf(
    address: u64,
    size: usize,
    sections: &Sections<EndianVec<LittleEndian>>,
) -> Vec<u8> {
    let mut debug = Vec::new();
    sections
        .for_each(|id, data| {
            if !data.slice().is_empty() {
                debug.push((id.name(), data.slice().to_vec(), 0));
            }
            Ok::<_, gimli::Error>(())
        })
        .expect("the sections");

    elf_with_sections(address, size, &debug)
}

pub(in crate::debug_info::dwarf) fn elf_with_sections(
    address: u64,
    size: usize,
    debug: &[(&str, Vec<u8>, u64)],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = object::write::elf::Writer::new(object::Endianness::Little, true, &mut bytes);
    let text = writer.add_section_name(b".text");
    let names: Vec<_> = debug
        .iter()
        .map(|(name, ..)| writer.add_section_name(name.as_bytes()))
        .collect();
    writer.reserve_file_header();
    writer.reserve_null_section_index();
    writer.reserve_section_index();
    for _ in debug {
        writer.reserve_section_index();
    }
    let code = writer.reserve(size, 16);
    let offsets: Vec<_> = debug
        .iter()
        .map(|(_, data, _)| writer.reserve(data.len(), 1))
        .collect();
    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    writer
        .write_file_header(&object::write::elf::FileHeader {
            os_abi: 0,
            abi_version: 0,
            e_type: object::elf::ET_DYN,
            e_machine: object::elf::EM_X86_64,
            e_entry: 0,
            e_flags: 0,
        })
        .expect("a header");
    writer.write_align(16);
    writer.write(&vec![0xc3; size]);
    for (_, data, _) in debug {
        writer.write(data);
    }
    writer.write_shstrtab();
    writer.write_null_section_header();
    writer.write_section_header(&object::write::elf::SectionHeader {
        name: Some(text),
        sh_type: object::elf::SHT_PROGBITS,
        sh_flags: u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR),
        sh_addr: address,
        sh_offset: code as u64,
        sh_size: size as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 16,
        sh_entsize: 0,
    });
    for ((name, (_, data, sh_flags)), offset) in names.into_iter().zip(debug).zip(offsets) {
        writer.write_section_header(&object::write::elf::SectionHeader {
            name: Some(name),
            sh_type: object::elf::SHT_PROGBITS,
            sh_flags: *sh_flags,
            sh_addr: 0,
            sh_offset: offset as u64,
            sh_size: data.len() as u64,
            sh_link: 0,
            sh_info: 0,
            sh_addralign: 1,
            sh_entsize: 0,
        });
    }
    writer.write_shstrtab_section_header();
    bytes
}
