use super::*;
use crate::debug_info::{EntryParameter, VariableRegister, VariableRuntimeError};
use crate::image::variables::{DataObject, Function, Metadata, MetadataAbsence, Variables};
use microscope_core::{
    Accessibility, AddressRange, BaseType, ModuleImageId, RecordKind, RecordMember,
    RegisterDescriptor, RegisterId, TargetDescription, TypeInfo, TypeReference,
    VariableUnavailableReason,
};
use std::collections::BTreeMap;

struct FakeRuntime {
    regs: BTreeMap<u16, Vec<u8>>,
    mem: BTreeMap<u64, Vec<u8>>,
}

impl VariableRuntime for FakeRuntime {
    fn register(
        &mut self,
        register: DwarfRegister,
    ) -> std::result::Result<VariableRegister, VariableRuntimeError> {
        self.regs
            .get(&register.number())
            .map(|b| VariableRegister {
                descriptor: RegisterDescriptor {
                    id: RegisterId::new(u32::from(register.number())),
                    name: format!("r{}", register.number()).into(),
                    bits: u16::try_from(b.len() * 8).unwrap_or(64),
                    role: None,
                },
                bytes: Arc::from(b.as_slice()),
            })
            .ok_or_else(|| {
                VariableRuntimeError::Unavailable(VariableUnavailableReason::RegisterUnavailable(
                    register.number().to_string().into(),
                ))
            })
    }

    fn call_frame_cfa(&self) -> std::result::Result<VirtualAddress, VariableRuntimeError> {
        Ok(VirtualAddress::new(0x1_6fff_0000))
    }

    fn tls_address(
        &mut self,
        _offset: u64,
    ) -> std::result::Result<VirtualAddress, VariableUnavailableReason> {
        Err(microscope_core::UnsupportedVariableFeature::Tls.into())
    }

    fn relocate(&self, address: ImageAddress) -> std::result::Result<VirtualAddress, Arc<str>> {
        Ok(VirtualAddress::new(address.get()))
    }

    fn image_address(&self, address: VirtualAddress) -> Option<ImageAddress> {
        Some(ImageAddress::new(address.get()))
    }

    fn read_memory(
        &mut self,
        address: VirtualAddress,
        size: usize,
    ) -> std::result::Result<Arc<[u8]>, VariableRuntimeError> {
        self.mem
            .get(&address.get())
            .and_then(|b| b.get(..size))
            .map(Arc::from)
            .ok_or_else(|| VariableRuntimeError::Fatal("unreadable test memory".into()))
    }

    fn entry_value(
        &mut self,
        _parameter: EntryParameter,
        _budget: &mut InspectionBudget,
    ) -> std::result::Result<u64, VariableRuntimeError> {
        Err(VariableRuntimeError::Unavailable(
            VariableUnavailableReason::EntryValue(
                microscope_core::EntryValueUnavailableReason::NoCaller,
            ),
        ))
    }
}

fn type_ref(id: u32) -> TypeReference {
    TypeReference {
        image: ModuleImageId::new(1),
        id: TypeId::new(id),
    }
}

fn base_node(id: u32, name: &str, encoding: BaseTypeEncoding, size: u64) -> TypeNode {
    TypeNode::Resolved(TypeInfo {
        reference: type_ref(id),
        name: name.into(),
        byte_size: Some(size),
        kind: TypeKind::Base(BaseType {
            name: name.into(),
            base_name: name.into(),
            encoding,
            byte_size: size,
            bit_size: None,
        }),
        identity: None,
    })
}

fn field(name: &str, ty: u32, offset: u64) -> RecordMember {
    RecordMember {
        name: Some(name.into()),
        type_ref: type_ref(ty),
        layout: RecordMemberLayout::ByteOffset(offset),
        accessibility: Accessibility::Public,
        artificial: false,
        declaration: None,
        embedded: false,
    }
}

fn build_arm64_info(
    types: &[TypeNode],
    functions: Vec<Function>,
    objects: Vec<DataObject>,
) -> DwarfVariableInfo {
    let mut builder = crate::image::Builder::new(TargetDescription::AARCH64_MACOS);
    let mut strings = crate::image::StringsBuilder::default();
    let classes: Vec<u32> = (0..u32::try_from(types.len()).unwrap()).collect();
    crate::image::types::add_to(
        &mut builder,
        &mut strings,
        &crate::image::types::Types {
            nodes: types,
            classes: &classes,
        },
    )
    .expect("types");
    let vars = Variables {
        functions,
        objects: objects.into(),
        ..Default::default()
    };
    crate::image::facts::add_to(
        &mut builder,
        &mut strings,
        &crate::image::facts::Facts {
            address_range: AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x4000),
            },
            symbol_sources: &microscope_core::SymbolTableSources::default(),
            thread_local_storage: false,
            thread_locals: &BTreeMap::new(),
            debug_file: None,
            debug_information: &microscope_core::DebugInformation::default(),
            locals_left_out: None,
        },
    )
    .expect("facts");
    crate::image::variables::add_to(&mut builder, &mut strings, vars).expect("variables");
    builder.bytes(crate::image::TableKind::Strings, strings.into_bytes());
    let image = builder.seal(crate::image::Limits::default()).expect("seal");
    let module = crate::ModuleImage::bind(
        &crate::model::Binding {
            path: std::path::PathBuf::from("/test/arm64").into(),
            debug_path: None,
            id: ModuleImageId::new(1),
        },
        Arc::new(image),
    )
    .expect("bind");
    DwarfVariableInfo::new(&module)
}

fn ret_bytes(located: &Located) -> &[u8] {
    let ValueStorage::Bytes {
        raw, start, end, ..
    } = &located.storage
    else {
        panic!("expected bytes storage");
    };
    &raw[*start..*end]
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies scalar, HFA, mixed small struct, and indirect AAPCS64 return rules together"
)]
fn aapcs64_returns_scalars_hfa_mixed_small_and_indirect() {
    let i64_ty = base_node(0, "int64_t", BaseTypeEncoding::Signed, 8);
    let f64_ty = base_node(1, "double", BaseTypeEncoding::Floating, 8);
    // 24-byte HFA: struct Vec3 { double x, y, z; } -> v0, v1, v2
    let hfa_ty = TypeNode::Resolved(TypeInfo {
        reference: type_ref(2),
        name: "Vec3".into(),
        byte_size: Some(24),
        kind: TypeKind::Record {
            kind: RecordKind::Struct,
            members: vec![field("x", 1, 0), field("y", 1, 8), field("z", 1, 16)].into(),
            bases: vec![].into(),
            incomplete: false,
        },
        identity: None,
    });
    // 16-byte mixed struct: struct Mixed { int64_t a; double b; } -> x0, x1 (NOT v0!)
    let mixed_ty = TypeNode::Resolved(TypeInfo {
        reference: type_ref(3),
        name: "Mixed".into(),
        byte_size: Some(16),
        kind: TypeKind::Record {
            kind: RecordKind::Struct,
            members: vec![field("a", 0, 0), field("b", 1, 8)].into(),
            bases: vec![].into(),
            incomplete: false,
        },
        identity: None,
    });
    // 24-byte non-HFA struct: struct Big { int64_t a, b, c; } -> indirect via x8
    let big_ty = TypeNode::Resolved(TypeInfo {
        reference: type_ref(4),
        name: "Big".into(),
        byte_size: Some(24),
        kind: TypeKind::Record {
            kind: RecordKind::Struct,
            members: vec![field("a", 0, 0), field("b", 0, 8), field("c", 0, 16)].into(),
            bases: vec![].into(),
            incomplete: false,
        },
        identity: None,
    });

    let make_fn = |start: u64, ty: u32| Function {
        ranges: vec![AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(start + 0x10),
        }]
        .into(),
        objects: vec![],
        name: Some(format!("fn_{ty}").into()),
        captures: Ok(vec![]),
        returns: Some(ReturnConvention::Aapcs64(Box::new(SystemV {
            name: "returned".into(),
            ty: TypeResolution::Resolved(TypeId::new(ty)),
            language: SourceLanguage::C,
            rewritten: false,
        }))),
    };

    let info = build_arm64_info(
        &[i64_ty, f64_ty, hfa_ty, mixed_ty, big_ty],
        vec![
            make_fn(0x1000, 0),
            make_fn(0x1100, 1),
            make_fn(0x1200, 2),
            make_fn(0x1300, 3),
            make_fn(0x1400, 4),
        ],
        vec![],
    );

    let indirect_buf = 0x1_6fff_4000_u64;
    let mut regs = BTreeMap::new();
    regs.insert(0, 42_i64.to_le_bytes().to_vec());
    regs.insert(1, 99.5_f64.to_le_bytes().to_vec());
    regs.insert(8, indirect_buf.to_le_bytes().to_vec());
    regs.insert(64, 1.5_f64.to_le_bytes().to_vec());
    regs.insert(65, 2.5_f64.to_le_bytes().to_vec());
    regs.insert(66, 3.5_f64.to_le_bytes().to_vec());

    let mut big_bytes = Vec::new();
    big_bytes.extend_from_slice(&10_i64.to_le_bytes());
    big_bytes.extend_from_slice(&20_i64.to_le_bytes());
    big_bytes.extend_from_slice(&30_i64.to_le_bytes());
    let mut mem = BTreeMap::new();
    mem.insert(indirect_buf, big_bytes.clone());

    let mut rt = FakeRuntime { regs, mem };
    let mut budget = InspectionBudget::default();

    // Scalar int64 -> x0
    let r0 = info
        .returned_values(ImageAddress::new(0x1004), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(
        ret_bytes(r0[0].value.as_ref().unwrap()),
        &42_i64.to_le_bytes()
    );

    // Scalar double -> v0
    let r1 = info
        .returned_values(ImageAddress::new(0x1104), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(
        ret_bytes(r1[0].value.as_ref().unwrap()),
        &1.5_f64.to_le_bytes()
    );

    // 24-byte HFA -> v0, v1, v2
    let r2 = info
        .returned_values(ImageAddress::new(0x1204), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    let mut expected_hfa = Vec::new();
    expected_hfa.extend_from_slice(&1.5_f64.to_le_bytes());
    expected_hfa.extend_from_slice(&2.5_f64.to_le_bytes());
    expected_hfa.extend_from_slice(&3.5_f64.to_le_bytes());
    assert_eq!(
        ret_bytes(r2[0].value.as_ref().unwrap()),
        expected_hfa.as_slice()
    );

    // 16-byte mixed struct -> x0, x1
    let r3 = info
        .returned_values(ImageAddress::new(0x1304), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    let mut expected_mixed = Vec::new();
    expected_mixed.extend_from_slice(&42_i64.to_le_bytes());
    expected_mixed.extend_from_slice(&99.5_f64.to_le_bytes());
    assert_eq!(
        ret_bytes(r3[0].value.as_ref().unwrap()),
        expected_mixed.as_slice()
    );

    // 24-byte non-HFA struct -> indirect via x8
    let r4 = info
        .returned_values(ImageAddress::new(0x1404), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(
        ret_bytes(r4[0].value.as_ref().unwrap()),
        big_bytes.as_slice()
    );
}

#[test]
fn arm64_go_registers_assign_x0_to_x15_and_v0_to_v15() {
    let i64_ty = base_node(0, "int64", BaseTypeEncoding::Signed, 8);
    let f64_ty = base_node(1, "float64", BaseTypeEncoding::Floating, 8);
    let make_res = |order: u64, name: &str, ty: u32| DataObject {
        name: name.into(),
        kind: VariableKind::Result,
        declaration: None,
        ranges: vec![].into(),
        instance: None,
        lexical_depth: 0,
        order,
        type_info: TypeResolution::Resolved(TypeId::new(ty)),
        escaped: None,
        hidden: false,
        coroutine: None,
        value: Metadata::Absent(MetadataAbsence::NoLocation),
        frame_base: Metadata::Absent(MetadataAbsence::NoFrameBase),
        malformed: None,
        debug_info_offset: Some(0),
        go_declaration: None,
    };
    let func = Function {
        ranges: vec![AddressRange {
            start: ImageAddress::new(0x2000),
            end: ImageAddress::new(0x2020),
        }]
        .into(),
        objects: vec![0, 1, 2],
        name: Some("main.compute".into()),
        captures: Ok(vec![]),
        returns: Some(ReturnConvention::GoRegisters),
    };
    let info = build_arm64_info(
        &[i64_ty, f64_ty],
        vec![func],
        vec![
            make_res(0, "~r0", 0),
            make_res(1, "~r1", 0),
            make_res(2, "~r2", 1),
        ],
    );
    let mut regs = BTreeMap::new();
    regs.insert(0, 111_i64.to_le_bytes().to_vec());
    regs.insert(1, 222_i64.to_le_bytes().to_vec());
    regs.insert(64, 7.25_f64.to_le_bytes().to_vec());
    let mut rt = FakeRuntime {
        regs,
        mem: BTreeMap::new(),
    };
    let mut budget = InspectionBudget::default();
    let results = info
        .returned_values(ImageAddress::new(0x2008), &mut rt, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(
        ret_bytes(results[0].value.as_ref().unwrap()),
        &111_i64.to_le_bytes()
    );
    assert_eq!(
        ret_bytes(results[1].value.as_ref().unwrap()),
        &222_i64.to_le_bytes()
    );
    assert_eq!(
        ret_bytes(results[2].value.as_ref().unwrap()),
        &7.25_f64.to_le_bytes()
    );
}
