use crate::debug_info::dwarf::DwarfSet;
use std::borrow::Cow;
use std::sync::Arc;

use gimli::Reader as _;
use rayon::prelude::*;

use crate::debug_info::dwarf::{DieWalk, DwarfError, Reader, Units, unit_dwarf};
use microscope_core::{AddressRange, ImageAddress, VariableUnavailableReason};

use super::die::{ByteSize, base_type_encoding, byte_size_attribute};
use super::{ConstantValue, Metadata, MetadataAbsence, ValueDescription};

const MAX_PROCEDURES: usize = 64;

pub(super) use crate::image::locations::{
    EvaluationUnit, Expression, LocationList, LocationListId, LocationTables, LocationsBuilder,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ExpressionUse {
    ThreadLocal,
    Dereference,
    Frame,
    RegisterValue,
    Computed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LocationSelectionError {
    Unavailable(VariableUnavailableReason),
    Malformed(Arc<str>),
}

pub(super) fn select(
    list: LocationList<'_>,
    address: Option<ImageAddress>,
) -> std::result::Result<Option<Expression<'_>>, LocationSelectionError> {
    if let Some(address) = address {
        let mut specific = list
            .entries()
            .filter(|(range, _)| range.is_some_and(|range| range.contains(address)));

        if let Some((_, expression)) = specific.next() {
            if specific.next().is_some() {
                return Err(LocationSelectionError::Unavailable(
                    microscope_core::UnsupportedVariableFeature::AlternativeLocations.into(),
                ));
            }

            return Ok(Some(expression));
        }
    }

    let mut defaults = list.entries().filter(|(range, _)| range.is_none());
    let expression = defaults.next().map(|(_, expression)| expression);
    if defaults.next().is_some() {
        return Err(LocationSelectionError::Malformed(
            "multiple default locations were supplied".into(),
        ));
    }

    if address.is_none() && expression.is_none() && !list.is_empty() {
        return Err(LocationSelectionError::Unavailable(
            VariableUnavailableReason::NoInstructionContext,
        ));
    }

    Ok(expression)
}

fn too_large(_: crate::image::locations::TooLarge) -> DwarfError {
    DwarfError::MalformedVariable("the module's locations do not fit an image".into())
}

pub(super) fn copy_optional_location(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    value: Option<gimli::AttributeValue<Reader<'_>>>,
    absence: MetadataAbsence,
) -> Metadata<LocationListId> {
    let Some(value) = value else {
        return Metadata::Absent(absence);
    };

    match copy_location(dwarf, pool, unit_index, unit, value) {
        Ok(location) => Metadata::Value(location),
        Err(error) => Metadata::Malformed(error.to_string().into()),
    }
}

pub(super) fn copy_data_object_value(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Metadata<ValueDescription> {
    if let Some(location) = entry.attr_value(gimli::DW_AT_location) {
        return match copy_location(dwarf, pool, unit_index, unit, location) {
            Ok(location) => Metadata::Value(ValueDescription::Location(location)),
            Err(error) => Metadata::Malformed(error.to_string().into()),
        };
    }

    if let Some(value) = entry.attr_value(gimli::DW_AT_const_value) {
        return match copy_constant(value) {
            Ok(value) => Metadata::Value(ValueDescription::Constant(Box::new(value))),
            Err(error) => Metadata::Malformed(error),
        };
    }

    Metadata::Absent(MetadataAbsence::NoLocation)
}

pub(super) fn copy_data_object_value_with_origins(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    units: &Units<'_>,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    chain: &[(usize, gimli::DebuggingInformationEntry<Reader<'_>>)],
) -> Metadata<ValueDescription> {
    let value = copy_data_object_value(dwarf, pool, unit_index, unit, entry);
    if !matches!(value, Metadata::Absent(_)) {
        return value;
    }

    for (origin_unit, origin) in chain {
        let value = copy_data_object_value(
            dwarf,
            pool,
            *origin_unit,
            super::unit_at(units, *origin_unit),
            origin,
        );
        if !matches!(value, Metadata::Absent(_)) {
            return value;
        }
    }

    Metadata::Absent(MetadataAbsence::NoLocation)
}

fn copy_constant(
    value: gimli::AttributeValue<Reader<'_>>,
) -> std::result::Result<ConstantValue, Arc<str>> {
    Ok(match value {
        gimli::AttributeValue::Data1(value) => ConstantValue::Fixed(u128::from(value)),
        gimli::AttributeValue::Data2(value) => ConstantValue::Fixed(u128::from(value)),
        gimli::AttributeValue::Data4(value) => ConstantValue::Fixed(u128::from(value)),
        gimli::AttributeValue::Data8(value) => ConstantValue::Fixed(u128::from(value)),
        gimli::AttributeValue::Data16(value) => ConstantValue::Fixed(value),
        gimli::AttributeValue::Udata(value) => ConstantValue::Unsigned(u128::from(value)),
        gimli::AttributeValue::Sdata(value) => ConstantValue::Signed(i128::from(value)),
        gimli::AttributeValue::Block(value) => ConstantValue::Bytes(Arc::from(
            value
                .to_slice()
                .map_err(|error| Arc::from(error.to_string()))?
                .into_owned(),
        )),
        _ => return Err("unsupported DW_AT_const_value form".into()),
    })
}

fn copy_location(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    value: gimli::AttributeValue<Reader<'_>>,
) -> std::result::Result<LocationListId, DwarfError> {
    copy_location_with(dwarf, pool, unit_index, unit, value, copy_expression)
}

type CopyExpression = fn(
    &DwarfSet<'_>,
    &mut LocationsBuilder,
    usize,
    &gimli::Unit<Reader<'_>>,
    gimli::Expression<Reader<'_>>,
) -> std::result::Result<crate::image::locations::ExpressionId, DwarfError>;

fn copy_location_with(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    value: gimli::AttributeValue<Reader<'_>>,
    copy_expression: CopyExpression,
) -> std::result::Result<LocationListId, DwarfError> {
    if let Some(expression) = value.exprloc_value() {
        let expression = copy_expression(dwarf, pool, unit_index, unit, expression)?;
        return pool.list(&[(None, expression)]).map_err(too_large);
    }

    let mut locations = unit_dwarf(dwarf, unit)
        .attr_locations(unit, value)?
        .ok_or(DwarfError::UnsupportedReferenceForm)?;
    let mut entries = Vec::new();

    while let Some(raw) = locations.next_raw()? {
        let is_default = matches!(&raw, gimli::RawLocListEntry::DefaultLocation { .. });
        let Some(location) = locations.convert_raw(raw)? else {
            continue;
        };

        if is_default {
            entries.push((
                None,
                copy_expression(dwarf, pool, unit_index, unit, location.data)?,
            ));
            continue;
        }

        if location.range.begin > location.range.end {
            return Err(DwarfError::InvalidRange);
        }

        if location.range.begin < location.range.end
            && let Some(range) = dwarf.linked(unit, location.range)
        {
            entries.push((
                Some(AddressRange {
                    start: ImageAddress::new(range.begin),
                    end: ImageAddress::new(range.end),
                }),
                copy_expression(dwarf, pool, unit_index, unit, location.data)?,
            ));
        }
    }

    pool.list(&entries).map_err(too_large)
}

pub(super) fn copy_expression(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    expression: gimli::Expression<Reader<'_>>,
) -> std::result::Result<crate::image::locations::ExpressionId, DwarfError> {
    copy_expression_inner(dwarf, pool, unit_index, unit, expression, true)
}

fn copy_operations(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    expression: gimli::Expression<Reader<'_>>,
) -> std::result::Result<crate::image::locations::ExpressionId, DwarfError> {
    copy_expression_inner(dwarf, pool, unit_index, unit, expression, false)
}

fn copy_expression_inner(
    dwarf: &DwarfSet<'_>,
    pool: &mut LocationsBuilder,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'_>>,
    expression: gimli::Expression<Reader<'_>>,
    follow_calls: bool,
) -> std::result::Result<crate::image::locations::ExpressionId, DwarfError> {
    let encoding = unit.encoding();
    let mut addresses = indexed_addresses(dwarf, unit, &expression)?;
    let bytes: Cow<'_, [u8]> = expression.0.to_slice()?;
    let mut procedures = Vec::<(u64, Option<LocationListId>)>::new();

    if follow_calls {
        let mut pending = calls(unit, &bytes, encoding, expression.0.endian())?;
        while let Some(offset) = pending.pop() {
            if procedures.iter().any(|(known, _)| *known == offset) {
                continue;
            }

            if procedures.len() == MAX_PROCEDURES {
                return Err(DwarfError::MalformedVariable(
                    "an expression calls too many procedures".into(),
                ));
            }

            let Some(entry_offset) = gimli::DebugInfoOffset(
                usize::try_from(offset).map_err(|_| DwarfError::InvalidRange)?,
            )
            .to_unit_offset(&unit.header) else {
                continue;
            };

            let entry = unit.entry(entry_offset)?;
            let location = entry
                .attr_value(gimli::DW_AT_location)
                .map(|value| {
                    copy_location_with(dwarf, pool, unit_index, unit, value, copy_operations)
                })
                .transpose()?;

            if let Some(location) = location {
                let tables = pool.tables();
                for (_, called) in tables.list(location).entries() {
                    addresses.extend(called.addresses());
                    pending.extend(calls(
                        unit,
                        called.bytes(),
                        encoding,
                        expression.0.endian(),
                    )?);
                }
            }

            procedures.push((offset, location));
        }
    }

    pool.expression(
        &bytes,
        u32::try_from(unit_index).map_err(|_| DwarfError::InvalidRange)?,
        encoding,
        &addresses,
        &procedures,
    )
    .map_err(too_large)
}

fn indexed_addresses(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    expression: &gimli::Expression<Reader<'_>>,
) -> std::result::Result<Vec<(u64, u64)>, DwarfError> {
    let mut addresses = Vec::new();
    let mut operations = expression.operations(unit.encoding());

    while let Some(operation) = operations.next()? {
        let (gimli::Operation::AddressIndex { index } | gimli::Operation::ConstantIndex { index }) =
            operation
        else {
            continue;
        };

        let address = unit_dwarf(dwarf, unit).address(unit, index)?;
        addresses.push((index.0 as u64, address));
    }

    Ok(addresses)
}

fn calls(
    unit: &gimli::Unit<Reader<'_>>,
    bytes: &[u8],
    encoding: gimli::Encoding,
    endian: gimli::RunTimeEndian,
) -> std::result::Result<Vec<u64>, DwarfError> {
    let reader = gimli::EndianSlice::new(bytes, endian);
    let mut operations = gimli::Expression(reader).operations(encoding);
    let mut called = Vec::new();

    while let Some(operation) = operations.next()? {
        let gimli::Operation::Call { offset } = operation else {
            continue;
        };

        let offset = match offset {
            gimli::DieReference::UnitRef(offset) => offset.to_debug_info_offset(&unit.header),
            gimli::DieReference::DebugInfoRef(offset) => Some(offset),
        };

        if let Some(offset) = offset {
            called.push(offset.0 as u64);
        }
    }

    Ok(called)
}

pub(super) fn load_evaluation_units(
    units: &Units<'_>,
    pool: &mut LocationsBuilder,
) -> std::result::Result<(), DwarfError> {
    let recorded = (0..units.len())
        .into_par_iter()
        .map(|index| evaluation_unit(units, index))
        .collect::<Vec<_>>();

    for recorded in recorded {
        pool.unit(&recorded?).map_err(too_large)?;
    }

    Ok(())
}

fn evaluation_unit(
    units: &Units<'_>,
    index: usize,
) -> std::result::Result<EvaluationUnit, DwarfError> {
    let unit = super::unit_at(units, index);
    let mut recorded = EvaluationUnit {
        offset: unit
            .header
            .debug_info_offset()
            .filter(|_| !units.is_supplementary(index))
            .map(|offset| offset.0 as u64),
        language: units.inherited_language(index),
        ..EvaluationUnit::default()
    };

    let mut walk = DieWalk::new(unit)?;

    while let Some(die) = walk.next()? {
        if !matches!(
            die.tag,
            gimli::DW_TAG_compile_unit | gimli::DW_TAG_base_type
        ) {
            continue;
        }

        let entry = walk.decode()?;

        if entry.tag() == gimli::DW_TAG_compile_unit {
            if let Some(gimli::AttributeValue::Language(value)) =
                entry.attr_value(gimli::DW_AT_language)
            {
                recorded.language = Some(value);
            }

            continue;
        }

        let ByteSize::Constant(byte_size) = byte_size_attribute(entry) else {
            continue;
        };

        let Ok(raw_encoding) = base_type_encoding(entry) else {
            continue;
        };

        let encoding = gimli::DwAte(raw_encoding);

        if let Some(value_type) = dwarf_value_type(encoding, byte_size) {
            recorded
                .base_types
                .push((entry.offset().0 as u64, value_type));
        }
    }

    Ok(recorded)
}

const fn dwarf_value_type(encoding: gimli::DwAte, byte_size: u64) -> Option<gimli::ValueType> {
    use gimli::ValueType::{F32, F64, I8, I16, I32, I64, U8, U16, U32, U64};
    let signed = matches!(encoding, gimli::DW_ATE_signed | gimli::DW_ATE_signed_char);
    let unsigned = matches!(
        encoding,
        gimli::DW_ATE_boolean | gimli::DW_ATE_unsigned | gimli::DW_ATE_unsigned_char
    );
    Some(match (encoding, signed, unsigned, byte_size) {
        (gimli::DW_ATE_float, _, _, 4) => F32,
        (gimli::DW_ATE_float, _, _, 8) => F64,
        (_, true, _, 1) => I8,
        (_, true, _, 2) => I16,
        (_, true, _, 4) => I32,
        (_, true, _, 8) => I64,
        (_, _, true, 1) => U8,
        (_, _, true, 2) => U16,
        (_, _, true, 4) => U32,
        (_, _, true, 8) => U64,
        _ => return None,
    })
}
