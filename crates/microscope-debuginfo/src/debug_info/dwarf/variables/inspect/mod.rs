use std::collections::BTreeSet;
use std::sync::Arc;

use foldhash::{HashSet, HashSetExt};

use crate::debug_info::dwarf::DwarfError;
use crate::debug_info::{
    ObjectStorage, PlannedStep, Step, StorageClass, VariableContext, VariableRuntime,
};

use crate::model::{ArrayDimension, ArrayOrdering, ValueStorage};
use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    Accessibility, AddressValue, BaseType, BaseTypeEncoding, ByteOrder, CodeInstanceId,
    DereferenceReference, DereferenceState, DereferenceUnavailableReason, DereferencedValue, Error,
    ImageAddress, InspectedValue, IntegerValue, RecordMember, RecordMemberLayout, Result,
    ScalarValue, SliceWords, TypeId, TypeInfo, TypeKind, TypeReference, ValueChild, ValueChildPage,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableInvalidReason,
    VariableMalformedKind, VariableState, VariableUnavailableReason, VariableValue,
    VariableValueSource, Variant, VariantDiscriminant, VirtualAddress,
};

use super::codec::{
    complex_part, decode_address, decode_integer_value, decode_scalar, significant_bytes,
    unsigned_value,
};

use super::evaluate::{
    EvaluateError, FrameBase, FrameBaseCache, FrameBaseContext, evaluate,
    evaluate_dynamic_aggregate_address, materialize_constant,
};

use super::generic::Generic;
use super::location::{Expression, ExpressionUse, LocationSelectionError, select};
use super::pieces::storage_from_pieces;
use super::runtime_array::{Resolved, element_offset};
use super::shape::tagless_variant;
use super::shape::{
    ValueShape, ValueShapeError, indirection_byte_size, transparent_type_from, value_shape_from,
};

use super::storage;
use super::types::{
    DynamicAggregateChild, DynamicAggregateLayoutKey, TypeResolution, type_info_from,
};

use super::variant::selected_variant_index;
use super::{
    ConstantValue, DwarfVariableInfo, MAX_AGGREGATE_DEPTH, MAX_EVALUATION_MEMORY_BYTES, Metadata,
    MetadataAbsence, ValueDescription, malformed_reason,
};

use crate::image::variables::{Capture, Object, VariableFunction};

#[derive(Clone)]
pub(in crate::debug_info) enum PathStep {
    Dereference {
        target: TypeId,
        byte_size: u64,
        address_class: u64,
    },
    ArrayIndex {
        dimensions: Arc<[ArrayDimension]>,
        ordering: ArrayOrdering,
        element_size: u64,
    },

    RuntimeArrayIndex {
        array: TypeId,
    },
    SliceIndex {
        element_size: u64,
        descriptor_size: u64,
        words: SliceWords,
    },
    Member(Box<PlannedMemberStep>),
    Unavailable(VariableUnavailableReason),
}

#[derive(Clone)]
pub(in crate::debug_info) struct PlannedMemberStep {
    pub(super) aggregate: TypeId,
    pub(super) child: DynamicAggregateChild,
    pub(super) member: RecordMember,
    pub(super) required_variant: Option<(usize, VariantDiscriminant, Arc<[Variant]>)>,
}

#[derive(Clone)]
struct MemberHop {
    aggregate: TypeId,
    child: DynamicAggregateChild,

    member: RecordMember,

    virtual_base: bool,

    then: Option<PathStep>,
}

const MAX_MEMBER_SEARCH: usize = 4_096;

const MAX_SLICE_WORDS: u64 = 8;

fn one_subobject(paths: &[Vec<MemberHop>]) -> Option<&[MemberHop]> {
    let key = |path: &[MemberHop]| {
        let start = path.iter().rposition(|hop| hop.virtual_base);
        let tail = path.get(start.unwrap_or(0)..).unwrap_or_default();
        let base = start
            .and_then(|start| path.get(start))
            .map(|hop| hop.member.type_ref.id);
        (
            base,
            tail.iter()
                .skip(usize::from(start.is_some()))
                .map(|hop| (hop.aggregate, hop.child))
                .collect::<Vec<_>>(),
        )
    };

    let (first, rest) = paths.split_first()?;
    let expected = key(first);
    rest.iter()
        .all(|path| key(path) == expected)
        .then_some(first.as_slice())
}

pub(super) struct DecodedSlice {
    pub(super) source: VariableValueSource,
    pub(super) raw: Arc<[u8]>,
    pub(super) address: VirtualAddress,
    pub(super) length: u64,
    pub(super) capacity: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScalarDecodeError {
    Unavailable(VariableUnavailableReason),
    Invalid(VariableInvalidReason),
    Malformed(Arc<str>),
}

pub(super) fn evaluate_error_state(
    error: EvaluateError,
    kind: VariableMalformedKind,
) -> Result<VariableState> {
    match error {
        EvaluateError::Unavailable(reason) => Ok(VariableState::Unavailable(reason)),
        EvaluateError::Malformed(description) => Ok(VariableState::Malformed(malformed_reason(
            kind,
            description,
        ))),
        EvaluateError::Fatal(description) => Err(Error::VariableRuntime(description)),
    }
}

fn shape_error_state(error: ValueShapeError) -> VariableState {
    match error {
        ValueShapeError::Malformed(description) => VariableState::Malformed(malformed_reason(
            VariableMalformedKind::InvalidTypeGraph,
            description,
        )),
        ValueShapeError::Unsupported(_) => VariableState::Unavailable(
            microscope_core::UnsupportedVariableFeature::TypeRepresentation.into(),
        ),
    }
}

fn shape_error(error: ValueShapeError) -> Error {
    let (ValueShapeError::Malformed(description) | ValueShapeError::Unsupported(description)) =
        error;
    Error::debug_info(DwarfError::MalformedVariable(description))
}

fn supported_shape<T>(result: std::result::Result<T, ValueShapeError>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ValueShapeError::Malformed(description)) => Err(Error::debug_info(
            DwarfError::MalformedVariable(description),
        )),
        Err(ValueShapeError::Unsupported(_)) => Ok(None),
    }
}

fn base_hop(aggregate: TypeId, index: usize, base: &microscope_core::BaseClass) -> MemberHop {
    MemberHop {
        aggregate,
        child: DynamicAggregateChild::Base(index),
        member: RecordMember {
            name: None,
            type_ref: base.type_ref,
            layout: base.layout,
            accessibility: base.accessibility,
            artificial: false,
            embedded: false,
            declaration: None,
        },
        virtual_base: base.virtuality == microscope_core::BaseClassVirtuality::Virtual,
        then: None,
    }
}

const fn dereference_reference(
    context: VariableContext,
    target_type: TypeId,
    target: crate::model::DereferenceTarget,
) -> DereferenceReference {
    DereferenceReference {
        stop_id: context.stop_id,
        context: context.context,
        frame: context.frame,
        module: context.module,
        image: context.image,
        context_address: context.address,
        target_type,
        target,
    }
}

pub(in crate::debug_info) fn array_byte_offset(
    step: &PathStep,
    indices: &[i128],
) -> Result<Option<i64>> {
    let PathStep::ArrayIndex {
        dimensions,
        ordering,
        element_size,
    } = step
    else {
        return Ok(None);
    };

    element_byte_offset(dimensions, *ordering, indices, *element_size).map(Some)
}

pub(super) fn element_byte_offset(
    dimensions: &[ArrayDimension],
    ordering: ArrayOrdering,
    indices: &[i128],
    element_size: u64,
) -> Result<i64> {
    if indices.len() != dimensions.len() {
        return Err(Error::InvalidValueExpression(format!(
            "an array of {} dimensions takes as many indices, not {}",
            dimensions.len(),
            indices.len()
        )));
    }

    let mut position = Vec::with_capacity(indices.len());

    for (index, dimension) in indices.iter().copied().zip(dimensions.iter()) {
        let relative = index
            .checked_sub(dimension.lower_bound)
            .and_then(|relative| u64::try_from(relative).ok())
            .filter(|relative| *relative < dimension.count)
            .ok_or(Error::ValueIndexOutOfBounds {
                index,
                lower_bound: dimension.lower_bound,
                count: dimension.count,
            })?;
        position.push((relative, dimension.count));
    }

    if ordering == ArrayOrdering::ColumnMajor {
        position.reverse();
    }

    let mut linear = 0_u64;

    for (relative, count) in position {
        linear = linear
            .checked_mul(count)
            .and_then(|value| value.checked_add(relative))
            .ok_or_else(|| {
                Error::InvalidValueExpression("array element index overflows".to_owned())
            })?;
    }

    linear
        .checked_mul(element_size)
        .and_then(|offset| i64::try_from(offset).ok())
        .ok_or_else(|| Error::InvalidValueExpression("array element offset overflows".to_owned()))
}

pub(super) fn array_source_indices(dimensions: &[ArrayDimension], index: u64) -> Result<Vec<i128>> {
    let mut indices = vec![0_i128; dimensions.len()];
    let mut remaining = index;

    for (source_index, dimension) in indices.iter_mut().zip(dimensions).rev() {
        if dimension.count == 0 {
            return Err(Error::debug_info(DwarfError::MalformedVariable(
                "a non-empty array page has a zero-sized dimension".into(),
            )));
        }

        let relative = remaining % dimension.count;
        remaining /= dimension.count;
        *source_index = dimension
            .lower_bound
            .checked_add(i128::from(relative))
            .ok_or_else(|| {
                Error::debug_info(DwarfError::MalformedVariable(
                    "array source index overflows".into(),
                ))
            })?;
    }

    Ok(indices)
}

pub(super) fn static_member_layout_is_valid(
    record_size: Option<u64>,
    member_size: Option<u64>,
    layout: RecordMemberLayout,
) -> bool {
    match layout {
        RecordMemberLayout::ByteOffset(offset) => {
            let Some(record_size) = record_size else {
                return false;
            };

            offset <= record_size
                && member_size.is_none_or(|size| {
                    offset
                        .checked_add(size)
                        .is_some_and(|end| end <= record_size)
                })
        }

        RecordMemberLayout::BitRange {
            bit_offset,
            bit_size,
        } => record_size.is_some_and(|record_size| {
            record_size.checked_mul(8).is_some_and(|record_bits| {
                bit_offset
                    .checked_add(bit_size)
                    .is_some_and(|end| end <= record_bits)
            })
        }),
        RecordMemberLayout::Runtime => true,
    }
}

fn symbolic(
    value: IntegerValue,
    enumerators: &[microscope_core::Enumerator],
    origin: microscope_core::EnumerationOrigin,
    byte_size: u64,
) -> VariableValue {
    let exact = enumerators
        .iter()
        .filter(|enumerator| enumerator.value == value)
        .cloned()
        .collect::<Vec<_>>();
    let language = origin == microscope_core::EnumerationOrigin::Language;
    if !exact.is_empty() || (language && !are_flags(enumerators)) {
        return VariableValue::Enumeration {
            value,
            matches: exact.into(),
        };
    }

    let mask = u32::try_from(byte_size.saturating_mul(8))
        .ok()
        .and_then(|bits| 1_u128.checked_shl(bits))
        .map_or(u128::MAX, |limit| limit - 1);
    let bits = |value: IntegerValue| match value {
        IntegerValue::Signed(value) => value.cast_unsigned() & mask,
        IntegerValue::Unsigned(value) => value & mask,
    };

    let mut remaining = bits(value);
    let mut flags = Vec::new();

    for enumerator in enumerators {
        let flag = bits(enumerator.value);
        if flag.is_power_of_two() && remaining & flag != 0 {
            remaining &= !flag;
            flags.push(enumerator.clone());
        }
    }

    if remaining == 0 && !flags.is_empty() {
        return VariableValue::Enumeration {
            value,
            matches: flags.into(),
        };
    }

    if language {
        return VariableValue::Enumeration {
            value,
            matches: Arc::from([]),
        };
    }

    VariableValue::Scalar(match value {
        IntegerValue::Signed(value) => ScalarValue::Signed(value),
        IntegerValue::Unsigned(value) => ScalarValue::Unsigned(value),
    })
}

fn are_flags(enumerators: &[microscope_core::Enumerator]) -> bool {
    let value = |enumerator: &microscope_core::Enumerator| match enumerator.value {
        IntegerValue::Signed(value) => u128::try_from(value).ok(),
        IntegerValue::Unsigned(value) => Some(value),
    };

    let mut bits = 0_u128;
    let mut zero = false;

    for enumerator in enumerators {
        match value(enumerator) {
            Some(0) => zero = true,
            Some(bit) if bit.is_power_of_two() => bits |= bit,
            _ => return false,
        }
    }

    bits.count_ones() >= 2 && !(zero && bits == 0b11)
}

impl DwarfVariableInfo {
    pub(super) fn storage_of(&self, object: Object<'_>) -> ObjectStorage {
        let ranges = self.visible_ranges(object);
        let Some(location) = object.location() else {
            return ObjectStorage {
                class: StorageClass::NotMemory,
                ranges,
            };
        };

        let tables = self.locations();
        let location = tables.list(location);
        let mut uses = BTreeSet::new();

        for (_, expression) in location.entries() {
            if self.expression_uses(expression, &mut uses).is_err() {
                return ObjectStorage {
                    class: StorageClass::NotMemory,
                    ranges,
                };
            }
        }

        let class = if uses.contains(&ExpressionUse::ThreadLocal) {
            StorageClass::ThreadLocal
        } else if uses.contains(&ExpressionUse::Dereference) || object.escaped().is_some() {
            StorageClass::Indirect
        } else if uses.contains(&ExpressionUse::RegisterValue)
            || uses.contains(&ExpressionUse::Computed)
            || location.is_empty()
        {
            StorageClass::NotMemory
        } else if uses.contains(&ExpressionUse::Frame) {
            let one_place = |list: super::location::LocationList<'_>| {
                let mut entries = list.entries().map(|(_, expression)| expression.bytes());
                entries
                    .next()
                    .is_none_or(|first| entries.all(|bytes| bytes == first))
            };

            let single_frame_base = match object.frame_base() {
                Metadata::Value(frame_base) => one_place(tables.list(frame_base)),
                Metadata::Absent(_) => true,
                Metadata::Malformed(_) => false,
            };

            StorageClass::Frame {
                stable: one_place(location) && single_frame_base,
                moving_stack: location.entries().any(|(_, expression)| {
                    tables.unit_language(expression.unit()) == Some(gimli::DW_LANG_Go)
                }),
            }
        } else {
            StorageClass::Static
        };

        ObjectStorage { class, ranges }
    }

    fn expression_uses(
        &self,
        expression: Expression<'_>,
        uses: &mut BTreeSet<ExpressionUse>,
    ) -> std::result::Result<(), gimli::Error> {
        let reader = gimli::EndianSlice::new(expression.bytes(), self.endian);
        let mut operations = gimli::Expression(reader).operations(expression.encoding());

        while let Some(operation) = operations.next()? {
            uses.extend(match operation {
                gimli::Operation::TLS => Some(ExpressionUse::ThreadLocal),
                gimli::Operation::Deref { .. } => Some(ExpressionUse::Dereference),
                gimli::Operation::FrameOffset { .. }
                | gimli::Operation::RegisterOffset { .. }
                | gimli::Operation::CallFrameCFA => Some(ExpressionUse::Frame),
                gimli::Operation::Register { .. } => Some(ExpressionUse::RegisterValue),
                gimli::Operation::StackValue
                | gimli::Operation::ImplicitValue { .. }
                | gimli::Operation::ImplicitPointer { .. }
                | gimli::Operation::Piece { .. }
                | gimli::Operation::EntryValue { .. } => Some(ExpressionUse::Computed),
                _ => None,
            });
        }

        Ok(())
    }

    pub(super) fn type_info(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>> {
        type_info_from(&*self.types, id)
    }

    pub(super) fn value_shape(
        &self,
        id: TypeId,
    ) -> std::result::Result<ValueShape, ValueShapeError> {
        value_shape_from(&*self.types, id)
    }

    pub(super) fn function_at(&self, address: ImageAddress) -> Option<VariableFunction<'_>> {
        self.catalog().function_at(address)
    }

    fn transparent_type(
        &self,
        id: TypeId,
    ) -> std::result::Result<(TypeId, &TypeInfo), ValueShapeError> {
        transparent_type_from(&*self.types, id)
    }

    fn is_code(&self, id: TypeId) -> bool {
        self.transparent_type(id)
            .is_ok_and(|(_, info)| matches!(info.kind, TypeKind::Signature { .. }))
    }

    fn validate_static_member_layout(&self, record: TypeId, member: &RecordMember) -> Result<()> {
        let record_size = self.type_info(record).ok().and_then(|info| info.byte_size);
        let member_size = self
            .type_info(member.type_ref.id)
            .ok()
            .and_then(|info| info.byte_size);
        if !static_member_layout_is_valid(record_size, member_size, member.layout) {
            return Err(Error::debug_info(DwarfError::MalformedVariable(
                "record member extends beyond its containing object".into(),
            )));
        }

        Ok(())
    }

    fn member_paths(
        &self,
        aggregate: TypeId,
        name: &str,
        work: &mut usize,
        depth: usize,
        enclosing: &mut Vec<TypeId>,
    ) -> Result<Vec<Vec<MemberHop>>> {
        *work += 1;
        if *work > MAX_MEMBER_SEARCH || depth > MAX_AGGREGATE_DEPTH {
            return Err(Error::InvalidValueExpression(
                "looking up a member through anonymous members and base classes exceeds its limit"
                    .to_owned(),
            ));
        }

        let malformed = |description| Error::debug_info(DwarfError::MalformedVariable(description));
        let info = self.type_info(aggregate).map_err(malformed)?;
        let (members, bases): (&[RecordMember], &[microscope_core::BaseClass]) = match &info.kind {
            TypeKind::Record { members, bases, .. } => (members, bases),
            TypeKind::Union { members, .. } => (members, &[]),
            _ => return Ok(Vec::new()),
        };

        let hop = |index, member: &RecordMember| MemberHop {
            aggregate,
            child: DynamicAggregateChild::Member(index),
            member: member.clone(),
            virtual_base: false,
            then: None,
        };

        let mut found = members
            .iter()
            .enumerate()
            .filter(|(_, member)| !member.artificial && member.name.as_deref() == Some(name))
            .map(|(index, member)| vec![hop(index, member)])
            .collect::<Vec<_>>();

        for (index, member) in members.iter().enumerate() {
            if member.name.is_some() || member.artificial || !found.is_empty() {
                continue;
            }

            let Ok((inner, _)) = self.transparent_type(member.type_ref.id) else {
                continue;
            };

            for path in self.member_paths(inner, name, work, depth + 1, enclosing)? {
                let mut whole = vec![hop(index, member)];
                whole.extend(path);
                found.push(whole);
            }
        }

        if !found.is_empty() {
            return Ok(found);
        }

        enclosing.push(aggregate);
        let promoted = self.promoted_paths(aggregate, members, name, work, depth, enclosing);
        enclosing.pop();
        let promoted = promoted?;
        if !promoted.is_empty() {
            return Ok(promoted);
        }

        for (index, base) in bases.iter().enumerate() {
            let Ok((inner, _)) = self.transparent_type(base.type_ref.id) else {
                continue;
            };

            for path in self.member_paths(inner, name, work, depth + 1, enclosing)? {
                let mut whole = vec![base_hop(aggregate, index, base)];
                whole.extend(path);
                found.push(whole);
            }
        }

        Ok(found)
    }

    fn promoted_paths(
        &self,
        aggregate: TypeId,
        members: &[RecordMember],
        name: &str,
        work: &mut usize,
        depth: usize,
        enclosing: &mut Vec<TypeId>,
    ) -> Result<Vec<Vec<MemberHop>>> {
        let mut found: Vec<Vec<MemberHop>> = Vec::new();

        for (index, member) in members.iter().enumerate() {
            if !member.embedded || member.artificial {
                continue;
            }

            let Ok((inner, info)) = self.transparent_type(member.type_ref.id) else {
                continue;
            };

            let (record, then) = match &info.kind {
                TypeKind::Pointer {
                    target: Some(target),
                    address_class,
                } => {
                    let Ok((record, _)) = self.transparent_type(target.id) else {
                        continue;
                    };

                    let Some(byte_size) = supported_shape(indirection_byte_size(
                        info.byte_size,
                        *address_class,
                        "pointer",
                    ))?
                    else {
                        continue;
                    };

                    let step = PathStep::Dereference {
                        target: target.id,
                        byte_size,
                        address_class: *address_class,
                    };

                    (record, Some(step))
                }
                _ => (inner, None),
            };

            if enclosing.contains(&record) {
                continue;
            }

            for path in self.member_paths(record, name, work, depth + 1, enclosing)? {
                let mut whole = vec![MemberHop {
                    aggregate,
                    child: DynamicAggregateChild::Member(index),
                    member: member.clone(),
                    virtual_base: false,
                    then: then.clone(),
                }];
                whole.extend(path);
                found.push(whole);
            }
        }

        if let Some(shallowest) = found.iter().map(Vec::len).min() {
            found.retain(|path| path.len() == shallowest);
        }

        Ok(found)
    }

    fn base_paths(
        &self,
        aggregate: TypeId,
        is_target: &dyn Fn(TypeId) -> bool,
        work: &mut usize,
        depth: usize,
    ) -> Result<Vec<Vec<MemberHop>>> {
        *work += 1;
        if *work > MAX_MEMBER_SEARCH || depth > MAX_AGGREGATE_DEPTH {
            return Err(Error::InvalidValueExpression(
                "looking up a base class exceeds its limit".to_owned(),
            ));
        }

        let malformed = |description| Error::debug_info(DwarfError::MalformedVariable(description));
        let info = self.type_info(aggregate).map_err(malformed)?;
        let TypeKind::Record { bases, .. } = &info.kind else {
            return Ok(Vec::new());
        };

        let mut found = Vec::new();

        for (index, base) in bases.iter().enumerate() {
            let Ok((inner, _)) = self.transparent_type(base.type_ref.id) else {
                continue;
            };

            let hop = base_hop(aggregate, index, base);
            if is_target(base.type_ref.id) || is_target(inner) {
                found.push(vec![hop]);
                continue;
            }

            for path in self.base_paths(inner, is_target, work, depth + 1)? {
                let mut whole = vec![hop.clone()];
                whole.extend(path);
                found.push(whole);
            }
        }

        Ok(found)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "each step keeps the typed failure of every type shape it meets"
    )]
    pub fn plan_step(&self, from: TypeId, step: Step<'_>) -> Result<PlannedStep> {
        enum AggregateMembers<'a> {
            Direct,
            Variant {
                common_members: &'a [RecordMember],
                discriminant: &'a VariantDiscriminant,
                variants: &'a Arc<[Variant]>,
            },
        }

        let malformed = |description| Error::debug_info(DwarfError::MalformedVariable(description));
        let planned = |steps, consumed, result| PlannedStep {
            steps,
            consumed,
            result,
        };

        let unsupported = || {
            PathStep::Unavailable(
                microscope_core::UnsupportedVariableFeature::TypeRepresentation.into(),
            )
        };
        let mut steps = Vec::new();

        match step {
            Step::Deref if self.type_facts().dictionary_index(from).is_some() => {
                let reason = VariableUnavailableReason::ValueAccess(
                    microscope_core::ValueAccessUnavailableReason::UnspecifiedPointee,
                );
                Ok(planned(vec![PathStep::Unavailable(reason)], 0, None))
            }
            Step::Deref => {
                let Some((_canonical, info)) = supported_shape(self.transparent_type(from))? else {
                    return Ok(planned(vec![unsupported()], 0, None));
                };

                let (target, address_class) = match &info.kind {
                    TypeKind::Pointer {
                        target: Some(target),
                        address_class,
                    }
                    | TypeKind::Reference {
                        target,
                        address_class,
                        ..
                    } => (target.id, *address_class),
                    TypeKind::Pointer { target: None, .. } => {
                        let reason = VariableUnavailableReason::ValueAccess(
                            microscope_core::ValueAccessUnavailableReason::UnspecifiedPointee,
                        );
                        return Ok(planned(vec![PathStep::Unavailable(reason)], 0, None));
                    }
                    _ => {
                        let reason = VariableUnavailableReason::ValueAccess(
                            microscope_core::ValueAccessUnavailableReason::NotPointerOrReference,
                        );
                        return Ok(planned(vec![PathStep::Unavailable(reason)], 0, None));
                    }
                };

                match supported_shape(indirection_byte_size(
                    info.byte_size,
                    address_class,
                    "pointer or reference",
                ))? {
                    Some(byte_size) => steps.push(PathStep::Dereference {
                        target,
                        byte_size,
                        address_class,
                    }),
                    None => steps.push(unsupported()),
                }

                Ok(planned(steps, 0, Some(target)))
            }
            Step::Base(target) => {
                let type_name = || {
                    self.type_info(from)
                        .map(|info| Arc::clone(&info.name))
                        .map_err(malformed)
                };

                let Some((aggregate, _)) = supported_shape(self.transparent_type(from))? else {
                    return Ok(planned(vec![unsupported()], 0, None));
                };

                let paths = self.base_paths(aggregate, target.is_target, &mut 0, 0)?;
                let Some(path) = one_subobject(&paths) else {
                    let base = Arc::from(target.name);
                    let type_name = type_name()?;
                    return Err(if paths.is_empty() {
                        Error::BaseNotFound { base, type_name }
                    } else {
                        Error::AmbiguousBase { base, type_name }
                    });
                };

                let result = self.plan_hops(path, &mut steps)?;
                Ok(planned(steps, 0, result))
            }
            Step::Index { available } => {
                let source_info = self.type_info(from).map_err(malformed)?;
                let Some((canonical, info)) = supported_shape(self.transparent_type(from))? else {
                    return Ok(planned(vec![unsupported()], 1, None));
                };

                let (element, consumed) = match &info.kind {
                    TypeKind::RuntimeArray {
                        element,
                        dimensions,
                        ..
                    } => {
                        if available < dimensions.len() {
                            return Err(Error::IncompleteArrayIndex {
                                type_name: Arc::clone(&source_info.name),
                                expected: dimensions.len(),
                                supplied: available,
                            });
                        }

                        steps.push(PathStep::RuntimeArrayIndex { array: canonical });
                        return Ok(planned(steps, dimensions.len(), Some(element.id)));
                    }

                    TypeKind::Array {
                        element,
                        dimensions,
                        ..
                    } => {
                        if available < dimensions.len() {
                            return Err(Error::IncompleteArrayIndex {
                                type_name: Arc::clone(&source_info.name),
                                expected: dimensions.len(),
                                supplied: available,
                            });
                        }

                        (element.id, dimensions.len())
                    }
                    TypeKind::Slice { element, .. } => (element.id, 1),
                    _ => {
                        return Err(Error::IndexAccessOnNonIndexable {
                            type_name: Arc::clone(&source_info.name),
                        });
                    }
                };

                let Some(element_shape) = supported_shape(self.value_shape(element))? else {
                    return Ok(planned(vec![unsupported()], consumed, Some(element)));
                };

                let element_size = element_shape.byte_size();

                match &info.kind {
                    TypeKind::Array {
                        dimensions,
                        ordering,
                        ..
                    } => steps.push(PathStep::ArrayIndex {
                        dimensions: Arc::clone(dimensions),
                        ordering: *ordering,
                        element_size,
                    }),
                    TypeKind::Slice { words, .. } => {
                        let descriptor_size = info
                            .byte_size
                            .ok_or_else(|| malformed("slice descriptor has no byte size".into()))?;
                        steps.push(PathStep::SliceIndex {
                            element_size,
                            descriptor_size,
                            words: *words,
                        });
                    }
                    _ => {
                        return Err(Error::internal(
                            "only arrays and slices were accepted as indexable",
                        ));
                    }
                }

                Ok(planned(steps, consumed, Some(element)))
            }
            Step::Member(member_name) => {
                let mut current = from;
                let mut indirections = HashSet::new();
                let (aggregate, aggregate_members) = loop {
                    let source_info = self.type_info(current).map_err(malformed)?;
                    let Some((canonical, info)) = supported_shape(self.transparent_type(current))?
                    else {
                        steps.push(unsupported());
                        return Ok(planned(steps, 0, None));
                    };

                    match &info.kind {
                        TypeKind::Pointer {
                            target: Some(target),
                            address_class,
                        }
                        | TypeKind::Reference {
                            target,
                            address_class,
                            ..
                        } => {
                            if !indirections.insert(canonical) || steps.len() >= MAX_AGGREGATE_DEPTH
                            {
                                return Err(Error::InvalidValueExpression(
                                    "pointer traversal exceeds its limit or contains a cycle"
                                        .to_owned(),
                                ));
                            }

                            match supported_shape(indirection_byte_size(
                                info.byte_size,
                                *address_class,
                                "pointer or reference",
                            ))? {
                                Some(byte_size) => steps.push(PathStep::Dereference {
                                    target: target.id,
                                    byte_size,
                                    address_class: *address_class,
                                }),
                                None => steps.push(unsupported()),
                            }

                            current = target.id;
                        }
                        TypeKind::Record { .. } | TypeKind::Union { .. } => {
                            break (canonical, AggregateMembers::Direct);
                        }

                        TypeKind::Variant {
                            common_members,
                            discriminant,
                            variants,
                            ..
                        } => {
                            break (
                                canonical,
                                AggregateMembers::Variant {
                                    common_members,
                                    discriminant: discriminant.as_ref(),
                                    variants,
                                },
                            );
                        }
                        _ => {
                            return Err(Error::MemberAccessOnNonRecord {
                                member: member_name.to_owned(),
                                type_name: Arc::clone(&source_info.name),
                            });
                        }
                    }
                };

                let lookup_failure = |found: usize| {
                    let type_name = match self.type_info(aggregate) {
                        Ok(info) => Arc::clone(&info.name),
                        Err(description) => return malformed(description),
                    };

                    let member = member_name.to_owned();
                    if found == 0 {
                        Error::MemberNotFound { member, type_name }
                    } else {
                        Error::AmbiguousMember {
                            member,
                            type_name,
                            candidates: Vec::new(),
                        }
                    }
                };

                let AggregateMembers::Variant {
                    common_members,
                    discriminant,
                    variants,
                } = aggregate_members
                else {
                    let paths =
                        self.member_paths(aggregate, member_name, &mut 0, 0, &mut Vec::new())?;
                    let Some(path) = one_subobject(&paths) else {
                        if paths.len() > 1 {
                            return Err(Error::AmbiguousMember {
                                member: member_name.to_owned(),
                                type_name: self
                                    .type_info(aggregate)
                                    .map(|info| Arc::clone(&info.name))
                                    .map_err(malformed)?,
                                candidates: paths.iter().map(|path| self.path_text(path)).collect(),
                            });
                        }

                        return Err(lookup_failure(paths.len()));
                    };

                    let result = self.plan_hops(path, &mut steps)?;
                    return Ok(planned(steps, 0, result));
                };

                let named = |member: &&RecordMember| {
                    !member.artificial && member.name.as_deref() == Some(member_name)
                };

                let mut matching = common_members
                    .iter()
                    .enumerate()
                    .filter(|(_, member)| named(member))
                    .map(|(index, member)| (DynamicAggregateChild::Member(index), None, member))
                    .collect::<Vec<_>>();

                for (variant_index, variant) in variants.iter().enumerate() {
                    matching.extend(
                        variant
                            .members
                            .iter()
                            .enumerate()
                            .filter(|(_, member)| named(member))
                            .map(|(member_index, member)| {
                                (
                                    DynamicAggregateChild::VariantMember {
                                        variant: variant_index,
                                        member: member_index,
                                    },
                                    Some((
                                        variant_index,
                                        discriminant.clone(),
                                        Arc::clone(variants),
                                    )),
                                    member,
                                )
                            }),
                    );
                }

                let [(child, required_variant, member)] = matching.as_slice() else {
                    return Err(lookup_failure(matching.len()));
                };

                self.validate_static_member_layout(aggregate, member)?;
                steps.push(PathStep::Member(Box::new(PlannedMemberStep {
                    aggregate,
                    child: *child,
                    member: (*member).clone(),
                    required_variant: required_variant.clone(),
                })));

                Ok(planned(steps, 0, Some(member.type_ref.id)))
            }
        }
    }

    fn plan_hops(&self, path: &[MemberHop], steps: &mut Vec<PathStep>) -> Result<Option<TypeId>> {
        for hop in path {
            self.validate_static_member_layout(hop.aggregate, &hop.member)?;
            steps.push(PathStep::Member(Box::new(PlannedMemberStep {
                aggregate: hop.aggregate,
                child: hop.child,
                member: hop.member.clone(),
                required_variant: None,
            })));
            steps.extend(hop.then.clone());
        }

        Ok(path.last().map(|hop| hop.member.type_ref.id))
    }

    fn path_text(&self, path: &[MemberHop]) -> String {
        path.iter()
            .filter_map(|hop| match (&hop.member.name, hop.child) {
                (Some(name), _) => Some(name.to_string()),
                (None, DynamicAggregateChild::Base(_)) => self
                    .type_info(hop.member.type_ref.id)
                    .ok()
                    .map(|info| info.name.to_string()),
                (None, _) => None,
            })
            .collect::<Vec<_>>()
            .join(".")
    }
}

mod children;
mod locate;
mod materialize;

pub(super) use materialize::{data_object, implicit_pointer_range, inspected_value};
