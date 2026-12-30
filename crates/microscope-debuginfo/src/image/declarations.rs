use std::sync::Arc;

use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, NONE, TableKind};
use microscope_core::{ImageAddress, IntegerValue, TypeId};

#[derive(Debug, Clone, Default)]
pub struct Declarations {
    pub constants: Vec<(Arc<str>, IntegerValue)>,

    pub vtables: Vec<(ImageAddress, TypeId)>,

    pub producers: Vec<Arc<str>>,
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct DeclarationsBlob {
    pub constants: Vec<NamedConstantEntry>,
    pub vtables: Vec<(u64, u32)>,
    pub producers: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct NamedConstantEntry {
    pub name: u32,
    pub value: IntValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum IntValue {
    Signed(i128),
    Unsigned(u128),
}

impl From<IntValue> for IntegerValue {
    fn from(value: IntValue) -> Self {
        match value {
            IntValue::Signed(value) => Self::Signed(value),
            IntValue::Unsigned(value) => Self::Unsigned(value),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the declarations do not fit an image")]
pub struct TooMany;

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    declarations: &Declarations,
) -> Result<(), TooMany> {
    let mut constants = declarations.constants.iter().rev().collect::<Vec<_>>();
    constants.sort_by(|(left, _), (right, _)| left.cmp(right));
    constants.dedup_by(|(later, _), (earlier, _)| later == earlier);
    let constants = constants
        .into_iter()
        .map(|(name, value)| {
            let value = match *value {
                IntegerValue::Signed(value) => IntValue::Signed(value),
                IntegerValue::Unsigned(value) => IntValue::Unsigned(value),
            };
            Ok(NamedConstantEntry {
                name: strings.push(name).ok_or(TooMany)?.0,
                value,
            })
        })
        .collect::<Result<Vec<_>, TooMany>>()?;

    let mut vtables = declarations.vtables.iter().rev().collect::<Vec<_>>();
    vtables.sort_by_key(|(address, _)| *address);
    vtables.dedup_by_key(|(address, _)| *address);
    let vtables = vtables
        .into_iter()
        .map(|(address, ty)| (address.get(), ty.get()))
        .collect::<Vec<_>>();

    let mut named = std::collections::HashSet::new();
    let mut producers = Vec::new();
    for producer in &declarations.producers {
        let id = strings.push(producer).ok_or(TooMany)?.0;
        if named.insert(id) {
            producers.push(id);
        }
    }

    if constants.is_empty() && vtables.is_empty() && producers.is_empty() {
        return Ok(());
    }

    builder
        .rkyv(
            TableKind::Declarations,
            &DeclarationsBlob {
                constants,
                vtables,
                producers,
            },
        )
        .map_err(|_| TooMany)?;

    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct DeclarationView<'a> {
    strings: Strings<'a>,
    data: &'a DeclarationsBlob,
}

impl<'a> DeclarationView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image.caches().declarations.get_or_init(|| {
            image
                .decode_rkyv(TableKind::Declarations)
                .unwrap_or_default()
        });
        Self {
            strings: image.strings(),
            data,
        }
    }

    fn name(self, record: &NamedConstantEntry) -> &'a str {
        self.strings.get(StrId(record.name))
    }

    #[must_use]
    pub fn constant(self, name: &str) -> Option<IntegerValue> {
        let found = self
            .data
            .constants
            .binary_search_by(|record| self.name(record).cmp(name))
            .ok()?;
        Some(self.data.constants.get(found)?.value.into())
    }

    #[must_use]
    pub fn constants(self) -> impl ExactSizeIterator<Item = (&'a str, IntegerValue)> + 'a {
        self.data
            .constants
            .iter()
            .map(move |record| (self.name(record), record.value.into()))
    }

    #[must_use]
    pub fn vtable(self, address: ImageAddress) -> Option<TypeId> {
        let found = self
            .data
            .vtables
            .binary_search_by_key(&address.get(), |&(addr, _)| addr)
            .ok()?;
        Some(TypeId::new(self.data.vtables.get(found)?.1))
    }

    #[must_use]
    pub fn vtables(self) -> impl ExactSizeIterator<Item = (ImageAddress, TypeId)> + 'a {
        self.data
            .vtables
            .iter()
            .map(|&(address, ty)| (ImageAddress::new(address), TypeId::new(ty)))
    }

    #[must_use]
    pub fn producers(self) -> impl ExactSizeIterator<Item = &'a str> + 'a {
        self.data
            .producers
            .iter()
            .map(move |&id| self.strings.get(StrId(id)))
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<DeclarationsBlob>(TableKind::Declarations)? else {
        return Ok(());
    };
    let strings = image.strings();
    if !blob
        .constants
        .iter()
        .all(|record| strings.contains(StrId(record.name.to_native())))
        || !blob.constants.is_sorted_by(|earlier, later| {
            strings.get(StrId(earlier.name.to_native()))
                < strings.get(StrId(later.name.to_native()))
        })
    {
        return Err("a named constant is malformed".into());
    }

    let types = image.table::<super::types::TypeRecord>().len();
    if !blob
        .vtables
        .iter()
        .all(|record| record.1.to_native() != NONE && (record.1.to_native() as usize) < types)
        || !blob
            .vtables
            .is_sorted_by(|earlier, later| earlier.0.to_native() < later.0.to_native())
    {
        return Err("a vtable is malformed".into());
    }

    let mut producers = blob
        .producers
        .iter()
        .map(|id| id.to_native())
        .collect::<Vec<_>>();
    producers.sort_unstable();
    if !producers.iter().all(|id| strings.contains(StrId(*id)))
        || producers
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a == b))
    {
        return Err("a producer is malformed".into());
    }

    Ok(())
}
