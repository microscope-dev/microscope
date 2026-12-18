//! ABI-based return-value capture at function exit (`GoRegisters`, `SystemV` `x86_64`, and `AAPCS64` `AArch64`).

use std::sync::Arc;

use crate::debug_info::{Located, ReturnedValue, VariableRuntime};
use crate::model::ValueStorage;
use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    Architecture, BaseTypeEncoding, ImageAddress, RecordMemberLayout, Result, SourceLanguage,
    TypeId, TypeKind, TypeNode, VariableKind, VariableMalformedKind, VariableValueSource,
    VirtualAddress,
};

use super::DwarfVariableInfo;
use super::evaluate::EvaluateError;
use super::generic::Generic;
use super::inspect::evaluate_error_state;
use super::types::TypeResolution;
use crate::image::variables::Object;
use crate::unwind::DwarfRegister;

const GO_X86_64_INTEGER: [DwarfRegister; 9] = DwarfRegister::each([0, 3, 2, 5, 4, 8, 9, 10, 11]);

const GO_X86_64_FLOATING: [DwarfRegister; 15] =
    DwarfRegister::each([17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31]);

const GO_AARCH64_INTEGER: [DwarfRegister; 16] =
    DwarfRegister::each([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);

const GO_AARCH64_FLOATING: [DwarfRegister; 16] = DwarfRegister::each([
    64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79,
]);

const WORD: u64 = 8;

const SYSTEM_V_INTEGER: [DwarfRegister; 2] = DwarfRegister::each([0, 1]);

const SYSTEM_V_FLOATING: [DwarfRegister; 2] = DwarfRegister::each([17, 18]);

const AAPCS64_INTEGER: [DwarfRegister; 8] = DwarfRegister::each([0, 1, 2, 3, 4, 5, 6, 7]);

const AAPCS64_INDIRECT: DwarfRegister = DwarfRegister::new(8);

const AAPCS64_FLOATING: [DwarfRegister; 4] = DwarfRegister::each([64, 65, 66, 67]);

const ST0: DwarfRegister = DwarfRegister::new(33);

const EIGHTBYTE: u64 = 8;

pub(super) use crate::image::variables::{ReturnConvention, SystemV};

#[derive(Debug, Clone, Copy)]
enum Source {
    Register(DwarfRegister),

    Stack(u64),

    Indirect(DwarfRegister),
}

#[derive(Debug, Clone, Copy)]
struct Part {
    offset: u64,
    size: u64,
    source: Source,
}

enum Unassigned {
    Stack,

    Unsupported,

    Unspecified,

    Malformed(Arc<str>),
}

struct Assignment {
    integer_regs: &'static [DwarfRegister],
    float_regs: &'static [DwarfRegister],
    integers: usize,
    floats: usize,
    stack: u64,
}

impl Assignment {
    const fn for_architecture(arch: Architecture) -> Self {
        let (integer_regs, float_regs): (&'static [DwarfRegister], &'static [DwarfRegister]) =
            match arch {
                Architecture::X86_64 => (&GO_X86_64_INTEGER, &GO_X86_64_FLOATING),
                Architecture::Aarch64 => (&GO_AARCH64_INTEGER, &GO_AARCH64_FLOATING),
            };
        Self {
            integer_regs,
            float_regs,
            integers: 0,
            floats: 0,
            stack: 0,
        }
    }
}

impl DwarfVariableInfo {
    pub(super) fn returned_values(
        &self,
        function: ImageAddress,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Option<Vec<ReturnedValue>>> {
        let Some(catalog) = self.function_at(function) else {
            return Ok(None);
        };

        match catalog.returns() {
            Some(ReturnConvention::GoRegisters) => {}
            Some(ReturnConvention::SystemV(returned)) => {
                return self.native_abi_returned(&returned, false, runtime, budget);
            }
            Some(ReturnConvention::Aapcs64(returned)) => {
                return self.native_abi_returned(&returned, true, runtime, budget);
            }
            None => return Ok(None),
        }

        let own = |kind: VariableKind| {
            catalog.objects().filter(move |object| {
                object.kind() == kind && object.instance().is_none() && object.lexical_depth() == 0
            })
        };

        let results = own(VariableKind::Result).collect::<Vec<_>>();

        // Go's register ABI places stack-spilled results immediately after
        // stack-spilled arguments, aligned to a word boundary.
        let mut arguments = Assignment::for_architecture(self.target.architecture);

        for parameter in own(VariableKind::Parameter) {
            let assigned = type_of(parameter)
                .ok_or_else(|| unknown_type("argument", parameter))
                .and_then(|ty| arguments.assign(self, ty, &mut Vec::new()));
            if let Err(error) = assigned {
                return Self::all_missing(&results, &error).map(Some);
            }
        }

        let mut assignment = Assignment {
            stack: arguments.stack.next_multiple_of(WORD),
            ..Assignment::for_architecture(self.target.architecture)
        };

        let mut returned = Vec::with_capacity(results.len());

        for (index, &result) in results.iter().enumerate() {
            let Some(ty) = type_of(result) else {
                let missing = Self::all_missing(
                    results.get(index..).unwrap_or_default(),
                    &unknown_type("result", result),
                )?;
                returned.extend(missing);
                break;
            };

            let mut parts = Vec::new();
            let captured = assignment
                .assign(self, ty, &mut parts)
                .and_then(|()| self.capture(ty, &parts, runtime, budget));
            let value = match captured {
                Ok(located) => Ok(located),
                Err(error) => Err(evaluate_error_state(
                    error,
                    VariableMalformedKind::InvalidTypeGraph,
                )?),
            };

            let unresolved_shape =
                match super::generic::generic_type(self, ty, None, None, runtime, budget)? {
                    Generic::Unresolved(_, reason) => Some(reason),
                    Generic::Plain | Generic::Resolved(_) => None,
                };

            returned.push(ReturnedValue {
                name: result.name().into(),
                ty: Some(ty),
                value,
                unresolved_shape,
            });
        }

        Ok(Some(returned))
    }

    fn all_missing(results: &[Object<'_>], error: &EvaluateError) -> Result<Vec<ReturnedValue>> {
        let state = evaluate_error_state(error.clone(), VariableMalformedKind::InvalidTypeGraph)?;
        Ok(results
            .iter()
            .map(|result| ReturnedValue {
                name: result.name().into(),
                ty: type_of(*result),
                value: Err(state.clone()),
                unresolved_shape: None,
            })
            .collect())
    }

    fn capture(
        &self,
        ty: TypeId,
        parts: &[Part],
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<Located, EvaluateError> {
        let size = to_usize(self.size(ty).map_err(placed)?);
        let mut raw = vec![0; size];
        let mut stack_pointer = None;
        let mut in_memory = None;

        for part in parts {
            let length = to_usize(part.size);
            let bytes = match part.source {
                Source::Register(register) => runtime.register(register)?.bytes,
                Source::Stack(offset) => {
                    let base = if let Some(base) = stack_pointer {
                        base
                    } else {
                        let sp = crate::unwind::stack_pointer(self.target.architecture);
                        *stack_pointer.insert(word(&runtime.register(sp)?.bytes))
                    };

                    let address = VirtualAddress::new(base.wrapping_add(offset));
                    in_memory = Some(address);
                    budget.consume_memory(length)?;
                    runtime.read_memory(address, length)?
                }
                Source::Indirect(register) => {
                    let address = VirtualAddress::new(word(&runtime.register(register)?.bytes));
                    in_memory = Some(address);
                    budget.consume_memory(length)?;
                    runtime.read_memory(address, length)?
                }
            };

            let start = to_usize(part.offset);
            let (Some(target), Some(source)) = (
                raw.get_mut(start..start.saturating_add(length)),
                bytes.get(..length),
            ) else {
                return Err("a returned value's part lies outside it".into());
            };

            target.copy_from_slice(source);
        }

        let source = match (parts, in_memory) {
            ([_], Some(address)) => VariableValueSource::Memory(address),
            _ => VariableValueSource::Composite,
        };

        Ok(Located {
            ty,
            storage: ValueStorage::Bytes {
                source,
                raw: raw.into(),
                start: 0,
                end: size,
                address: None,
            },
        })
    }

    fn underlying(
        &self,
        ty: TypeId,
    ) -> std::result::Result<&microscope_core::TypeInfo, Unassigned> {
        self.underlying_type(ty).map(|(_, info)| info)
    }

    fn underlying_type(
        &self,
        ty: TypeId,
    ) -> std::result::Result<(TypeId, &microscope_core::TypeInfo), Unassigned> {
        let mut id = ty;

        for _ in 0..64 {
            let Some(TypeNode::Resolved(info)) = self.types.node(id) else {
                return Err(Unassigned::Malformed("a type is malformed".into()));
            };

            match &info.kind {
                TypeKind::Named {
                    target: Some(target),
                    ..
                }
                | TypeKind::Modified { target, .. } => id = target.id,
                _ => return Ok((id, info)),
            }
        }

        Err(Unassigned::Malformed("a type names itself".into()))
    }

    fn size(&self, ty: TypeId) -> std::result::Result<u64, Unassigned> {
        self.underlying(ty)?
            .byte_size
            .ok_or_else(|| Unassigned::Malformed("a type has no size".into()))
    }

    fn alignment(&self, ty: TypeId) -> std::result::Result<u64, Unassigned> {
        let info = self.underlying(ty)?;
        Ok(match &info.kind {
            TypeKind::Base(base) if base.encoding == BaseTypeEncoding::ComplexFloating => {
                base.byte_size / 2
            }
            TypeKind::Base(base) => base.byte_size,
            TypeKind::Enumeration { representation, .. } => representation.byte_size,
            TypeKind::Pointer { .. } | TypeKind::Function | TypeKind::Slice { .. } => WORD,
            TypeKind::Array { element, .. } => self.alignment(element.id)?,
            TypeKind::Record { members, .. } => {
                let mut alignment = 1;
                for member in members.iter() {
                    alignment = alignment.max(self.alignment(member.type_ref.id)?);
                }

                alignment
            }
            _ => return Err(Unassigned::Unsupported),
        }
        .max(1))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Integer,
    Floating,

    X87,
}

#[derive(Debug, Clone, Copy)]
struct Leaf {
    offset: u64,
    size: u64,
    class: Class,
}

impl DwarfVariableInfo {
    fn native_abi_returned(
        &self,
        returned: &SystemV,
        aapcs64: bool,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Option<Vec<ReturnedValue>>> {
        let ty = match &returned.ty {
            TypeResolution::Resolved(ty) => *ty,
            TypeResolution::Malformed(description) => {
                let state = evaluate_error_state(
                    EvaluateError::Malformed(Arc::clone(description)),
                    VariableMalformedKind::InvalidTypeGraph,
                )?;
                return Ok(Some(vec![ReturnedValue {
                    name: Arc::clone(&returned.name),
                    ty: None,
                    value: Err(state),
                    unresolved_shape: None,
                }]));
            }
        };

        if self.underlying(ty).is_ok_and(|info| {
            matches!(info.kind, TypeKind::Unspecified) && info.name.as_ref() == "void"
        }) || self.size(ty).is_ok_and(|size| size == 0)
        {
            return Ok(None);
        }

        let parts = if returned.rewritten {
            Err(Unassigned::Unspecified)
        } else if aapcs64 {
            self.aapcs64_parts(ty, returned.language)
        } else {
            self.system_v_parts(ty, returned.language)
        };

        let captured = parts
            .map_err(placed)
            .and_then(|parts| self.capture(ty, &parts, runtime, budget));
        let value = match captured {
            Ok(located) => Ok(located),
            Err(error) => Err(evaluate_error_state(
                error,
                VariableMalformedKind::InvalidTypeGraph,
            )?),
        };

        Ok(Some(vec![ReturnedValue {
            name: Arc::clone(&returned.name),
            ty: Some(ty),
            value,
            unresolved_shape: None,
        }]))
    }

    fn aapcs64_parts(
        &self,
        ty: TypeId,
        language: SourceLanguage,
    ) -> std::result::Result<Vec<Part>, Unassigned> {
        let size = self.size(ty)?;
        let (id, info) = self.underlying_type(ty)?;
        let indirect = vec![Part {
            offset: 0,
            size,
            source: Source::Indirect(AAPCS64_INDIRECT),
        }];
        let aggregate = match &info.kind {
            TypeKind::Base(_)
            | TypeKind::Enumeration { .. }
            | TypeKind::Pointer { .. }
            | TypeKind::Reference { .. }
            | TypeKind::Function => false,
            TypeKind::Record { .. } | TypeKind::Variant { .. }
                if language == SourceLanguage::Rust =>
            {
                return self.rust_pair_parts(ty, &AAPCS64_INTEGER[..2], &AAPCS64_FLOATING[..2]);
            }
            TypeKind::Record { .. } | TypeKind::Union { .. } => match language {
                SourceLanguage::C | SourceLanguage::Nim => true,
                SourceLanguage::Cpp => match self.type_facts().passed_by_value(id) {
                    Some(true) => true,
                    Some(false) => return Ok(indirect),
                    None if size > 2 * EIGHTBYTE => return Ok(indirect),
                    None => return Err(Unassigned::Unspecified),
                },
                _ => return Err(Unassigned::Unspecified),
            },
            _ => return Err(Unassigned::Unsupported),
        };

        if !aggregate {
            if let TypeKind::Base(base) = &info.kind {
                match base.encoding {
                    BaseTypeEncoding::Floating if size <= 2 * EIGHTBYTE => {
                        return Ok(vec![Part {
                            offset: 0,
                            size,
                            source: Source::Register(AAPCS64_FLOATING[0]),
                        }]);
                    }
                    BaseTypeEncoding::ComplexFloating if size <= 4 * EIGHTBYTE => {
                        let half = size / 2;
                        return Ok(vec![
                            Part {
                                offset: 0,
                                size: half,
                                source: Source::Register(AAPCS64_FLOATING[0]),
                            },
                            Part {
                                offset: half,
                                size: half,
                                source: Source::Register(AAPCS64_FLOATING[1]),
                            },
                        ]);
                    }
                    BaseTypeEncoding::Floating | BaseTypeEncoding::ComplexFloating => {
                        return Err(Unassigned::Unsupported);
                    }
                    _ => {}
                }
            }
            if size > 2 * EIGHTBYTE {
                return Err(Unassigned::Unsupported);
            }
            return Self::integer_chunks(size, &AAPCS64_INTEGER);
        }

        // Check for Homogeneous Floating-Point Aggregate (HFA: 1..=4 identical
        // floating-point members packed without gaps, returned in v0..=v3 even
        // when total size is 24 or 32 bytes).
        if let Some(hfa_parts) = self.aapcs64_hfa_parts(ty, size) {
            return Ok(hfa_parts);
        }

        if size > 2 * EIGHTBYTE {
            return Ok(indirect);
        }

        Self::integer_chunks(size, &AAPCS64_INTEGER)
    }

    fn integer_chunks(
        size: u64,
        regs: &[DwarfRegister],
    ) -> std::result::Result<Vec<Part>, Unassigned> {
        let mut parts = Vec::new();
        let mut regs = regs.iter();
        let mut start = 0;
        while start < size {
            let end = (start + EIGHTBYTE).min(size);
            let register = *regs.next().ok_or(Unassigned::Unsupported)?;
            parts.push(Part {
                offset: start,
                size: end - start,
                source: Source::Register(register),
            });
            start = end;
        }
        Ok(parts)
    }

    fn aapcs64_hfa_parts(&self, ty: TypeId, size: u64) -> Option<Vec<Part>> {
        let mut leaves = Vec::new();
        self.aapcs64_leaves(ty, 0, &mut leaves).ok()?;
        leaves.sort_by_key(|leaf| (leaf.offset, leaf.size));
        leaves.dedup_by(|a, b| a.offset == b.offset && a.size == b.size && a.class == b.class);
        let first = *leaves.first()?;
        if first.class != Class::Floating
            || !matches!(first.size, 2 | 4 | 8 | 16)
            || leaves.len() > AAPCS64_FLOATING.len()
            || (leaves.len() as u64).checked_mul(first.size) != Some(size)
        {
            return None;
        }
        let mut parts = Vec::with_capacity(leaves.len());
        for (idx, (&leaf, &reg)) in leaves.iter().zip(AAPCS64_FLOATING.iter()).enumerate() {
            if leaf.class != Class::Floating
                || leaf.size != first.size
                || leaf.offset != (idx as u64) * first.size
            {
                return None;
            }
            parts.push(Part {
                offset: leaf.offset,
                size: leaf.size,
                source: Source::Register(reg),
            });
        }
        Some(parts)
    }

    fn aapcs64_leaves(
        &self,
        ty: TypeId,
        offset: u64,
        leaves: &mut Vec<Leaf>,
    ) -> std::result::Result<(), Unassigned> {
        match &self.underlying(ty)?.kind {
            TypeKind::Base(base) if base.encoding == BaseTypeEncoding::Floating => {
                if matches!(base.byte_size, 2 | 4 | 8 | 16) {
                    leaves.push(Leaf {
                        offset,
                        size: base.byte_size,
                        class: Class::Floating,
                    });
                    Ok(())
                } else {
                    Err(Unassigned::Unsupported)
                }
            }
            TypeKind::Base(base) if base.encoding == BaseTypeEncoding::ComplexFloating => {
                let half = base.byte_size / 2;
                if matches!(half, 2 | 4 | 8 | 16) {
                    leaves.push(Leaf {
                        offset,
                        size: half,
                        class: Class::Floating,
                    });
                    leaves.push(Leaf {
                        offset: offset + half,
                        size: half,
                        class: Class::Floating,
                    });
                    Ok(())
                } else {
                    Err(Unassigned::Unsupported)
                }
            }
            TypeKind::Array {
                element,
                dimensions,
                ..
            } => {
                let count = dimensions
                    .iter()
                    .try_fold(1_u64, |c, d| c.checked_mul(d.count))
                    .filter(|&c| c <= 4)
                    .ok_or(Unassigned::Unsupported)?;
                let stride = self.size(element.id)?;
                for i in 0..count {
                    self.aapcs64_leaves(element.id, offset + i * stride, leaves)?;
                }
                Ok(())
            }
            TypeKind::Record {
                members,
                bases,
                incomplete: false,
                ..
            } => {
                for base in bases.iter() {
                    let RecordMemberLayout::ByteOffset(at) = base.layout else {
                        return Err(Unassigned::Unsupported);
                    };
                    self.aapcs64_leaves(base.type_ref.id, offset + at, leaves)?;
                }
                for member in members.iter() {
                    let RecordMemberLayout::ByteOffset(at) = member.layout else {
                        return Err(Unassigned::Unsupported);
                    };
                    self.aapcs64_leaves(member.type_ref.id, offset + at, leaves)?;
                }
                Ok(())
            }
            TypeKind::Union {
                members,
                incomplete: false,
            } => {
                for member in members.iter() {
                    let RecordMemberLayout::ByteOffset(at) = member.layout else {
                        return Err(Unassigned::Unsupported);
                    };
                    self.aapcs64_leaves(member.type_ref.id, offset + at, leaves)?;
                }
                Ok(())
            }
            _ => Err(Unassigned::Unsupported),
        }
    }

    fn system_v_parts(
        &self,
        ty: TypeId,
        language: SourceLanguage,
    ) -> std::result::Result<Vec<Part>, Unassigned> {
        let size = self.size(ty)?;
        let (id, info) = self.underlying_type(ty)?;
        let memory = vec![Part {
            offset: 0,
            size,
            source: Source::Indirect(SYSTEM_V_INTEGER[0]),
        }];
        let aggregate = match &info.kind {
            TypeKind::Base(_)
            | TypeKind::Enumeration { .. }
            | TypeKind::Pointer { .. }
            | TypeKind::Reference { .. }
            | TypeKind::Function => false,
            TypeKind::Record { .. } | TypeKind::Variant { .. }
                if language == SourceLanguage::Rust =>
            {
                return self.rust_pair_parts(ty, &SYSTEM_V_INTEGER, &SYSTEM_V_FLOATING);
            }
            TypeKind::Record { .. } | TypeKind::Union { .. } => match language {
                SourceLanguage::C | SourceLanguage::Nim => true,
                SourceLanguage::Cpp => match self.type_facts().passed_by_value(id) {
                    Some(true) => true,
                    Some(false) => return Ok(memory),
                    None if size > 2 * EIGHTBYTE => return Ok(memory),
                    None => return Err(Unassigned::Unspecified),
                },
                _ => return Err(Unassigned::Unspecified),
            },
            _ => return Err(Unassigned::Unsupported),
        };

        if size > 2 * EIGHTBYTE {
            return if aggregate {
                Ok(memory)
            } else {
                Err(Unassigned::Unsupported)
            };
        }

        let mut leaves = Vec::new();
        self.leaves(ty, 0, &mut leaves)?;

        if let [
            Leaf {
                class: Class::X87,
                offset: 0,
                ..
            },
        ] = leaves[..]
        {
            return Ok(vec![Part {
                offset: 0,
                size: 10,
                source: Source::Register(ST0),
            }]);
        }

        if leaves.iter().any(|leaf| leaf.offset % leaf.size != 0) {
            return Err(Unassigned::Unsupported);
        }

        let (mut integers, mut floats) = (SYSTEM_V_INTEGER.iter(), SYSTEM_V_FLOATING.iter());
        let mut parts = Vec::new();
        let mut start = 0;

        while start < size {
            let end = (start + EIGHTBYTE).min(size);
            let class = leaves
                .iter()
                .filter(|leaf| leaf.offset < end && leaf.offset + leaf.size > start)
                .fold(None, |merged, leaf| {
                    Some(match (merged, leaf.class) {
                        (Some(Class::X87), _) | (_, Class::X87) => Class::X87,
                        (Some(Class::Integer), _) | (_, Class::Integer) => Class::Integer,
                        _ => Class::Floating,
                    })
                });
            let register = match class {
                Some(Class::Integer) => integers.next(),
                Some(Class::Floating) => floats.next(),
                Some(Class::X87) | None => None,
            }
            .ok_or(Unassigned::Unsupported)?;
            parts.push(Part {
                offset: start,
                size: end - start,
                source: Source::Register(*register),
            });
            start = end;
        }

        Ok(parts)
    }

    fn rust_pair_parts(
        &self,
        ty: TypeId,
        integer_regs: &[DwarfRegister],
        float_regs: &[DwarfRegister],
    ) -> std::result::Result<Vec<Part>, Unassigned> {
        let mut leaves = Vec::new();
        self.rust_leaves(ty, 0, &mut leaves)?;
        leaves.sort_by_key(|leaf| (leaf.offset, leaf.size));
        leaves.dedup_by(|leaf, kept| {
            leaf.offset == kept.offset && leaf.size == kept.size && leaf.class == kept.class
        });
        if leaves.is_empty()
            || leaves.len() > 2
            || leaves.windows(2).any(
                |pair| matches!(pair, [first, second] if first.offset + first.size > second.offset),
            )
        {
            return Err(Unassigned::Unspecified);
        }

        let (mut integers, mut floats) = (integer_regs.iter(), float_regs.iter());
        leaves
            .iter()
            .map(|leaf| {
                let register = match leaf.class {
                    Class::Integer => integers.next(),
                    Class::Floating => floats.next(),
                    Class::X87 => None,
                }
                .ok_or(Unassigned::Unspecified)?;
                Ok(Part {
                    offset: leaf.offset,
                    size: leaf.size,
                    source: Source::Register(*register),
                })
            })
            .collect()
    }

    fn rust_leaves(
        &self,
        ty: TypeId,
        offset: u64,
        leaves: &mut Vec<Leaf>,
    ) -> std::result::Result<(), Unassigned> {
        let members = |members: &[microscope_core::RecordMember], leaves: &mut Vec<Leaf>| {
            members.iter().try_for_each(|member| match member.layout {
                RecordMemberLayout::ByteOffset(at) => {
                    self.rust_leaves(member.type_ref.id, offset + at, leaves)
                }
                _ => Err(Unassigned::Unspecified),
            })
        };

        match &self.underlying(ty)?.kind {
            TypeKind::Record {
                members: fields,
                bases,
                incomplete: false,
                ..
            } if bases.is_empty() => members(fields, leaves),
            TypeKind::Variant {
                common_members,
                bases,
                discriminant,
                variants,
                incomplete: false,
                ..
            } if bases.is_empty() => {
                members(common_members, leaves)?;
                if let microscope_core::VariantDiscriminant::Stored(tag) = discriminant.as_ref() {
                    members(std::slice::from_ref(tag), leaves)?;
                }

                variants
                    .iter()
                    .try_for_each(|variant| members(&variant.members, leaves))
            }

            TypeKind::Base(_)
            | TypeKind::Enumeration { .. }
            | TypeKind::Pointer { .. }
            | TypeKind::Reference { .. }
            | TypeKind::Function => self.leaves(ty, offset, leaves),
            _ => Err(Unassigned::Unspecified),
        }
    }

    fn leaves(
        &self,
        ty: TypeId,
        offset: u64,
        leaves: &mut Vec<Leaf>,
    ) -> std::result::Result<(), Unassigned> {
        let mut leaf = |offset, size, class| {
            leaves.push(Leaf {
                offset,
                size,
                class,
            });
        };

        match &self.underlying(ty)?.kind {
            TypeKind::Base(base) => {
                let size = base.byte_size;
                match base.encoding {
                    BaseTypeEncoding::Floating if size <= EIGHTBYTE => {
                        leaf(offset, size, Class::Floating);
                    }
                    BaseTypeEncoding::Floating if base.base_name.contains("long double") => {
                        leaf(offset, size, Class::X87);
                    }
                    BaseTypeEncoding::ComplexFloating if size <= 2 * EIGHTBYTE => {
                        leaf(offset, size / 2, Class::Floating);
                        leaf(offset + size / 2, size / 2, Class::Floating);
                    }
                    BaseTypeEncoding::Floating | BaseTypeEncoding::ComplexFloating => {
                        return Err(Unassigned::Unsupported);
                    }
                    _ if size == 0 => {}
                    _ if size <= EIGHTBYTE => leaf(offset, size, Class::Integer),
                    _ if size == 2 * EIGHTBYTE => {
                        leaf(offset, EIGHTBYTE, Class::Integer);
                        leaf(offset + EIGHTBYTE, EIGHTBYTE, Class::Integer);
                    }
                    _ => return Err(Unassigned::Unsupported),
                }
            }
            TypeKind::Enumeration { representation, .. } => {
                leaf(offset, representation.byte_size, Class::Integer);
            }
            TypeKind::Pointer { .. } | TypeKind::Reference { .. } | TypeKind::Function => {
                leaf(offset, WORD, Class::Integer);
            }

            TypeKind::Array {
                element,
                dimensions,
                ..
            } => {
                let count = dimensions
                    .iter()
                    .try_fold(1_u64, |count, dimension| count.checked_mul(dimension.count))
                    .filter(|&count| count <= 2 * EIGHTBYTE)
                    .ok_or(Unassigned::Unsupported)?;
                let stride = self.size(element.id)?;

                for index in 0..count {
                    self.leaves(element.id, offset + index * stride, leaves)?;
                }
            }

            TypeKind::Record {
                members,
                bases,
                incomplete: false,
                ..
            } => {
                for base in bases.iter() {
                    let RecordMemberLayout::ByteOffset(at) = base.layout else {
                        return Err(Unassigned::Unsupported);
                    };

                    self.leaves(base.type_ref.id, offset + at, leaves)?;
                }

                for member in members.iter() {
                    self.member_leaves(member, offset, leaves)?;
                }
            }

            TypeKind::Union {
                members,
                incomplete: false,
            } => {
                for member in members.iter() {
                    self.member_leaves(member, offset, leaves)?;
                }
            }
            _ => return Err(Unassigned::Unsupported),
        }

        Ok(())
    }

    fn member_leaves(
        &self,
        member: &microscope_core::RecordMember,
        offset: u64,
        leaves: &mut Vec<Leaf>,
    ) -> std::result::Result<(), Unassigned> {
        match member.layout {
            RecordMemberLayout::ByteOffset(at) => {
                self.leaves(member.type_ref.id, offset + at, leaves)
            }

            RecordMemberLayout::BitRange {
                bit_offset,
                bit_size,
            } => {
                if bit_size > 0 {
                    let bytes = bit_offset / 8..=(bit_offset + bit_size - 1) / 8;
                    leaves.extend(bytes.map(|byte| Leaf {
                        offset: offset + byte,
                        size: 1,
                        class: Class::Integer,
                    }));
                }

                Ok(())
            }
            RecordMemberLayout::Runtime => Err(Unassigned::Unsupported),
        }
    }
}

impl Assignment {
    fn assign(
        &mut self,
        info: &DwarfVariableInfo,
        ty: TypeId,
        parts: &mut Vec<Part>,
    ) -> std::result::Result<(), EvaluateError> {
        let (integers, floats, assigned) = (self.integers, self.floats, parts.len());

        match self.registers(info, ty, 0, parts) {
            Ok(()) => Ok(()),
            Err(Unassigned::Stack) => {
                (self.integers, self.floats) = (integers, floats);
                parts.truncate(assigned);
                let size = info.size(ty).map_err(placed)?;
                let offset = self
                    .stack
                    .next_multiple_of(info.alignment(ty).map_err(placed)?);
                parts.push(Part {
                    offset: 0,
                    size,
                    source: Source::Stack(offset),
                });
                self.stack = offset + size;
                Ok(())
            }
            Err(unassigned) => Err(placed(unassigned)),
        }
    }

    fn registers(
        &mut self,
        info: &DwarfVariableInfo,
        ty: TypeId,
        offset: u64,
        parts: &mut Vec<Part>,
    ) -> std::result::Result<(), Unassigned> {
        let resolved = info.underlying(ty)?;
        match &resolved.kind {
            TypeKind::Base(base) => match base.encoding {
                BaseTypeEncoding::Floating => self.float(offset, base.byte_size, parts),
                BaseTypeEncoding::ComplexFloating => {
                    let half = base.byte_size / 2;
                    self.float(offset, half, parts)?;
                    self.float(offset + half, half, parts)
                }
                _ => self.integer(offset, base.byte_size, parts),
            },
            TypeKind::Enumeration { representation, .. } => {
                self.integer(offset, representation.byte_size, parts)
            }
            TypeKind::Pointer { .. } | TypeKind::Function => self.integer(offset, WORD, parts),
            TypeKind::Slice { .. } => {
                let words = resolved.byte_size.ok_or(Unassigned::Stack)? / WORD;
                (0..words).try_for_each(|word| self.integer(offset + word * WORD, WORD, parts))
            }

            TypeKind::Array {
                element,
                dimensions,
                ..
            } => match dimensions
                .iter()
                .try_fold(1_u64, |count, dimension| count.checked_mul(dimension.count))
            {
                Some(0) => Ok(()),
                Some(1) => self.registers(info, element.id, offset, parts),
                _ => Err(Unassigned::Stack),
            },
            TypeKind::Record {
                members,
                bases,
                incomplete: false,
                ..
            } if bases.is_empty() => members.iter().try_for_each(|member| {
                let RecordMemberLayout::ByteOffset(at) = member.layout else {
                    return Err(Unassigned::Malformed(
                        "a struct's field has no byte offset".into(),
                    ));
                };

                self.registers(info, member.type_ref.id, offset + at, parts)
            }),
            _ => Err(Unassigned::Unsupported),
        }
    }

    fn integer(
        &mut self,
        offset: u64,
        size: u64,
        parts: &mut Vec<Part>,
    ) -> std::result::Result<(), Unassigned> {
        if size > WORD {
            return Err(Unassigned::Unsupported);
        }

        let register = *self
            .integer_regs
            .get(self.integers)
            .ok_or(Unassigned::Stack)?;
        self.integers += 1;
        parts.push(Part {
            offset,
            size,
            source: Source::Register(register),
        });
        Ok(())
    }

    fn float(
        &mut self,
        offset: u64,
        size: u64,
        parts: &mut Vec<Part>,
    ) -> std::result::Result<(), Unassigned> {
        if size > WORD {
            return Err(Unassigned::Unsupported);
        }

        let register = *self.float_regs.get(self.floats).ok_or(Unassigned::Stack)?;
        self.floats += 1;
        parts.push(Part {
            offset,
            size,
            source: Source::Register(register),
        });
        Ok(())
    }
}

fn placed(unassigned: Unassigned) -> EvaluateError {
    match unassigned {
        Unassigned::Unsupported => {
            microscope_core::UnsupportedVariableFeature::TypeRepresentation.into()
        }
        Unassigned::Unspecified => microscope_core::UnsupportedVariableFeature::ReturnPlace.into(),
        Unassigned::Malformed(description) => EvaluateError::Malformed(description),
        Unassigned::Stack => "a type has no stack layout".into(),
    }
}

fn type_of(object: Object<'_>) -> Option<TypeId> {
    object.type_id().filter(|_| object.malformed().is_none())
}

fn unknown_type(what: &str, object: Object<'_>) -> EvaluateError {
    format!("the type of {what} {} is unknown", object.name())
        .as_str()
        .into()
}

fn word(bytes: &[u8]) -> u64 {
    let mut word = [0; 8];
    for (target, source) in word.iter_mut().zip(bytes) {
        *target = *source;
    }

    u64::from_le_bytes(word)
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests;
