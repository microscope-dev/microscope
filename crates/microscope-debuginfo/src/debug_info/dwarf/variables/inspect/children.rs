//! Paginated child-value resolution for records, unions, variants, arrays,
//! slices, complex scalars, and closures.

use super::{
    Accessibility, Arc, ArrayOrdering, BaseTypeEncoding, DwarfError, DwarfVariableInfo,
    DynamicAggregateChild, Error, EvaluateError, FrameBaseCache, InspectionBudget,
    MAX_EVALUATION_MEMORY_BYTES, RecordMember, RecordMemberLayout, Result, TypeId, TypeReference,
    ValueChildPage, ValueChildRelationship, ValueChildrenReference, ValueShape, ValueStorage,
    VariableContext, VariableRuntime, VariableUnavailableReason, array_source_indices,
    decode_address, element_byte_offset, element_offset, shape_error, storage,
};

type AggregateLayout<'a> = (
    TypeId,
    &'a [microscope_core::BaseClass],
    &'a [RecordMember],
    Option<(usize, &'a [RecordMember])>,
);

pub(super) fn value_child_page(
    info: &DwarfVariableInfo,
    reference: &ValueChildrenReference,
    offset: u64,
    limit: u32,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> Result<ValueChildPage> {
    let context = VariableContext {
        stop_id: reference.stop_id,
        context: reference.context,
        frame: reference.frame,
        module: reference.module,
        image: reference.image,
        address: reference.context_address,
    };

    let (storage, storage_failure) = resolve_child_page_storage(info, reference, runtime, budget);
    let shape = resolve_child_page_shape(info, reference)?;
    let captures =
        resolve_closure_captures(info, &shape, &storage, reference.image, runtime, budget)?;

    if expected_child_total(&shape, captures.as_deref(), reference) != Some(reference.total) {
        return Err(Error::debug_info(DwarfError::MalformedVariable(
            "value child capability does not match its aggregate metadata".into(),
        )));
    }

    let full_requested_end = reference.total.min(offset.saturating_add(u64::from(limit)));
    if offset >= full_requested_end {
        return Ok(empty_child_page(reference, offset, budget));
    }

    let requested_end =
        full_requested_end.min(offset.saturating_add(budget.remaining_value_nodes()));
    if requested_end == offset {
        let _ = budget.consume_value_nodes(1);
        return Ok(empty_child_page(reference, offset, budget));
    }

    let page_len = usize::try_from(requested_end - offset)
        .map_err(|_| Error::internal("child page length exceeds usize"))?;
    let mut children = Vec::with_capacity(page_len);

    let linear_storage = if storage_failure.is_some() {
        None
    } else {
        prefetch_linear_child_storage(
            info,
            &shape,
            &storage,
            reference,
            offset,
            requested_end,
            runtime,
            budget,
        )
    };
    let complex_parts = complex_part_members(info, &shape, reference.image);
    let aggregate = aggregate_layout(&shape, reference, complex_parts.as_ref())?;

    for index in offset..requested_end {
        if budget.consume_value_nodes(1).is_err() {
            break;
        }

        let (relationship, type_id, child_storage) = if let Some(captures) = &captures {
            resolve_capture_child(
                info,
                &storage,
                shape.byte_size(),
                captures,
                index,
                runtime,
                budget,
            )?
        } else if let Some(aggregate) = aggregate {
            resolve_aggregate_child(info, &storage, aggregate, index, runtime, budget)?
        } else {
            resolve_sequence_child(
                info,
                &shape,
                &storage,
                linear_storage.as_ref(),
                reference,
                offset,
                index,
            )?
        };

        let child_storage = storage_failure
            .clone()
            .map_or(child_storage, std::result::Result::Err);
        children.push(info.materialize_child(
            relationship,
            type_id,
            child_storage,
            context,
            runtime,
            budget,
        )?);

        if budget.exhaustion().is_some() {
            children.pop();
            break;
        }
    }

    if requested_end < full_requested_end && budget.exhaustion().is_none() {
        let _ = budget.consume_value_nodes(1);
    }

    Ok(ValueChildPage {
        stop_id: reference.stop_id,
        offset,
        total: reference.total,
        children: children.into(),
        completion: budget.completion(),
        usage: budget.usage(),
    })
}

fn resolve_closure_captures(
    info: &DwarfVariableInfo,
    shape: &ValueShape,
    storage: &ValueStorage,
    image: microscope_core::ModuleImageId,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> Result<Option<Vec<(RecordMember, bool)>>> {
    match shape {
        ValueShape::Function { byte_size } => Ok(Some(
            info.closure_captures(storage, *byte_size, runtime, budget)?
                .iter()
                .map(|capture| info.capture_member(capture, image))
                .collect::<Result<Vec<_>>>()?,
        )),
        _ => Ok(None),
    }
}

fn resolve_child_page_storage(
    info: &DwarfVariableInfo,
    reference: &ValueChildrenReference,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> (ValueStorage, Option<EvaluateError>) {
    let storage = reference.storage.clone();
    if let ValueStorage::ImplicitPointer {
        debug_info_offset,
        byte_offset,
    } = storage
    {
        let mut frame_base = FrameBaseCache::Empty;
        match info.resolve_implicit_pointer(
            debug_info_offset,
            byte_offset,
            reference.target_type,
            reference.context_address,
            runtime,
            &mut frame_base,
            budget,
        ) {
            Ok(resolved) => (resolved, None),
            Err(error) => (storage, Some(error)),
        }
    } else {
        (storage, None)
    }
}

fn resolve_child_page_shape(
    info: &DwarfVariableInfo,
    reference: &ValueChildrenReference,
) -> Result<ValueShape> {
    let shape = info
        .value_shape(reference.target_type)
        .map_err(shape_error)?;
    match (shape, &reference.placement) {
        (
            ValueShape::RuntimeArray {
                element, ordering, ..
            },
            Some(placement),
        ) => Ok(ValueShape::Array {
            element,
            dimensions: Arc::clone(&placement.dimensions),
            ordering,
            byte_size: 0,
        }),
        (ValueShape::RuntimeArray { .. }, None) => {
            Err(Error::debug_info(DwarfError::MalformedVariable(
                "an array bounded at run time has no bounds for its children".into(),
            )))
        }
        (shape, _) => Ok(shape),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "prefetches contiguous array/slice element memory for one requested child page"
)]
fn prefetch_linear_child_storage(
    info: &DwarfVariableInfo,
    shape: &ValueShape,
    storage: &ValueStorage,
    reference: &ValueChildrenReference,
    offset: u64,
    requested_end: u64,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> Option<ValueStorage> {
    let element = match shape {
        ValueShape::Array { .. } if reference.placement.is_some() => return None,
        ValueShape::Array {
            dimensions,
            ordering: ArrayOrdering::ColumnMajor,
            ..
        } if dimensions.len() > 1 => return None,
        ValueShape::Array { element, .. } | ValueShape::Slice { element, .. } => *element,
        _ => return None,
    };
    if !matches!(storage, ValueStorage::Memory(_)) {
        return None;
    }
    let element_shape = info.value_shape(element).ok()?;
    let requires_bytes = matches!(
        element_shape,
        ValueShape::Scalar(_)
            | ValueShape::Enumeration { .. }
            | ValueShape::Indirection { .. }
            | ValueShape::Slice { .. }
    );
    if !requires_bytes {
        return None;
    }
    let stride = element_shape.byte_size();
    let count = requested_end - offset;
    let span = count
        .checked_sub(1)
        .and_then(|count| count.checked_mul(stride))
        .and_then(|prefix| prefix.checked_add(stride))
        .and_then(|span| usize::try_from(span).ok())?;
    let first = offset
        .checked_mul(stride)
        .and_then(|offset| i64::try_from(offset).ok())
        .and_then(|offset| storage::offset(storage.clone(), offset).ok())?;
    if span > MAX_EVALUATION_MEMORY_BYTES
        || budget.remaining_memory_reads() == 0
        || !u64::try_from(span).is_ok_and(|span| span <= budget.remaining_memory_bytes())
    {
        return None;
    }
    storage::read(&first, span, runtime, budget)
        .ok()
        .map(|(source, raw)| {
            let end = raw.len();
            ValueStorage::Bytes {
                source,
                raw,
                start: 0,
                end,
                address: storage::concrete_address(&first),
            }
        })
}

fn complex_part_members(
    info: &DwarfVariableInfo,
    shape: &ValueShape,
    image: microscope_core::ModuleImageId,
) -> Option<[RecordMember; 2]> {
    let ValueShape::Scalar(base) = shape else {
        return None;
    };
    let part = info.complex_part_type(base)?;
    let half = base.byte_size / 2;
    let member = |name: &str, offset| RecordMember {
        name: Some(name.into()),
        type_ref: TypeReference { image, id: part },
        layout: RecordMemberLayout::ByteOffset(offset),
        accessibility: Accessibility::Public,
        artificial: false,
        embedded: false,
        declaration: None,
    };
    Some([member("real", 0), member("imag", half)])
}

fn resolve_capture_child(
    info: &DwarfVariableInfo,
    storage: &ValueStorage,
    pointer_size: u64,
    captures: &[(RecordMember, bool)],
    index: u64,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> Result<(
    ValueChildRelationship,
    TypeId,
    std::result::Result<ValueStorage, EvaluateError>,
)> {
    let Some((member, by_reference)) = usize::try_from(index)
        .ok()
        .and_then(|index| captures.get(index))
    else {
        return Err(Error::internal("child index is past its captures"));
    };
    let RecordMemberLayout::ByteOffset(capture_offset) = member.layout else {
        return Err(Error::internal("captures are not located by their offset"));
    };
    let mut child_storage = i64::try_from(capture_offset)
        .map_err(|_| VariableUnavailableReason::EvaluationLimit.into())
        .and_then(|capture_offset| storage::offset(storage.clone(), capture_offset));

    if *by_reference {
        child_storage = child_storage.and_then(|slot| {
            let size = usize::try_from(pointer_size)
                .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
            let (_, raw) = storage::read(&slot, size, runtime, budget)?;
            let address = decode_address(&raw, pointer_size, info.target)?;
            if address.get() == 0 {
                return Err(VariableUnavailableReason::ValueAccess(
                    microscope_core::ValueAccessUnavailableReason::NullPointer,
                )
                .into());
            }
            Ok(ValueStorage::Memory(address))
        });
    }

    Ok((
        ValueChildRelationship::Member(member.clone()),
        member.type_ref.id,
        child_storage,
    ))
}

fn resolve_aggregate_child(
    info: &DwarfVariableInfo,
    storage: &ValueStorage,
    aggregate: AggregateLayout<'_>,
    index: u64,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> Result<(
    ValueChildRelationship,
    TypeId,
    std::result::Result<ValueStorage, EvaluateError>,
)> {
    let (aggregate_id, bases, members, variant) = aggregate;
    let index = usize::try_from(index)
        .map_err(|_| Error::internal("aggregate child index exceeds usize"))?;
    let (child, relationship, type_id, layout) = if let Some(base) = bases.get(index) {
        (
            DynamicAggregateChild::Base(index),
            ValueChildRelationship::Base(base.clone()),
            base.type_ref.id,
            base.layout,
        )
    } else {
        let index = index - bases.len();
        let (child, member) = if let Some(member) = members.get(index) {
            (DynamicAggregateChild::Member(index), member)
        } else {
            let Some((variant, variant_members)) = variant else {
                return Err(Error::debug_info(DwarfError::MalformedVariable(
                    "variant child capability has no active arm".into(),
                )));
            };
            let member = index - members.len();
            let Some(variant_member) = variant_members.get(member) else {
                return Err(Error::internal("child index is past its variant's members"));
            };
            (
                DynamicAggregateChild::VariantMember { variant, member },
                variant_member,
            )
        };
        (
            child,
            ValueChildRelationship::Member(member.clone()),
            member.type_ref.id,
            member.layout,
        )
    };

    let child_storage = info.aggregate_child_storage(
        storage,
        aggregate_id,
        child,
        type_id,
        layout,
        runtime,
        budget,
    );
    Ok((relationship, type_id, child_storage))
}

fn resolve_sequence_child(
    info: &DwarfVariableInfo,
    shape: &ValueShape,
    storage: &ValueStorage,
    linear_storage: Option<&ValueStorage>,
    reference: &ValueChildrenReference,
    offset: u64,
    index: u64,
) -> Result<(
    ValueChildRelationship,
    TypeId,
    std::result::Result<ValueStorage, EvaluateError>,
)> {
    let (ValueShape::Array { element, .. } | ValueShape::Slice { element, .. }) = shape else {
        return Err(Error::debug_info(DwarfError::MalformedVariable(
            "a non-aggregate value produced a child capability".into(),
        )));
    };

    let stride = info.value_shape(*element).map_err(shape_error)?.byte_size();
    let storage_index = if linear_storage.is_some() {
        index - offset
    } else {
        index
    };

    let mut child_storage = storage_index
        .checked_mul(stride)
        .and_then(|offset| i64::try_from(offset).ok())
        .ok_or_else(|| VariableUnavailableReason::EvaluationLimit.into())
        .and_then(|offset| {
            storage::offset(
                linear_storage.cloned().unwrap_or_else(|| storage.clone()),
                offset,
            )
        });
    let relationship = match shape {
        ValueShape::Array {
            dimensions,
            ordering,
            ..
        } => {
            let indices = array_source_indices(dimensions, index)?;

            if let Some(placement) = &reference.placement {
                let bounds = placement
                    .dimensions
                    .iter()
                    .map(|dimension| (dimension.lower_bound, Some(dimension.count)))
                    .collect::<Vec<_>>();
                child_storage = element_offset(&bounds, &placement.strides, &indices)
                    .and_then(|at| storage::offset(storage.clone(), at));
            } else if *ordering == ArrayOrdering::ColumnMajor {
                let at = element_byte_offset(dimensions, *ordering, &indices, stride)?;
                child_storage = storage::offset(storage.clone(), at);
            }

            ValueChildRelationship::ArrayElement {
                index,
                indices: indices.into(),
            }
        }
        _ => ValueChildRelationship::SliceElement { index },
    };

    Ok((relationship, *element, child_storage))
}

fn empty_child_page(
    reference: &ValueChildrenReference,
    offset: u64,
    budget: &InspectionBudget,
) -> ValueChildPage {
    ValueChildPage {
        stop_id: reference.stop_id,
        offset,
        total: reference.total,
        children: Arc::from([]),
        completion: budget.completion(),
        usage: budget.usage(),
    }
}

fn expected_child_total(
    shape: &ValueShape,
    captures: Option<&[(RecordMember, bool)]>,
    reference: &ValueChildrenReference,
) -> Option<u64> {
    match shape {
        ValueShape::Function { .. } => {
            captures.and_then(|captures| u64::try_from(captures.len()).ok())
        }
        ValueShape::Array { dimensions, .. } => dimensions
            .iter()
            .try_fold(1_u64, |total, dimension| total.checked_mul(dimension.count)),
        ValueShape::Slice { .. } => Some(reference.total),
        ValueShape::Record { members, bases, .. } => {
            u64::try_from(members.len().saturating_add(bases.len())).ok()
        }
        ValueShape::Union { members, .. } => u64::try_from(members.len()).ok(),
        ValueShape::Scalar(base) if base.encoding == BaseTypeEncoding::ComplexFloating => Some(2),
        ValueShape::Variant {
            common_members,
            bases,
            variants,
            ..
        } => {
            let active_members = reference.active_variant.map_or(Some(0), |active| {
                variants.get(active).map(|variant| variant.members.len())
            });
            active_members.and_then(|active_members| {
                u64::try_from(
                    bases
                        .len()
                        .saturating_add(common_members.len())
                        .saturating_add(active_members),
                )
                .ok()
            })
        }
        _ => None,
    }
}

fn aggregate_layout<'a>(
    shape: &'a ValueShape,
    reference: &ValueChildrenReference,
    complex_parts: Option<&'a [RecordMember; 2]>,
) -> Result<Option<AggregateLayout<'a>>> {
    Ok(match shape {
        ValueShape::Record {
            record,
            members,
            bases,
            ..
        } => Some((*record, &bases[..], &members[..], None)),
        ValueShape::Union { union, members, .. } => Some((*union, &[][..], &members[..], None)),
        ValueShape::Variant {
            aggregate,
            common_members,
            bases,
            variants,
            ..
        } => {
            let variant = reference
                .active_variant
                .map(|active| {
                    variants
                        .get(active)
                        .map(|variant| (active, &variant.members[..]))
                        .ok_or_else(|| Error::internal("the active variant is past the arms"))
                })
                .transpose()?;
            Some((*aggregate, &bases[..], &common_members[..], variant))
        }
        _ => complex_parts.map(|parts| (reference.target_type, &[][..], &parts[..], None)),
    })
}
