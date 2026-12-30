//! Sparse language- and ABI-specific type attributes kept out of fixed-size [`super::types::TypeRecord`]s.

use std::sync::Arc;

use super::locations::ExpressionId;
use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, NONE, TableKind};
use microscope_core::TypeId;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(PartialEq, Eq, PartialOrd, Ord))]
pub enum LayoutChild {
    Member(u32),
    Base(u32),
    Discriminant,
    VariantMember {
        variant: u32,
        member: u32,
    },

    /// A dimension's lower bound, extent, or stride, as `part` says.
    Bound {
        dimension: u32,
        part: BoundPart,
    },

    DataLocation,

    Allocated,

    Associated,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(PartialEq, Eq, PartialOrd, Ord))]
pub enum BoundPart {
    Lower,
    Extent,
    Stride,
}

#[derive(Debug, Clone, Default)]
pub struct TypeFacts {
    pub dictionary_indices: Vec<(TypeId, u64)>,

    pub passed_by_value: Vec<(TypeId, bool)>,

    pub complex_parts: Vec<(Arc<str>, u64, TypeId)>,

    pub dynamic_layouts: Vec<(TypeId, LayoutChild, ExpressionId)>,
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct TypeFactsBlob {
    pub dictionary: Vec<(u32, u64)>,
    pub passed: Vec<(u32, bool)>,
    pub complex: Vec<ComplexPartEntry>,
    pub layouts: Vec<DynamicLayoutEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ComplexPartEntry {
    pub name: u32,
    pub size: u64,
    pub ty: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct DynamicLayoutEntry {
    pub aggregate: u32,
    pub child: LayoutChild,
    pub expression: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the type facts do not fit an image")]
pub struct TooMany;

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    type_facts: &TypeFacts,
) -> Result<(), TooMany> {
    if type_facts.dictionary_indices.is_empty()
        && type_facts.passed_by_value.is_empty()
        && type_facts.complex_parts.is_empty()
        && type_facts.dynamic_layouts.is_empty()
    {
        return Ok(());
    }

    let mut dictionary = type_facts
        .dictionary_indices
        .iter()
        .map(|&(ty, value)| (ty.get(), value))
        .collect::<Vec<_>>();
    dictionary.sort_unstable();

    let mut passed = type_facts
        .passed_by_value
        .iter()
        .map(|&(ty, by_value)| (ty.get(), by_value))
        .collect::<Vec<_>>();
    passed.sort_unstable();

    let mut complex = type_facts
        .complex_parts
        .iter()
        .map(|(name, size, ty)| (&**name, *size, *ty))
        .collect::<Vec<_>>();
    complex.sort_unstable();
    let complex = complex
        .into_iter()
        .map(|(name, size, ty)| {
            Ok(ComplexPartEntry {
                name: strings.push(name).ok_or(TooMany)?.0,
                size,
                ty: ty.get(),
            })
        })
        .collect::<Result<Vec<_>, TooMany>>()?;

    let mut layouts = type_facts
        .dynamic_layouts
        .iter()
        .map(|&(aggregate, child, expression)| (aggregate.get(), child, expression.0))
        .collect::<Vec<_>>();
    layouts.sort_unstable();
    let layouts = layouts
        .into_iter()
        .map(|(aggregate, child, expression)| DynamicLayoutEntry {
            aggregate,
            child,
            expression,
        })
        .collect();

    builder
        .rkyv(
            TableKind::TypeFacts,
            &TypeFactsBlob {
                dictionary,
                passed,
                complex,
                layouts,
            },
        )
        .map_err(|_| TooMany)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct TypeFactsView<'a> {
    strings: Strings<'a>,
    data: &'a TypeFactsBlob,
}

impl<'a> TypeFactsView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .type_facts
            .get_or_init(|| image.decode_rkyv(TableKind::TypeFacts).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub fn dictionary_index(self, ty: TypeId) -> Option<u64> {
        self.data
            .dictionary
            .binary_search_by_key(&ty.get(), |&(id, _)| id)
            .ok()
            .and_then(|found| self.data.dictionary.get(found))
            .map(|&(_, value)| value)
    }

    #[must_use]
    pub fn passed_by_value(self, ty: TypeId) -> Option<bool> {
        self.data
            .passed
            .binary_search_by_key(&ty.get(), |&(id, _)| id)
            .ok()
            .and_then(|found| self.data.passed.get(found))
            .map(|&(_, value)| value)
    }

    #[must_use]
    pub fn complex_part(self, name: &str, size: u64) -> Option<TypeId> {
        let key = |part: &ComplexPartEntry| (self.strings.get(StrId(part.name)), part.size);
        self.data
            .complex
            .binary_search_by(|part| key(part).cmp(&(name, size)))
            .ok()
            .and_then(|found| self.data.complex.get(found))
            .map(|part| TypeId::new(part.ty))
    }

    #[must_use]
    pub fn dynamic_layout(self, aggregate: TypeId, child: LayoutChild) -> Option<ExpressionId> {
        let key = (aggregate.get(), child);
        self.data
            .layouts
            .binary_search_by_key(&key, |layout| (layout.aggregate, layout.child))
            .ok()
            .and_then(|found| self.data.layouts.get(found))
            .map(|layout| ExpressionId(layout.expression))
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<TypeFactsBlob>(TableKind::TypeFacts)? else {
        return Ok(());
    };
    let strings = image.strings();
    let types = image.table::<super::types::TypeRecord>().len();
    let expressions = image.table::<super::locations::ExpressionRecord>().len();
    let valid_type = |ty: u32| ty != NONE && (ty as usize) < types;

    if !blob
        .dictionary
        .is_sorted_by(|earlier, later| earlier.0.to_native() < later.0.to_native())
        || !blob
            .dictionary
            .iter()
            .all(|fact| valid_type(fact.0.to_native()))
        || !blob
            .passed
            .is_sorted_by(|earlier, later| earlier.0.to_native() < later.0.to_native())
        || !blob
            .passed
            .iter()
            .all(|fact| valid_type(fact.0.to_native()))
    {
        return Err("a type fact is malformed".into());
    }

    if !blob.complex.iter().all(|part| {
        strings.contains(StrId(part.name.to_native())) && valid_type(part.ty.to_native())
    }) || !blob.complex.is_sorted_by(|earlier, later| {
        (
            strings.get(StrId(earlier.name.to_native())),
            earlier.size.to_native(),
        ) < (
            strings.get(StrId(later.name.to_native())),
            later.size.to_native(),
        )
    }) {
        return Err("a complex number's part is malformed".into());
    }

    if !blob.layouts.iter().all(|layout| {
        valid_type(layout.aggregate.to_native())
            && (layout.expression.to_native() as usize) < expressions
    }) || !blob.layouts.is_sorted_by(|earlier, later| {
        (earlier.aggregate.to_native(), &earlier.child)
            < (later.aggregate.to_native(), &later.child)
    }) {
        return Err("a run-time layout is malformed".into());
    }

    Ok(())
}
