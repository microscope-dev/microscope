use std::collections::BTreeMap;

use gimli::write::{
    AttributeValue as WriteAttributeValue, Dwarf as WriteDwarf, EndianVec, LineProgram, Sections,
    Unit,
};

use gimli::{Encoding, Format, LittleEndian};
use gimli::{Location, Value};

use crate::debug_info::{EntryParameter, VariableRuntimeError};
use crate::unwind::DwarfRegister;
use microscope_core::{
    Accessibility, ArrayDimension, BaseType, BaseTypeEncoding, FloatValue, IntegerValue,
    NamedTypeRelationship, RecordKind, RecordMember, RecordMemberLayout, ScalarValue, TypeKind,
    TypeModifier, VariableInvalidReason, VariableUnavailableReason, VariableValueSource, Variant,
    VariantSelection, VariantSelector, VirtualAddress,
};

use super::codec::{decode_address, decode_scalar, extract_bit_field};

use super::die::Seen;
use super::evaluate::{EvaluateError, FrameBase, FrameBaseCache, FrameBaseContext, evaluate};

use super::globals::{DefinitionIndex, DefinitionResolution};
use super::inspect::{
    PathStep, ScalarDecodeError, array_byte_offset, evaluate_error_state, implicit_pointer_range,
    static_member_layout_is_valid,
};

use super::location::{EvaluationUnit, Expression, LocationsBuilder, select};
use super::pieces::storage_from_pieces;
use super::shape::{ValueShape, ValueShapeError, value_shape_from};
use super::types::{
    TypeArenaBuilder, TypeEntry, TypeResolution, inline_storage_cycle_nodes,
    propagate_wrapper_sizes, zig_error_union_type_names, zig_optional_payload_name,
};

use super::variant::{
    VariantMetadataBudget, VariantMetadataError, parse_discriminant_list,
    validate_variant_selections,
};

use super::*;
use crate::image::locations::{ExpressionId, LocationListId};
use crate::model::{ArrayOrdering, ValueStorage};

mod arrays;
mod pieces;

const DWARF5: Encoding = Encoding {
    format: Format::Dwarf32,
    version: 5,
    address_size: 8,
};

#[test]
fn array_indices_reject_wrong_rank_and_overflow() {
    let step = |dimensions: &[(i128, u64)], element_size| PathStep::ArrayIndex {
        dimensions: dimensions
            .iter()
            .map(|&(lower_bound, count)| ArrayDimension { lower_bound, count })
            .collect(),
        ordering: ArrayOrdering::RowMajor,
        element_size,
    };

    let bounded = step(&[(-2, 3), (10, 2)], 4);
    assert!(matches!(
        array_byte_offset(&bounded, &[0]),
        Err(Error::InvalidValueExpression(_))
    ));

    let overflowing = step(&[(0, u64::MAX), (0, 2)], 1);
    assert!(matches!(
        array_byte_offset(&overflowing, &[i128::from(u64::MAX - 1), 1]),
        Err(Error::InvalidValueExpression(message)) if message.contains("index overflows")
    ));
}

fn resolve_test_variable_type(
    written: &mut WriteDwarf,
) -> (TypeResolution, super::layered::Rows<TypeEntry>) {
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");
    let dwarf = gimli::Dwarf::load(|id| {
        let bytes = sections.get(id).map(EndianVec::slice).unwrap_or_default();
        Ok::<_, gimli::Error>(Reader::new(bytes, RunTimeEndian::Little))
    })
    .expect("read test DWARF");
    let dwarf = crate::debug_info::dwarf::DwarfSet::from(dwarf);
    let mut headers = dwarf.units();
    let header = headers
        .next()
        .expect("read unit header")
        .expect("one test unit");
    let units = super::super::Units::new(vec![dwarf.unit(header).expect("read test unit")]);
    let type_value = {
        let mut entries = units[0].entries();
        let mut value = None;

        while let Some(entry) = entries.next_dfs().expect("read test DIE") {
            if entry.tag() == gimli::DW_TAG_variable
                && let Some(candidate) = entry.attr_value(gimli::DW_AT_type)
            {
                value = Some(candidate);
            }
        }

        value.expect("referencing variable")
    };

    let signatures = HashMap::new();
    let pool = std::sync::Mutex::default();
    let die_buffers = super::types::DieBuffers::default();
    let mut arena = TypeArenaBuilder::new(
        &dwarf,
        &units,
        &signatures,
        ModuleImageId::new(0),
        ByteOrder::Little,
        &pool,
        &die_buffers,
        crate::debug_info::dwarf::budget::LoadLimits::default().budget(0),
    );
    let resolution = arena.variable_type(0, Some(type_value));
    (resolution, arena.entries)
}

fn array_type_in(language: gimli::DwLang, lower_bound: Option<WriteAttributeValue>) -> TypeEntry {
    let mut written = WriteDwarf::new();
    let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
    let unit = written.units.get_mut(unit_id);
    let root = unit.root();
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        WriteAttributeValue::Language(language),
    );
    let int = unit.add(root, gimli::DW_TAG_base_type);
    unit.get_mut(int).set(
        gimli::DW_AT_encoding,
        WriteAttributeValue::Encoding(gimli::DW_ATE_signed),
    );
    unit.get_mut(int)
        .set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(4));
    let array = unit.add(root, gimli::DW_TAG_array_type);
    unit.get_mut(array)
        .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(int));
    let subrange = unit.add(array, gimli::DW_TAG_subrange_type);
    unit.get_mut(subrange)
        .set(gimli::DW_AT_upper_bound, WriteAttributeValue::Udata(3));
    if let Some(lower_bound) = lower_bound {
        unit.get_mut(subrange)
            .set(gimli::DW_AT_lower_bound, lower_bound);
    }

    let variable = unit.add(root, gimli::DW_TAG_variable);
    unit.get_mut(variable)
        .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(array));

    let (TypeResolution::Resolved(id), entries) = resolve_test_variable_type(&mut written) else {
        panic!("the array type resolves");
    };

    entries[id.index()].clone()
}

#[test]
fn an_arrays_default_lower_bound_is_its_languages() {
    let dimensions = |entry: &TypeEntry| match entry {
        TypeEntry::Resolved(TypeInfo {
            kind: TypeKind::Array { dimensions, .. },
            ..
        }) => Some(
            dimensions
                .iter()
                .map(|dimension| (dimension.lower_bound, dimension.count))
                .collect::<Vec<_>>(),
        ),
        _ => None,
    };

    for (language, expected) in [
        (gimli::DW_LANG_C99, (0, 4)),
        (gimli::DW_LANG_Rust, (0, 4)),
        (gimli::DW_LANG_Fortran08, (1, 3)),
        (gimli::DW_LANG_Ada95, (1, 3)),
    ] {
        assert_eq!(
            dimensions(&array_type_in(language, None)),
            Some(vec![expected]),
            "{language}"
        );
    }

    assert_eq!(
        dimensions(&array_type_in(
            gimli::DW_LANG_Fortran08,
            Some(WriteAttributeValue::Sdata(-1))
        )),
        Some(vec![(-1, 5)])
    );

    assert_eq!(
        dimensions(&array_type_in(gimli::DwLang(0x8001), None)),
        None
    );
    let mut runtime = gimli::write::Expression::new();
    runtime.op(gimli::DW_OP_push_object_address);
    runtime.op(gimli::DW_OP_deref);
    assert_eq!(
        dimensions(&array_type_in(
            gimli::DW_LANG_Fortran08,
            Some(WriteAttributeValue::Exprloc(runtime))
        )),
        None
    );
}

#[test]
fn declaration_canonicalization_cannot_launder_a_non_type_reference() {
    let mut written = WriteDwarf::new();
    let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
    let unit = written.units.get_mut(unit_id);
    let root = unit.root();
    let non_type = unit.add(root, gimli::DW_TAG_variable);
    let definition = unit.add(root, gimli::DW_TAG_base_type);
    unit.get_mut(definition).set(
        gimli::DW_AT_specification,
        WriteAttributeValue::UnitRef(non_type),
    );
    unit.get_mut(definition)
        .set(gimli::DW_AT_encoding, WriteAttributeValue::Data1(5));
    unit.get_mut(definition)
        .set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(4));
    let variable = unit.add(root, gimli::DW_TAG_variable);
    unit.get_mut(variable)
        .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(non_type));

    assert!(matches!(
        resolve_test_variable_type(&mut written).0,
        TypeResolution::Malformed(description)
            if description.contains("non-type tag")
    ));
}

#[test]
fn variant_selection_validation_rejects_overlap_and_multiple_defaults() {
    let variant = |selection| Variant {
        name: None,
        selection,
        members: Arc::from([]),
    };

    let overlapping = [
        variant(VariantSelection::Selectors(Arc::from([
            VariantSelector::Range {
                low: IntegerValue::Signed(-3),
                high: IntegerValue::Signed(3),
            },
        ]))),
        variant(VariantSelection::Selectors(Arc::from([
            VariantSelector::Value(IntegerValue::Signed(3)),
        ]))),
    ];
    assert!(validate_variant_selections(&overlapping).is_err());
    let adjacent = [
        variant(VariantSelection::Selectors(Arc::from([
            VariantSelector::Range {
                low: IntegerValue::Signed(-3),
                high: IntegerValue::Signed(2),
            },
        ]))),
        variant(VariantSelection::Selectors(Arc::from([
            VariantSelector::Value(IntegerValue::Signed(3)),
        ]))),
        variant(VariantSelection::Default),
    ];
    assert!(validate_variant_selections(&adjacent).is_ok());
    assert!(
        validate_variant_selections(&[
            variant(VariantSelection::Default),
            variant(VariantSelection::Default),
        ])
        .is_err()
    );
}

#[test]
fn explicit_discriminant_lists_are_nonempty_and_share_one_metadata_budget() {
    let representation = scalar_type(BaseTypeEncoding::Unsigned, 1);
    let mut budget = VariantMetadataBudget::default();
    assert!(matches!(
        parse_discriminant_list(&[], &representation, &mut budget),
        Err(VariantMetadataError::Malformed(_))
    ));

    for _ in 0..MAX_VARIANT_METADATA - 1 {
        budget.consume().expect("budget entry");
    }

    let selector = [gimli::DW_DSC_label.0, 1];
    assert!(parse_discriminant_list(&selector, &representation, &mut budget).is_ok());
    assert_eq!(
        parse_discriminant_list(&selector, &representation, &mut budget),
        Err(VariantMetadataError::Limit)
    );
}

#[test]
fn zig_synthetic_variant_names_require_canonical_type_syntax() {
    assert_eq!(zig_optional_payload_name("?u32"), Some("u32"));
    assert_eq!(zig_optional_payload_name("named.?u32"), None);
    assert_eq!(
        zig_error_union_type_names("error{bad}!u32"),
        Some(("error{bad}", "u32"))
    );
    assert_eq!(
        zig_error_union_type_names("anyerror!*const u8"),
        Some(("anyerror", "*const u8"))
    );
    assert_eq!(zig_error_union_type_names("user!record"), None);
    assert_eq!(zig_error_union_type_names("error{bad}!"), None);
}

#[test]
fn reference_chains_stop_at_their_cycles_however_long() {
    let walk = |length: usize, back_to: Option<usize>| {
        let mut seen = Seen::default();
        let mut current = Some(0);
        let mut links = 0;

        while let Some(offset) = current {
            if !seen.insert(DieKey { unit: 0, offset }) {
                return Err(links);
            }

            links += 1;
            current = if offset + 1 < length {
                Some(offset + 1)
            } else {
                back_to
            };
        }

        Ok(links)
    };

    for length in [1, 2, 8, 9, 40] {
        assert_eq!(walk(length, None), Ok(length));

        for back_to in [0, length / 2, length - 1] {
            assert_eq!(
                walk(length, Some(back_to)),
                Err(length),
                "{length} links back to {back_to}"
            );
        }
    }
}

#[test]
fn definition_index_collapses_aliases_but_never_conflicting_identities() {
    let identities = |die: &str, linkage: &str| [Arc::from(die), Arc::from(linkage)];
    let mut definitions = DefinitionIndex::default();

    assert_eq!(
        definitions.resolve(&identities("die:one", "linkage:same"), 0),
        DefinitionResolution::New
    );
    assert_eq!(
        definitions.resolve(&identities("die:two", "linkage:same"), 1),
        DefinitionResolution::Existing(0)
    );
    assert_eq!(
        definitions.resolve(&identities("die:three", "linkage:other"), 1),
        DefinitionResolution::New
    );
    assert_eq!(
        definitions.resolve(&identities("die:three", "linkage:same"), 2),
        DefinitionResolution::Conflict
    );
}

struct Runtime {
    registers: BTreeMap<u16, u64>,
    cfa: std::result::Result<VirtualAddress, VariableUnavailableReason>,
    memory: Option<Arc<[u8]>>,
    memory_reads: u32,

    entry_values: Vec<(EntryParameter, u64)>,
}

impl VariableRuntime for Runtime {
    fn register(
        &mut self,
        register: DwarfRegister,
    ) -> std::result::Result<crate::debug_info::VariableRegister, VariableRuntimeError> {
        let register = register.number();
        let value = self.registers.get(&register).copied().ok_or_else(|| {
            VariableRuntimeError::Unavailable(VariableUnavailableReason::RegisterUnavailable(
                register.to_string().into(),
            ))
        })?;

        Ok(crate::debug_info::VariableRegister {
            descriptor: microscope_core::RegisterDescriptor {
                id: microscope_core::RegisterId::new(u32::from(register)),
                name: format!("r{register}").into(),
                bits: 64,
                role: None,
            },
            bytes: Arc::from(value.to_le_bytes()),
        })
    }

    fn call_frame_cfa(&self) -> std::result::Result<VirtualAddress, VariableRuntimeError> {
        self.cfa.clone().map_err(VariableRuntimeError::Unavailable)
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
        _address: VirtualAddress,
        size: usize,
    ) -> std::result::Result<Arc<[u8]>, VariableRuntimeError> {
        self.memory_reads += 1;
        self.memory
            .as_ref()
            .map(|memory| Arc::from(&memory[..size]))
            .ok_or_else(|| VariableRuntimeError::Fatal("unexpected memory read".into()))
    }

    fn entry_value(
        &mut self,
        parameter: EntryParameter,
        _budget: &mut InspectionBudget,
    ) -> std::result::Result<u64, VariableRuntimeError> {
        self.entry_values
            .iter()
            .find_map(|(passed, value)| (*passed == parameter).then_some(*value))
            .ok_or(VariableRuntimeError::Unavailable(
                VariableUnavailableReason::EntryValue(
                    microscope_core::EntryValueUnavailableReason::NoCaller,
                ),
            ))
    }
}

impl Runtime {
    fn new(registers: impl IntoIterator<Item = (u16, u64)>) -> Self {
        Self {
            registers: registers.into_iter().collect(),
            cfa: Ok(VirtualAddress::new(0x3000)),
            memory: None,
            memory_reads: 0,
            entry_values: Vec::new(),
        }
    }
}

pub(super) struct Pool(pub(super) LocationsBuilder);

impl Pool {
    pub(super) fn new(base_types: impl IntoIterator<Item = (u64, gimli::ValueType)>) -> Self {
        let mut pool = LocationsBuilder::default();
        pool.unit(&EvaluationUnit {
            offset: Some(0x100),
            language: None,
            base_types: base_types.into_iter().collect(),
        })
        .expect("a unit fits");
        Self(pool)
    }

    pub(super) fn with(
        &mut self,
        bytes: &[u8],
        addresses: &[(u64, u64)],
        procedures: &[(u64, Option<LocationListId>)],
    ) -> ExpressionId {
        let encoding = gimli::Encoding {
            format: gimli::Format::Dwarf32,
            version: 5,
            address_size: 8,
        };

        self.0
            .expression(bytes, 0, encoding, addresses, procedures)
            .expect("an expression fits")
    }

    pub(super) fn add(&mut self, bytes: &[u8]) -> ExpressionId {
        self.with(bytes, &[], &[])
    }

    pub(super) fn get(&self, id: ExpressionId) -> Expression<'_> {
        self.0.tables().expression(id)
    }

    fn run(
        &self,
        id: ExpressionId,
        runtime: &mut Runtime,
    ) -> std::result::Result<Vec<gimli::Piece<Reader<'_>>>, EvaluateError> {
        evaluate(
            self.get(id),
            RunTimeEndian::Little,
            None,
            &mut FrameBase::Unsupported,
            runtime,
            &mut InspectionBudget::default(),
        )
    }
}

fn reference(id: u32) -> TypeReference {
    TypeReference {
        image: ModuleImageId::new(7),
        id: TypeId::new(id),
    }
}

fn node(id: u32, name: &str, byte_size: Option<u64>, kind: TypeKind) -> TypeEntry {
    TypeEntry::Resolved(TypeInfo {
        reference: reference(id),
        name: name.into(),
        byte_size,
        kind,
        identity: None,
    })
}

fn wrapper_cycle() -> [TypeEntry; 2] {
    [
        node(
            0,
            "left",
            Some(8),
            TypeKind::Named {
                target: Some(reference(1)),
                relationship: NamedTypeRelationship::Synonym,
            },
        ),
        node(
            1,
            "right",
            Some(8),
            TypeKind::Modified {
                modifier: TypeModifier::Const,
                target: reference(0),
            },
        ),
    ]
}

fn scalar_type(encoding: BaseTypeEncoding, byte_size: u64) -> BaseType {
    BaseType {
        name: "test".into(),
        base_name: "test".into(),
        encoding,
        byte_size,
        bit_size: None,
    }
}

fn target(byte_order: ByteOrder) -> TargetDescription {
    TargetDescription {
        byte_order,
        ..TargetDescription::X86_64
    }
}

#[test]
fn malformed_backward_branch_expression_fails_instead_of_hanging() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);

    let looping = pool.add(&[gimli::DW_OP_skip.0, 0xfd, 0xff]);
    let mut budget = InspectionBudget::default();
    let result = evaluate(
        pool.get(looping),
        RunTimeEndian::Little,
        None,
        &mut FrameBase::Unsupported,
        &mut runtime,
        &mut budget,
    );
    assert!(matches!(
        result,
        Err(EvaluateError::Unavailable(
            VariableUnavailableReason::EvaluationLimit
        ))
    ));
    assert_eq!(
        budget.completion(),
        microscope_core::InspectionCompletion::Complete
    );
}

#[test]
fn typed_register_values_are_evaluated_with_the_referenced_base_type() {
    let mut pool = Pool::new([(0x10, gimli::ValueType::U64)]);
    let mut runtime = Runtime::new([(6, 0x2000)]);

    let typed = pool.add(&[
        gimli::DW_OP_regval_type.0,
        6,
        0x10,
        gimli::DW_OP_stack_value.0,
    ]);
    let result = pool
        .run(typed, &mut runtime)
        .expect("typed register expression");
    assert!(matches!(
        result.as_slice(),
        [gimli::Piece {
            location: Location::Value {
                value: Value::U64(0x2000)
            },
            ..
        }]
    ));
}

#[test]
fn implicit_values_materialize_with_constant_provenance() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);
    let implicit = pool.add(&[gimli::DW_OP_implicit_value.0, 4, 0xd6, 0xff, 0xff, 0xff]);
    let pieces = pool
        .run(implicit, &mut runtime)
        .expect("implicit scalar expression");
    let stored = storage_from_pieces(
        &pieces,
        4,
        Some(&scalar_type(BaseTypeEncoding::Signed, 4)),
        RunTimeEndian::Little,
        target(ByteOrder::Little),
        &mut runtime,
    )
    .expect("implicit scalar storage");
    let materialized = storage::read(&stored, 4, &mut runtime, &mut InspectionBudget::default())
        .expect("implicit scalar value");
    assert_eq!(materialized.0, VariableValueSource::Constant);
    assert_eq!(materialized.1.as_ref(), &[0xd6, 0xff, 0xff, 0xff]);
}

fn piece(location: Location<Reader<'static>>, size: u64) -> gimli::Piece<Reader<'static>> {
    gimli::Piece {
        size_in_bits: Some(size),
        bit_offset: None,
        location,
    }
}

fn composite(
    pieces: &[gimli::Piece<Reader<'_>>],
    size: u64,
    runtime: &mut Runtime,
) -> std::result::Result<ValueStorage, EvaluateError> {
    storage_from_pieces(
        pieces,
        size,
        None,
        RunTimeEndian::Little,
        target(ByteOrder::Little),
        runtime,
    )
}

#[test]
fn an_empty_location_expression_describes_an_optimized_out_value() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);
    let empty = pool.add(&[]);
    let pieces = pool
        .run(empty, &mut runtime)
        .expect("an empty expression is valid");

    assert_eq!(
        composite(&pieces, 8, &mut runtime).map(drop),
        Err(VariableUnavailableReason::OptimizedOut(
            microscope_core::OptimizedOutReason::EmptyLocation
        )
        .into())
    );
}

#[test]
fn narrowed_composite_preserves_piece_provenance() {
    let mut runtime = Runtime::new([(0, 0x1122_3344_5566_7788), (1, 0xaabb)]);

    let pieces = [
        gimli::Piece {
            size_in_bits: Some(32),
            bit_offset: Some(32),
            location: Location::Register {
                register: gimli::Register(0),
            },
        },
        piece(
            Location::Register {
                register: gimli::Register(1),
            },
            8,
        ),
    ];
    let storage = composite(&pieces, 5, &mut runtime).expect("composite");
    let upper = storage::narrow(storage::offset(storage.clone(), 0).expect("offset"), 4);
    assert_eq!(storage::source(&upper), VariableValueSource::Composite);
    let low = storage::narrow(storage::offset(storage, 4).expect("offset"), 1);
    assert!(matches!(
        storage::source(&low),
        VariableValueSource::Register(_)
    ));
}

#[test]
fn consecutive_memory_pieces_are_one_place_in_memory() {
    let mut runtime = Runtime::new([]);
    let at = |address| Location::Address { address };
    let joined = composite(
        &[piece(at(0x1000), 64), piece(at(0x1008), 64)],
        16,
        &mut runtime,
    );
    assert!(matches!(joined, Ok(ValueStorage::Memory(address)) if address.get() == 0x1000));
    let apart = composite(
        &[piece(at(0x1000), 64), piece(at(0x2000), 64)],
        16,
        &mut runtime,
    )
    .expect("composite");
    assert!(matches!(apart, ValueStorage::Composite(_)));
    let second = storage::narrow(storage::offset(apart, 8).expect("offset"), 8);
    assert!(matches!(second, ValueStorage::Memory(address) if address.get() == 0x2000));
}

#[test]
fn entry_value_operands_ask_the_caller_for_what_they_name() {
    let mut pool = Pool::new([(0x10, gimli::ValueType::I32)]);
    let mut runtime = Runtime::new([]);
    runtime.entry_values = vec![
        (EntryParameter::Register(DwarfRegister::new(5)), 41),
        (EntryParameter::Referent(DwarfRegister::new(4)), 0x20),
        (EntryParameter::Parameter(0x100 + 0x2a), 7),
    ];
    let value = |pieces: Vec<gimli::Piece<Reader<'_>>>| match pieces.as_slice() {
        [
            gimli::Piece {
                location: Location::Value { value },
                ..
            },
        ] => *value,
        pieces => panic!("{pieces:?}"),
    };

    let register = pool.add(&[
        gimli::DW_OP_entry_value.0,
        1,
        gimli::DW_OP_reg5.0,
        gimli::DW_OP_plus_uconst.0,
        1,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(register, &mut runtime).map(value),
        Ok(Value::Generic(42))
    );

    let typed = pool.add(&[
        gimli::DW_OP_entry_value.0,
        3,
        gimli::DW_OP_regval_type.0,
        5,
        0x10,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(pool.run(typed, &mut runtime).map(value), Ok(Value::I32(41)));

    let referent = pool.add(&[
        gimli::DW_OP_entry_value.0,
        3,
        gimli::DW_OP_breg4.0,
        0,
        gimli::DW_OP_deref.0,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(referent, &mut runtime).map(value),
        Ok(Value::Generic(0x20))
    );

    let parameter = pool.add(&[
        gimli::DW_OP_GNU_parameter_ref.0,
        0x2a,
        0,
        0,
        0,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(parameter, &mut runtime).map(value),
        Ok(Value::Generic(7))
    );

    let missing = pool.add(&[
        gimli::DW_OP_entry_value.0,
        1,
        gimli::DW_OP_reg0.0,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(missing, &mut runtime),
        Err(VariableUnavailableReason::EntryValue(
            microscope_core::EntryValueUnavailableReason::NoCaller
        )
        .into())
    );

    let other = pool.add(&[
        gimli::DW_OP_entry_value.0,
        2,
        gimli::DW_OP_breg5.0,
        8,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(other, &mut runtime),
        Err(microscope_core::UnsupportedVariableFeature::EntryValue.into())
    );
}

#[test]
fn called_procedures_run_on_the_same_stack() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);
    let procedure = |pool: &mut Pool, expression| {
        Some(pool.0.list(&[(None, expression)]).expect("a list fits"))
    };

    let indexed = pool.with(
        &[gimli::DW_OP_addrx.0, 0, gimli::DW_OP_plus.0],
        &[(0, 0x1000)],
        &[],
    );
    let indexed = procedure(&mut pool, indexed);
    let tripled = pool.add(&[gimli::DW_OP_lit3.0, gimli::DW_OP_mul.0]);
    let tripled = procedure(&mut pool, tripled);
    let bytes = [
        gimli::DW_OP_lit2.0,
        gimli::DW_OP_call2.0,
        0x20,
        0,
        gimli::DW_OP_call4.0,
        0x30,
        0,
        0,
        0,
        gimli::DW_OP_call2.0,
        0x40,
        0,
        gimli::DW_OP_stack_value.0,
    ];

    let caller = pool.with(
        &bytes,
        &[(0, 0x1000)],
        &[(0x120, tripled), (0x130, None), (0x140, indexed)],
    );
    assert!(matches!(
        pool.run(caller, &mut runtime).as_deref(),
        Ok([gimli::Piece {
            location: Location::Value {
                value: Value::Generic(0x1006)
            },
            ..
        }])
    ));

    let alone = pool.add(&bytes);
    assert_eq!(
        pool.run(alone, &mut runtime),
        Err(microscope_core::UnsupportedVariableFeature::CrossDieEvaluation.into())
    );
}

#[test]
fn unimplemented_operations_are_unsupported() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);
    let uninitialized = pool.add(&[gimli::DW_OP_lit0.0, gimli::DW_OP_GNU_uninit.0]);
    assert_eq!(
        pool.run(uninitialized, &mut runtime),
        Err(microscope_core::UnsupportedVariableFeature::ExpressionOperation.into())
    );
}

#[test]
fn missing_base_types_have_a_stable_typed_reason() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([(0, 1)]);
    let missing_type = pool.add(&[
        gimli::DW_OP_regval_type.0,
        0,
        0x10,
        gimli::DW_OP_stack_value.0,
    ]);
    assert_eq!(
        pool.run(missing_type, &mut runtime),
        Err(microscope_core::UnsupportedVariableFeature::TypedValue.into())
    );
}

#[test]
fn expression_memory_reads_are_strictly_bounded() {
    let mut pool = Pool::new([]);
    let mut bytes = Vec::new();

    for address in 0_u32..=64 {
        bytes.push(gimli::DW_OP_addr.0);
        bytes.extend_from_slice(&u64::from(address).to_le_bytes());
        bytes.extend_from_slice(&[gimli::DW_OP_deref_size.0, 1, gimli::DW_OP_drop.0]);
    }

    bytes.extend_from_slice(&[gimli::DW_OP_lit0.0, gimli::DW_OP_stack_value.0]);
    let expression = pool.add(&bytes);
    let mut runtime = Runtime {
        memory: Some(Arc::from([0_u8; 16])),
        ..Runtime::new([])
    };

    assert_eq!(
        evaluate(
            pool.get(expression),
            RunTimeEndian::Little,
            None,
            &mut FrameBase::Unsupported,
            &mut runtime,
            &mut InspectionBudget::new(microscope_core::InspectionLimits {
                memory_reads: 64,
                ..microscope_core::InspectionLimits::default()
            }),
        ),
        Err(
            VariableUnavailableReason::InspectionLimit(microscope_core::InspectionExhaustion {
                resource: microscope_core::InspectionLimit::MemoryReads,
                limit: 64,
                used: 64,
                requested: 1,
            })
            .into()
        )
    );
    assert_eq!(runtime.memory_reads, 64);
}

#[test]
fn operational_memory_failures_escape_the_per_variable_result_lane() {
    let mut pool = Pool::new([]);
    let mut bytes = vec![gimli::DW_OP_addr.0];
    bytes.extend_from_slice(&0x1000_u64.to_le_bytes());
    bytes.extend_from_slice(&[gimli::DW_OP_deref.0, gimli::DW_OP_stack_value.0]);
    let mut runtime = Runtime::new([]);

    let reads = pool.add(&bytes);
    assert_eq!(
        pool.run(reads, &mut runtime),
        Err(EvaluateError::Fatal("unexpected memory read".into()))
    );
    assert!(matches!(
        evaluate_error_state(
            EvaluateError::Fatal("ptrace failed".into()),
            VariableMalformedKind::InvalidExpression
        ),
        Err(Error::VariableRuntime(description)) if description.as_ref() == "ptrace failed"
    ));
}

#[test]
fn unexecuted_fbreg_branches_do_not_require_a_frame_base() {
    let mut pool = Pool::new([]);
    let mut runtime = Runtime::new([]);

    let branching = pool.add(&[
        gimli::DW_OP_lit1.0,
        gimli::DW_OP_bra.0,
        0x02,
        0x00,
        gimli::DW_OP_fbreg.0,
        0x00,
        gimli::DW_OP_lit0.0,
        gimli::DW_OP_stack_value.0,
    ]);
    let location = Metadata::Absent(MetadataAbsence::NoFrameBase);
    let mut cache = FrameBaseCache::Empty;
    let pieces = evaluate(
        pool.get(branching),
        RunTimeEndian::Little,
        None,
        &mut FrameBase::Lazy(FrameBaseContext {
            location: &location,
            tables: pool.0.tables(),
            address: Some(ImageAddress::new(0)),
            cache: &mut cache,
        }),
        &mut runtime,
        &mut InspectionBudget::default(),
    )
    .expect("executed path never needs the frame base");
    assert!(matches!(
        pieces.as_slice(),
        [gimli::Piece {
            location: Location::Value {
                value: Value::Generic(0)
            },
            ..
        }]
    ));
    assert!(
        matches!(cache, FrameBaseCache::Empty),
        "frame base must not be resolved for an unexecuted branch"
    );

    let taken = pool.add(&[gimli::DW_OP_fbreg.0, 0x00, gimli::DW_OP_stack_value.0]);
    let result = evaluate(
        pool.get(taken),
        RunTimeEndian::Little,
        None,
        &mut FrameBase::Lazy(FrameBaseContext {
            location: &location,
            tables: pool.0.tables(),
            address: Some(ImageAddress::new(0)),
            cache: &mut cache,
        }),
        &mut runtime,
        &mut InspectionBudget::default(),
    );
    assert!(matches!(result, Err(EvaluateError::Unavailable(_))));
}

#[test]
fn specific_location_entries_override_default_entries() {
    let mut pool = Pool::new([]);
    let range = |start: u64, end: u64| {
        Some(AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(end),
        })
    };

    let (reg0, reg1) = (
        pool.add(&[gimli::DW_OP_reg0.0]),
        pool.add(&[gimli::DW_OP_reg1.0]),
    );
    let mut list = |entries: &[_]| pool.0.list(entries).expect("a list fits");
    let description = list(&[(None, reg0), (range(0x100, 0x200), reg1)]);
    let ranged_only = list(&[(range(0x100, 0x200), reg1)]);
    let overlapping = list(&[(range(0x100, 0x200), reg0), (range(0x180, 0x280), reg1)]);
    let tables = pool.0.tables();
    let at = |list, address: Option<u64>| {
        select(tables.list(list), address.map(ImageAddress::new))
            .map(|expression| expression.map(Expression::id))
    };

    assert_eq!(at(description, Some(0x150)), Ok(Some(reg1)));
    assert_eq!(at(description, Some(0x300)), Ok(Some(reg0)));
    assert_eq!(at(description, None), Ok(Some(reg0)));

    assert!(at(ranged_only, None).is_err());
    assert!(at(overlapping, Some(0x190)).is_err());
}

#[test]
fn pointer_decoding_obeys_target_width_and_byte_order_without_truncation() {
    assert_eq!(
        decode_address(&[0x78, 0x56, 0x34, 0x12], 4, target(ByteOrder::Little),)
            .expect("little-endian 32-bit address"),
        VirtualAddress::new(0x1234_5678),
    );
    assert_eq!(
        decode_address(&[0x12, 0x34, 0x56, 0x78], 4, target(ByteOrder::Big),)
            .expect("big-endian 32-bit address"),
        VirtualAddress::new(0x1234_5678),
    );
    assert_eq!(
        decode_address(
            &0x0123_4567_89ab_cdef_u64.to_le_bytes(),
            8,
            target(ByteOrder::Little),
        )
        .expect("64-bit address"),
        VirtualAddress::new(0x0123_4567_89ab_cdef),
    );
    assert!(decode_address(&[0; 9], 9, target(ByteOrder::Little)).is_err());
    assert!(decode_address(&[0; 4], 8, target(ByteOrder::Little)).is_err());
}

#[test]
fn implicit_pointer_offsets_are_bounded_and_never_return_partial_values() {
    assert_eq!(implicit_pointer_range(4, 4, 8), Ok((4, 8)));

    for (offset, size) in [(-1, 4), (6, 4)] {
        assert!(
            matches!(
                implicit_pointer_range(offset, size, 8),
                Err(VariableUnavailableReason::ValueAccess(
                    microscope_core::ValueAccessUnavailableReason::ImplicitPointerOutOfBounds { .. }
                ))
            ),
            "{offset} {size}"
        );
    }

    assert_eq!(
        implicit_pointer_range(i64::MAX, u64::MAX, 8),
        Err(VariableUnavailableReason::EvaluationLimit)
    );
}

#[test]
fn static_member_layouts_cannot_escape_their_containing_record() {
    let bits = |bit_offset, bit_size| RecordMemberLayout::BitRange {
        bit_offset,
        bit_size,
    };

    for (record, member, layout, valid) in [
        (Some(8), Some(4), RecordMemberLayout::ByteOffset(4), true),
        (Some(8), Some(4), RecordMemberLayout::ByteOffset(5), false),
        (
            Some(u64::MAX),
            Some(2),
            RecordMemberLayout::ByteOffset(u64::MAX),
            false,
        ),
        (Some(8), Some(1), bits(63, 1), true),
        (Some(8), Some(1), bits(63, 2), false),
        (None, Some(1), RecordMemberLayout::ByteOffset(0), false),
        (None, Some(1), RecordMemberLayout::Runtime, true),
    ] {
        assert_eq!(
            static_member_layout_is_valid(record, member, layout),
            valid,
            "{record:?} {member:?} {layout:?}"
        );
    }
}

#[test]
fn value_shapes_separate_malformed_from_unsupported_types() {
    let pointer = |byte_size, address_class| {
        node(
            0,
            "p *",
            byte_size,
            TypeKind::Pointer {
                target: Some(reference(0)),
                address_class,
            },
        )
    };

    let representation = node(
        1,
        "representation",
        Some(8),
        TypeKind::Opaque {
            description: "test representation".into(),
        },
    );
    let encoded = node(
        0,
        "encoded",
        Some(4),
        TypeKind::Named {
            target: Some(reference(1)),
            relationship: NamedTypeRelationship::Encoding,
        },
    );
    let shared = node(
        0,
        "shared representation",
        Some(8),
        TypeKind::Modified {
            modifier: TypeModifier::Shared,
            target: reference(1),
        },
    );
    let broken = TypeEntry::Malformed("broken representation".into());
    let empty = node(
        0,
        "empty",
        Some(0),
        TypeKind::Base(scalar_type(BaseTypeEncoding::Unsigned, 0)),
    );

    for (types, malformed, message) in [
        (wrapper_cycle().to_vec(), true, "type wrapper cycle"),
        (
            vec![encoded.clone(), representation.clone()],
            false,
            "transparent type wrapper size 4 differs from target size 8",
        ),
        (vec![encoded, broken.clone()], true, "broken representation"),
        (
            vec![shared.clone(), representation],
            false,
            "shared-qualified values require UPC distributed-memory semantics",
        ),
        (vec![shared, broken], true, "broken representation"),
        (
            vec![pointer(None, 2)],
            false,
            "pointer representation for address class 2 is unsupported",
        ),
        (
            vec![pointer(None, 0)],
            true,
            "pointer type has no byte size",
        ),
        (
            vec![pointer(Some(0), 0)],
            true,
            "pointer type has a zero byte size",
        ),
        (vec![empty], true, "base type has a zero byte size"),
        (
            vec![pointer(Some(16), 0)],
            false,
            "pointer type occupies 16 bytes; addresses wider than 8 bytes are unsupported",
        ),
    ] {
        let error = value_shape_from(types.as_slice(), TypeId::new(0)).unwrap_err();
        let (ValueShapeError::Malformed(description) | ValueShapeError::Unsupported(description)) =
            &error;
        assert_eq!(
            (
                matches!(error, ValueShapeError::Malformed(_)),
                description.as_ref()
            ),
            (malformed, message)
        );
    }

    assert!(matches!(
        value_shape_from(&[pointer(Some(8), 0)][..], TypeId::new(0)),
        Ok(ValueShape::Indirection {
            target: Some(id),
            byte_size: 8,
            address_class: 0,
        }) if id == TypeId::new(0)
    ));
}

#[test]
fn graph_finalization_propagates_wrapper_sizes_to_a_fixpoint() {
    let mut types = [
        node(
            0,
            "outer",
            None,
            TypeKind::Named {
                target: Some(reference(1)),
                relationship: NamedTypeRelationship::Synonym,
            },
        ),
        node(
            1,
            "const inner",
            None,
            TypeKind::Modified {
                modifier: TypeModifier::Const,
                target: reference(2),
            },
        ),
        node(
            2,
            "inner",
            Some(8),
            TypeKind::Opaque {
                description: "test representation".into(),
            },
        ),
    ];

    propagate_wrapper_sizes(&mut types);

    assert!(
        types
            .iter()
            .all(|entry| matches!(entry, TypeEntry::Resolved(info) if info.byte_size == Some(8))),
        "{types:?}"
    );
}

#[derive(Debug, Clone)]
struct CycleShape {
    kind: u8,
    targets: Vec<u32>,
    choice: u8,
}

const CYCLE_KINDS: u8 = 14;

fn member(target: u32) -> RecordMember {
    RecordMember {
        name: None,
        type_ref: reference(target),
        layout: RecordMemberLayout::ByteOffset(0),
        accessibility: Accessibility::Public,
        artificial: false,
        embedded: false,
        declaration: None,
    }
}

fn base_class(target: u32) -> microscope_core::BaseClass {
    microscope_core::BaseClass {
        type_ref: reference(target),
        layout: RecordMemberLayout::ByteOffset(0),
        accessibility: Accessibility::Public,
        virtuality: microscope_core::BaseClassVirtuality::None,
    }
}

fn variant_discriminant(shape: &CycleShape) -> (Option<u32>, &[u32]) {
    match (shape.choice % 3, shape.targets.split_first()) {
        (0 | 1, Some((first, rest))) => (Some(*first), rest),
        _ => (None, &shape.targets),
    }
}

fn record_members(shape: &CycleShape) -> usize {
    usize::from(shape.choice) % (shape.targets.len() + 1)
}

fn cycle_type(id: u32, shape: &CycleShape) -> TypeEntry {
    let first = shape.targets.first().copied();
    let first_or_outside = || reference(first.unwrap_or(99));
    let kind = match shape.kind {
        0 => return TypeEntry::Malformed("unbuilt".into()),
        1 => TypeKind::Pointer {
            target: first.map(reference),
            address_class: 0,
        },
        2 => TypeKind::Reference {
            kind: microscope_core::ReferenceKind::Lvalue,
            target: first_or_outside(),
            address_class: 0,
        },
        3 => TypeKind::Slice {
            element: first_or_outside(),
            words: microscope_core::SliceWords::POINTER_LENGTH,
            text: false,
        },
        4 => TypeKind::Base(scalar_type(BaseTypeEncoding::Signed, 4)),
        5 => TypeKind::Array {
            element: first_or_outside(),
            dimensions: Arc::from([ArrayDimension {
                lower_bound: 0,
                count: 2,
            }]),
            ordering: ArrayOrdering::RowMajor,
        },
        6 => TypeKind::Modified {
            modifier: TypeModifier::Const,
            target: first_or_outside(),
        },
        7 => TypeKind::Named {
            target: first.map(reference),
            relationship: NamedTypeRelationship::Synonym,
        },
        8 => TypeKind::Enumeration {
            representation: scalar_type(BaseTypeEncoding::Signed, 4),
            underlying: first.map(reference),
            enumerators: Arc::default(),
            origin: microscope_core::EnumerationOrigin::Language,
            scoped: false,
        },
        9 => TypeKind::Union {
            members: shape.targets.iter().copied().map(member).collect(),
            incomplete: false,
        },
        10 => {
            let (tag, rest) = variant_discriminant(shape);
            let part = |slot| {
                rest.iter()
                    .enumerate()
                    .filter(move |(index, _)| index % 3 == slot)
                    .map(|(_, target)| *target)
            };
            let discriminant = match (shape.choice % 3, tag) {
                (0, Some(tag)) => microscope_core::VariantDiscriminant::Stored(member(tag)),
                (1, Some(tag)) => microscope_core::VariantDiscriminant::TagType(reference(tag)),
                _ => microscope_core::VariantDiscriminant::Absent,
            };

            TypeKind::Variant {
                storage: microscope_core::VariantStorageKind::Struct,
                common_members: part(0).map(member).collect(),
                bases: part(1).map(base_class).collect(),
                discriminant: Box::new(discriminant),
                variants: Arc::from([Variant {
                    name: None,
                    selection: VariantSelection::Default,
                    members: part(2).map(member).collect(),
                }]),
                incomplete: false,
            }
        }
        11 => TypeKind::Signature {
            returns: first.map(reference),
            parameters: shape
                .targets
                .iter()
                .skip(1)
                .copied()
                .map(reference)
                .collect(),
            variadic: false,
            prototyped: true,
        },
        12 => TypeKind::Function,
        _ => {
            let (members, bases) = shape.targets.split_at(record_members(shape));
            TypeKind::Record {
                kind: RecordKind::Struct,
                members: members.iter().copied().map(member).collect(),
                bases: bases.iter().copied().map(base_class).collect(),
                incomplete: false,
            }
        }
    };

    node(id, "type", Some(8), kind)
}

fn cycle_holds(shape: &CycleShape) -> Vec<u32> {
    match shape.kind {
        0..=4 | 12 => Vec::new(),
        5..=8 => shape.targets.first().copied().into_iter().collect(),
        10 if shape.choice % 3 == 1 => shape.targets.iter().skip(1).copied().collect(),
        _ => shape.targets.clone(),
    }
}

fn cycle_shape() -> impl proptest::strategy::Strategy<Value = CycleShape> {
    use proptest::prelude::*;

    (
        0..CYCLE_KINDS,
        proptest::collection::vec(0_u32..14, 0..4),
        any::<u8>(),
    )
        .prop_map(|(kind, targets, choice)| CycleShape {
            kind,
            targets,
            choice,
        })
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

    /// A type is in an inline-storage cycle exactly when it holds itself
    /// through storage: when it reaches itself along what it holds in
    /// place, never along a pointer, an unbuilt type, or a reference past
    /// the graph.
    #[test]
    fn inline_cycles_are_the_types_that_hold_themselves(
        shapes in proptest::collection::vec(cycle_shape(), 1..12),
    ) {
        let types = shapes
            .iter()
            .enumerate()
            .map(|(index, shape)| cycle_type(u32::try_from(index).unwrap(), shape))
            .collect::<Vec<_>>();

        let holds = |index: usize| -> Vec<usize> {
            cycle_holds(&shapes[index])
                .into_iter()
                .map(|target| target as usize)
                .filter(|target| *target < shapes.len())
                .collect()
        };

        let holds_itself = |start: usize| {
            let mut seen = vec![false; shapes.len()];
            let mut stack = holds(start);
            while let Some(node) = stack.pop() {
                if node == start {
                    return true;
                }

                if !std::mem::replace(&mut seen[node], true) {
                    stack.extend(holds(node));
                }
            }

            false
        };

        let mut found = inline_storage_cycle_nodes(&types);
        found.sort_unstable();
        let expected = (0..shapes.len()).filter(|index| holds_itself(*index)).collect::<Vec<_>>();
        proptest::prop_assert_eq!(found, expected);
    }
}

#[test]
fn boolean_and_float_decoding_preserve_exact_representations() {
    let little = target(ByteOrder::Little);
    assert_eq!(
        decode_scalar(&scalar_type(BaseTypeEncoding::Boolean, 1), &[0], little,).expect("false"),
        ScalarValue::Boolean(false)
    );
    assert_eq!(
        decode_scalar(&scalar_type(BaseTypeEncoding::Boolean, 1), &[2], little),
        Err(ScalarDecodeError::Invalid(
            VariableInvalidReason::BooleanRepresentation(2)
        ))
    );
    assert_eq!(
        decode_scalar(
            &scalar_type(BaseTypeEncoding::Floating, 4),
            &1.25_f32.to_bits().to_le_bytes(),
            little,
        )
        .expect("binary32"),
        ScalarValue::Floating(FloatValue::Binary32(1.25_f32.to_bits()))
    );
    assert_eq!(
        decode_scalar(
            &scalar_type(BaseTypeEncoding::Floating, 8),
            &(-0.0_f64).to_bits().to_le_bytes(),
            little,
        )
        .expect("binary64"),
        ScalarValue::Floating(FloatValue::Binary64((-0.0_f64).to_bits()))
    );

    let mut extended = [0xa5_u8; 16];
    extended[..8].copy_from_slice(&0xc800_0000_0000_0000_u64.to_le_bytes());
    extended[8..10].copy_from_slice(&0x4000_u16.to_le_bytes());
    let sixteen_bytes = |name: &str| BaseType {
        base_name: name.into(),
        ..scalar_type(BaseTypeEncoding::Floating, 16)
    };

    assert_eq!(
        decode_scalar(&sixteen_bytes("long double"), &extended, little).expect("x87 extended"),
        ScalarValue::Floating(FloatValue::X87Extended {
            significand: 0xc800_0000_0000_0000,
            sign_exponent: 0x4000,
        })
    );

    for name in ["__float128", "_Float128", "f128"] {
        assert_eq!(
            decode_scalar(&sixteen_bytes(name), &extended, little).expect("binary128"),
            ScalarValue::Floating(FloatValue::Binary128(u128::from_le_bytes(extended))),
            "{name}"
        );
    }

    assert!(matches!(
        decode_scalar(&sixteen_bytes("float"), &extended, little),
        Err(ScalarDecodeError::Unavailable(_))
    ));
    let two_bytes = |name: &str| BaseType {
        base_name: name.into(),
        ..scalar_type(BaseTypeEncoding::Floating, 2)
    };

    assert_eq!(
        decode_scalar(&two_bytes("_Float16"), &[0x00, 0x3e], little).expect("binary16"),
        ScalarValue::Floating(FloatValue::Binary16(0x3e00))
    );
    assert_eq!(
        decode_scalar(&two_bytes("__bf16"), &[0x49, 0xc0], little).expect("bfloat16"),
        ScalarValue::Floating(FloatValue::BFloat16(0xc049))
    );
    assert!(matches!(
        decode_scalar(&two_bytes("short float"), &[0, 0], little),
        Err(ScalarDecodeError::Unavailable(_))
    ));
}

#[test]
fn bit_field_extraction_is_endian_aware_and_bounded() {
    assert_eq!(
        extract_bit_field(&[0b1010_1101], 0, 3, ByteOrder::Little).expect("little field"),
        0b101
    );
    assert_eq!(
        extract_bit_field(&[0b1010_1101], 0, 3, ByteOrder::Big).expect("big field"),
        0b101
    );
    assert_eq!(
        extract_bit_field(&[0b1010_1101], 3, 5, ByteOrder::Little).expect("little tail"),
        0b10101
    );
    assert_eq!(
        extract_bit_field(&[0b1010_1101], 3, 5, ByteOrder::Big).expect("big tail"),
        0b01101
    );
    assert!(extract_bit_field(&[0], 7, 2, ByteOrder::Little).is_err());
    assert!(extract_bit_field(&[0], 0, 0, ByteOrder::Little).is_err());
}

#[test]
fn a_global_of_a_malformed_type_reports_a_malformed_type_graph() {
    let mut written = WriteDwarf::new();
    let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
    let unit = written.units.get_mut(unit_id);
    let root = unit.root();
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        WriteAttributeValue::Language(gimli::DW_LANG_C11),
    );
    let empty = unit.add(root, gimli::DW_TAG_pointer_type);
    unit.get_mut(empty)
        .set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(0));
    let global = unit.add(root, gimli::DW_TAG_variable);
    unit.get_mut(global).set(
        gimli::DW_AT_name,
        WriteAttributeValue::String(b"nothing".to_vec()),
    );
    unit.get_mut(global)
        .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(empty));
    unit.get_mut(global)
        .set(gimli::DW_AT_external, WriteAttributeValue::Flag(true));
    let mut location = gimli::write::Expression::new();
    location.op_addr(gimli::write::Address::Constant(0x10));
    unit.get_mut(global).set(
        gimli::DW_AT_location,
        WriteAttributeValue::Exprloc(location),
    );
    let debug_info = load_test_object(&mut written);
    assert_eq!(debug_info.image.globals().count(), 1);

    let mut runtime = Runtime::new([]);
    runtime.memory = Some(Arc::from([0_u8; 0x20]));
    let context = crate::debug_info::VariableContext {
        stop_id: microscope_core::StopId::new(1),
        context: microscope_core::ThreadId::new(1).into(),
        frame: microscope_core::StackFrameId::new(0),
        module: microscope_core::ModuleId::new(0),
        image: ModuleImageId::new(0),
        address: None,
    };

    let variable = debug_info
        .variables
        .inspect_global(
            GlobalVariableId::new(0),
            None,
            context,
            &mut runtime,
            &mut InspectionBudget::default(),
        )
        .expect("inspect the global");
    let VariableState::Malformed(reason) = &variable.state else {
        panic!("{variable:?}");
    };

    assert_eq!(
        (reason.kind, reason.description.as_ref()),
        (
            VariableMalformedKind::InvalidTypeGraph,
            "pointer type has a zero byte size"
        )
    );
}

fn load_test_object(written: &mut WriteDwarf) -> crate::debug_info::DebugInfo {
    use object::write::Object;

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");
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
        std::path::Path::new("test.o"),
        &bytes,
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load the test object")
}

#[test]
fn a_nameless_artificial_variable_is_the_compilers_own() {
    let mut written = WriteDwarf::new();
    let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
    let unit = written.units.get_mut(unit_id);
    let root = unit.root();
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        WriteAttributeValue::Language(gimli::DW_LANG_C11),
    );
    let int = unit.add(root, gimli::DW_TAG_base_type);
    unit.get_mut(int).set(
        gimli::DW_AT_name,
        WriteAttributeValue::String(b"int".to_vec()),
    );
    unit.get_mut(int)
        .set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(4));
    unit.get_mut(int).set(
        gimli::DW_AT_encoding,
        WriteAttributeValue::Encoding(gimli::DW_ATE_signed),
    );
    let function = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(function).set(
        gimli::DW_AT_name,
        WriteAttributeValue::String(b"work".to_vec()),
    );
    unit.get_mut(function).set(
        gimli::DW_AT_low_pc,
        WriteAttributeValue::Address(gimli::write::Address::Constant(0)),
    );
    unit.get_mut(function)
        .set(gimli::DW_AT_high_pc, WriteAttributeValue::Udata(0x20));

    for (name, artificial) in [(Some("named"), false), (None, true), (None, false)] {
        let variable = unit.add(function, gimli::DW_TAG_variable);
        let variable = unit.get_mut(variable);

        if let Some(name) = name {
            variable.set(
                gimli::DW_AT_name,
                WriteAttributeValue::String(name.as_bytes().to_vec()),
            );
        }

        if artificial {
            variable.set(gimli::DW_AT_artificial, WriteAttributeValue::Flag(true));
        }

        variable.set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(int));
        let mut location = gimli::write::Expression::new();
        location.op_addr(gimli::write::Address::Constant(0x10));
        variable.set(
            gimli::DW_AT_location,
            WriteAttributeValue::Exprloc(location),
        );
    }

    let debug_info = load_test_object(&mut written);

    let mut runtime = Runtime::new([]);
    runtime.memory = Some(Arc::from([0_u8; 0x20]));
    let address = ImageAddress::new(0x8);
    let variables = debug_info
        .variables
        .inspect(
            address,
            None,
            &microscope_core::VariableQuery::All,
            crate::debug_info::VariableContext {
                stop_id: microscope_core::StopId::new(1),
                context: microscope_core::ThreadId::new(1).into(),
                frame: microscope_core::StackFrameId::new(0),
                module: microscope_core::ModuleId::new(0),
                image: ModuleImageId::new(0),
                address: None,
            },
            &mut runtime,
            &mut InspectionBudget::default(),
        )
        .expect("list the function's variables");
    let listed = variables
        .iter()
        .map(|variable| {
            (
                variable.name.as_ref(),
                matches!(variable.state, VariableState::Malformed(_)),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed[0], ("named", false));
    assert!(
        listed[1].0.starts_with("<anonymous variable") && listed[1].1,
        "{listed:?}"
    );
}

#[test]
fn a_rust_typedef_is_a_synonym_of_its_target() {
    let relationship = |language| {
        let mut written = WriteDwarf::new();
        let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
        let unit = written.units.get_mut(unit_id);
        let root = unit.root();
        unit.get_mut(root).set(
            gimli::DW_AT_language,
            WriteAttributeValue::Language(language),
        );
        let word = unit.add(root, gimli::DW_TAG_base_type);
        unit.get_mut(word).set(
            gimli::DW_AT_name,
            WriteAttributeValue::String(b"u64".to_vec()),
        );
        unit.get_mut(word)
            .set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(8));
        unit.get_mut(word).set(
            gimli::DW_AT_encoding,
            WriteAttributeValue::Encoding(gimli::DW_ATE_unsigned),
        );
        let usize = unit.add(root, gimli::DW_TAG_typedef);
        unit.get_mut(usize).set(
            gimli::DW_AT_name,
            WriteAttributeValue::String(b"usize".to_vec()),
        );
        unit.get_mut(usize)
            .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(word));
        let global = unit.add(root, gimli::DW_TAG_variable);
        unit.get_mut(global).set(
            gimli::DW_AT_name,
            WriteAttributeValue::String(b"length".to_vec()),
        );
        unit.get_mut(global)
            .set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(usize));
        unit.get_mut(global)
            .set(gimli::DW_AT_external, WriteAttributeValue::Flag(true));
        let mut location = gimli::write::Expression::new();
        location.op_addr(gimli::write::Address::Constant(0x10));
        unit.get_mut(global).set(
            gimli::DW_AT_location,
            WriteAttributeValue::Exprloc(location),
        );

        let debug_info = load_test_object(&mut written);
        let image = &debug_info.image;
        let usize = image.types_named("usize");
        let [usize] = usize.as_slice() else {
            panic!("one usize: {usize:?}");
        };
        match &image.type_info(*usize).expect("usize's metadata").kind {
            TypeKind::Named {
                target: Some(target),
                relationship,
            } => {
                let target = image.type_info(*target).expect("u64's metadata");
                assert_eq!(&*target.name, "u64");
                *relationship
            }
            other => panic!("usize is a typedef: {other:?}"),
        }
    };

    assert_eq!(
        relationship(gimli::DW_LANG_Rust),
        NamedTypeRelationship::Synonym
    );
    assert_eq!(
        relationship(gimli::DW_LANG_Go),
        NamedTypeRelationship::Distinct
    );
}

/// The names of a Go function's variables, from an abstract routine with
/// `declared` and its one copy, which has `kept` of them.
fn go_variables(declared: &[(&str, bool)], kept: &[usize]) -> Vec<String> {
    let mut written = WriteDwarf::new();
    let unit_id = written.units.add(Unit::new(DWARF5, LineProgram::none()));
    let unit = written.units.get_mut(unit_id);
    let root = unit.root();
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        WriteAttributeValue::Language(gimli::DW_LANG_Go),
    );
    let text = |text: &str| WriteAttributeValue::String(text.as_bytes().to_vec());

    let int = unit.add(root, gimli::DW_TAG_base_type);
    let entry = unit.get_mut(int);
    entry.set(gimli::DW_AT_name, text("int"));
    entry.set(gimli::DW_AT_byte_size, WriteAttributeValue::Udata(8));
    entry.set(
        gimli::DW_AT_encoding,
        WriteAttributeValue::Encoding(gimli::DW_ATE_signed),
    );

    let routine = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(routine)
        .set(gimli::DW_AT_name, text("main.work"));
    let variables = declared
        .iter()
        .map(|(name, result)| {
            let id = unit.add(routine, gimli::DW_TAG_formal_parameter);
            let entry = unit.get_mut(id);
            entry.set(gimli::DW_AT_name, text(name));
            entry.set(
                gimli::DW_AT_variable_parameter,
                WriteAttributeValue::Flag(*result),
            );
            entry.set(gimli::DW_AT_type, WriteAttributeValue::UnitRef(int));
            id
        })
        .collect::<Vec<_>>();

    let copy = unit.add(root, gimli::DW_TAG_subprogram);
    let entry = unit.get_mut(copy);
    entry.set(
        gimli::DW_AT_abstract_origin,
        WriteAttributeValue::UnitRef(routine),
    );
    entry.set(
        gimli::DW_AT_low_pc,
        WriteAttributeValue::Address(gimli::write::Address::Constant(0)),
    );
    entry.set(gimli::DW_AT_high_pc, WriteAttributeValue::Udata(0x20));
    for index in kept {
        let id = unit.add(copy, gimli::DW_TAG_formal_parameter);
        unit.get_mut(id).set(
            gimli::DW_AT_abstract_origin,
            WriteAttributeValue::UnitRef(variables[*index]),
        );
    }

    let debug_info = load_test_object(&mut written);
    let function = debug_info
        .variables
        .function_at(ImageAddress::new(0x8))
        .expect("the copy");
    function
        .objects()
        .filter(|object| !object.hidden())
        .map(|object| object.name().to_owned())
        .collect()
}

#[test]
fn names_the_go_compiler_made_are_hidden_where_it_left_their_code_out() {
    let declared = [("value", false), ("#r", true), (".next", false)];
    assert_eq!(go_variables(&declared, &[0, 1, 2]), ["value"]);
    assert_eq!(go_variables(&declared, &[0]), ["value"]);
}

/// Go 1.26 has a result twice where a deferred function changes it.
#[test]
fn a_go_result_described_twice_is_one_result() {
    let declared = [("n", false), ("total", true), ("err", true)];
    assert_eq!(
        go_variables(&declared, &[0, 1, 1, 2]),
        ["n", "total", "err"]
    );
}
