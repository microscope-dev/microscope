use rayon::iter::{IntoParallelRefIterator as _, ParallelIterator as _};
use rayon::slice::ParallelSlice as _;

use super::{
    ACCESSIBILITY, Arc, ArchivedNameIndexEntry, ArchivedTypesBlob, ArrayDimension, BIT_RANGE,
    BYTE_OFFSET, BaseClass, BaseClassVirtuality, BaseType, ColumnNumber, ENCODINGS,
    EnumerationOrigin, Enumerator, FunctionRecord, GenericRecord, GoKind, GoTypeAttributes,
    IdentityEntry, Image, LineNumber, MODIFIERS, MemberEntry, ModuleImageId, NONE, NameIndexEntry,
    ORDERINGS, ORIGINS, OnceLock, RECORDS, REFERENCES, RELATIONSHIPS, RUNTIME, RecordMember,
    RecordMemberLayout, STORAGE, SourceFileId, SourceLocation, StrId, Strings, TYPE_ARGUMENT,
    TableKind, TypeArgument, TypeEntry, TypeId, TypeIdentity, TypeInfo, TypeKind, TypeNode,
    TypeReference, TypesBlob, UNKNOWN_ARGUMENT, VALUE_ARGUMENT, Variant, VariantDiscriminant,
    VariantSelection, VariantSelector, decode_integer, decoded, identity_flags, index, join_u128,
    kinds, language_of, member_flags, slice_words_of, type_flags, valid_language,
    valid_slice_words,
};

#[derive(Debug, Clone, Copy)]
pub struct TypeView<'a> {
    strings: Strings<'a>,
    data: &'a TypesBlob,
}

fn find_named<'a>(
    strings: Strings<'a>,
    names: &'a [NameIndexEntry],
    name: &str,
) -> impl Iterator<Item = u32> + 'a {
    let wanted = index::hash(name.as_bytes());
    let first = names.partition_point(|entry| entry.hash < wanted);
    let rest = names.get(first..).unwrap_or_default();
    let matching = rest
        .get(..rest.partition_point(|entry| entry.hash == wanted))
        .unwrap_or_default();
    let name = name.as_bytes().to_vec();
    matching
        .iter()
        .filter(move |entry| strings.bytes(StrId(entry.name)) == name)
        .map(|entry| entry.value)
}

fn slice<T>(table: &[T], first: u32, count: u32) -> &[T] {
    let start = first as usize;
    table.get(start..start + count as usize).unwrap_or_default()
}

fn slice_bounds(first: u32, count: u32, len: usize) -> bool {
    (first as usize)
        .checked_add(count as usize)
        .is_some_and(|end| end <= len)
}

impl<'a> TypeView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .types
            .get_or_init(|| image.decode_rkyv(TableKind::Types).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub const fn len(self) -> usize {
        self.data.types.len()
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.data.types.is_empty()
    }

    pub fn named(self, name: &str) -> impl Iterator<Item = TypeId> + 'a {
        find_named(self.strings, &self.data.names, name).map(TypeId::new)
    }

    pub fn with_base(self, base: &str) -> impl Iterator<Item = TypeId> + 'a {
        find_named(self.strings, &self.data.base_names, base).map(TypeId::new)
    }

    pub fn with_enumerator(self, name: &str) -> impl Iterator<Item = TypeId> + 'a {
        find_named(self.strings, &self.data.enumerator_names, name).map(TypeId::new)
    }

    #[must_use]
    pub fn class(self, id: TypeId) -> Option<u32> {
        self.data.classes.get(id.index()).copied()
    }

    #[must_use]
    pub fn go_runtime_type(self, offset: u64) -> Option<TypeId> {
        let index = self
            .data
            .runtime_types
            .binary_search_by_key(&offset, |&(key, _)| key)
            .ok()?;
        Some(TypeId::new(self.data.runtime_types.get(index)?.1))
    }

    pub fn go_runtime_types(self) -> impl Iterator<Item = (u64, TypeId)> + 'a {
        self.data
            .runtime_types
            .iter()
            .map(|&(offset, ty)| (offset, TypeId::new(ty)))
    }

    fn text(self, id: u32) -> Arc<str> {
        self.strings.get(StrId(id)).into()
    }

    pub fn aggregates_named(
        self,
        keep: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = TypeId> + 'a {
        (0_u32..)
            .zip(&self.data.types)
            .filter(move |(_, record)| {
                matches!(record.kind, kinds::RECORD | kinds::VARIANT)
                    && keep(self.strings.get(StrId(record.name)))
            })
            .map(|(id, _)| TypeId::new(id))
    }

    fn optional_text(self, id: u32) -> Option<Arc<str>> {
        (id != NONE).then(|| self.text(id))
    }

    #[must_use]
    pub fn node(self, image: ModuleImageId, id: TypeId) -> Option<TypeNode> {
        let record = self.data.types.get(id.index())?;
        let reference = TypeReference { image, id };
        if record.kind == kinds::MALFORMED {
            return Some(TypeNode::Malformed {
                reference,
                description: self.text(record.name),
            });
        }

        let Some(kind) = self.kind(image, record) else {
            debug_assert!(
                false,
                "validation checked type {id:?}'s targets and dimensions"
            );
            return Some(TypeNode::Malformed {
                reference,
                description: "the image's record of the type does not decode".into(),
            });
        };

        Some(TypeNode::Resolved(TypeInfo {
            reference,
            name: self.text(record.name),
            byte_size: has(record, type_flags::SIZED).then_some(record.byte_size),
            kind,
            identity: (record.identity != NONE)
                .then(|| self.data.identities.get(record.identity as usize))
                .flatten()
                .map(|identity| Arc::new(self.identity(image, identity))),
        }))
    }

    const fn reference(image: ModuleImageId, id: u32) -> Option<TypeReference> {
        if id == NONE {
            None
        } else {
            Some(TypeReference {
                image,
                id: TypeId::new(id),
            })
        }
    }

    fn base_type(self, record: &TypeEntry) -> BaseType {
        BaseType {
            name: self.text(record.text),
            base_name: self.text(record.base_name),
            encoding: decoded(&ENCODINGS, record.detail),
            byte_size: record.value,
            bit_size: has(record, type_flags::BIT_SIZED).then_some(record.bit_size),
        }
    }

    fn member(self, image: ModuleImageId, member: &MemberEntry) -> RecordMember {
        let declaration = if member.decl_file == NONE {
            None
        } else {
            LineNumber::new(member.decl_line).map(|line| SourceLocation {
                file: SourceFileId::new(member.decl_file),
                line,
                column: ColumnNumber::new(member.decl_column),
            })
        };
        RecordMember {
            name: self.optional_text(member.name),
            type_ref: TypeReference {
                image,
                id: TypeId::new(member.ty),
            },
            layout: member_layout(member.layout, member.offset, member.bit_size),
            accessibility: decoded(&ACCESSIBILITY, member.accessibility),
            artificial: member.flags & member_flags::ARTIFICIAL != 0,
            embedded: member.flags & member_flags::EMBEDDED != 0,
            declaration,
        }
    }

    fn members(self, image: ModuleImageId, first: u32, count: u32) -> Arc<[RecordMember]> {
        slice(&self.data.members, first, count)
            .iter()
            .map(|member| self.member(image, member))
            .collect()
    }

    fn bases(self, image: ModuleImageId, record: &TypeEntry) -> Arc<[BaseClass]> {
        slice(&self.data.bases, record.bases_first, record.bases_count)
            .iter()
            .map(|base| BaseClass {
                type_ref: TypeReference {
                    image,
                    id: TypeId::new(base.ty),
                },
                layout: member_layout(base.layout, base.offset, base.bit_size),
                accessibility: decoded(&ACCESSIBILITY, base.accessibility),
                virtuality: if base.virtual_base {
                    BaseClassVirtuality::Virtual
                } else {
                    BaseClassVirtuality::None
                },
            })
            .collect()
    }

    #[expect(clippy::too_many_lines, reason = "one arm for each kind of type")]
    fn kind(self, image: ModuleImageId, record: &TypeEntry) -> Option<TypeKind> {
        let target = Self::reference(image, record.target);
        let required = || target;
        let incomplete = has(record, type_flags::INCOMPLETE);
        Some(match record.kind {
            kinds::BASE => TypeKind::Base(self.base_type(record)),
            kinds::ENUMERATION => TypeKind::Enumeration {
                representation: self.base_type(record),
                underlying: target,
                enumerators: slice(
                    &self.data.enumerators,
                    record.parts_first,
                    record.parts_count,
                )
                .iter()
                .map(|enumerator| Enumerator {
                    name: self.text(enumerator.name),
                    value: decode_integer(
                        enumerator.value_lo,
                        enumerator.value_hi,
                        enumerator.signed,
                    ),
                })
                .collect(),
                origin: if has(record, type_flags::NAMED_CONSTANTS) {
                    EnumerationOrigin::NamedConstants
                } else {
                    EnumerationOrigin::Language
                },
                scoped: has(record, type_flags::SCOPED),
            },
            kinds::POINTER => TypeKind::Pointer {
                target,
                address_class: record.value,
            },
            kinds::REFERENCE => TypeKind::Reference {
                kind: decoded(&REFERENCES, record.detail),
                target: required()?,
                address_class: record.value,
            },
            kinds::ARRAY => TypeKind::Array {
                element: required()?,
                dimensions: slice(
                    &self.data.dimensions,
                    record.parts_first,
                    record.parts_count,
                )
                .iter()
                .map(|dimension| ArrayDimension {
                    lower_bound: join_u128(dimension.lower_lo, dimension.lower_hi).cast_signed(),
                    count: dimension.count,
                })
                .collect(),
                ordering: decoded(&ORDERINGS, record.detail),
            },
            kinds::RUNTIME_ARRAY => TypeKind::RuntimeArray {
                element: required()?,
                dimensions: slice(
                    &self.data.runtime_dimensions,
                    record.parts_first,
                    record.parts_count,
                )
                .iter()
                .map(|dimension| dimension.dimension())
                .collect::<Option<_>>()?,
                ordering: decoded(&ORDERINGS, record.detail),
            },
            kinds::SLICE => TypeKind::Slice {
                element: required()?,
                words: slice_words_of(record.value),
                text: has(record, type_flags::TEXT),
            },
            kinds::RECORD => TypeKind::Record {
                kind: decoded(&RECORDS, record.detail),
                members: self.members(image, record.parts_first, record.parts_count),
                bases: self.bases(image, record),
                incomplete,
            },
            kinds::UNION => TypeKind::Union {
                members: self.members(image, record.parts_first, record.parts_count),
                incomplete,
            },
            kinds::VARIANT => {
                let variants = slice(
                    &self.data.variants,
                    record.variants_first,
                    record.variants_count,
                )
                .iter()
                .map(|variant| Variant {
                    name: self.optional_text(variant.name),
                    selection: if variant.default {
                        VariantSelection::Default
                    } else {
                        VariantSelection::Selectors(
                            slice(
                                &self.data.selectors,
                                variant.selectors_first,
                                variant.selectors_count,
                            )
                            .iter()
                            .map(|selector| {
                                let low = decode_integer(
                                    selector.low_lo,
                                    selector.low_hi,
                                    selector.low_signed,
                                );
                                if selector.range {
                                    VariantSelector::Range {
                                        low,
                                        high: decode_integer(
                                            selector.high_lo,
                                            selector.high_hi,
                                            selector.high_signed,
                                        ),
                                    }
                                } else {
                                    VariantSelector::Value(low)
                                }
                            })
                            .collect(),
                        )
                    },
                    members: self.members(image, variant.members_first, variant.members_count),
                })
                .collect();
                let discriminant = if has(record, type_flags::STORED) {
                    VariantDiscriminant::Stored(
                        self.member(image, self.data.members.get(record.discriminant as usize)?),
                    )
                } else if has(record, type_flags::TAG_TYPE) {
                    VariantDiscriminant::TagType(required()?)
                } else {
                    VariantDiscriminant::Absent
                };

                TypeKind::Variant {
                    storage: decoded(&STORAGE, record.detail),
                    common_members: self.members(image, record.parts_first, record.parts_count),
                    bases: self.bases(image, record),
                    discriminant: Box::new(discriminant),
                    variants,
                    incomplete,
                }
            }
            kinds::MODIFIED => TypeKind::Modified {
                modifier: decoded(&MODIFIERS, record.detail),
                target: required()?,
            },
            kinds::NAMED => TypeKind::Named {
                target,
                relationship: decoded(&RELATIONSHIPS, record.detail),
            },
            kinds::UNSPECIFIED => TypeKind::Unspecified,
            kinds::FUNCTION => TypeKind::Function,
            kinds::SIGNATURE => TypeKind::Signature {
                returns: target,
                parameters: slice(
                    &self.data.parameters,
                    record.parts_first,
                    record.parts_count,
                )
                .iter()
                .map(|&parameter| TypeReference {
                    image,
                    id: TypeId::new(parameter),
                })
                .collect(),
                variadic: has(record, type_flags::VARIADIC),
                prototyped: has(record, type_flags::PROTOTYPED),
            },
            _ => TypeKind::Opaque {
                description: self.text(record.text),
            },
        })
    }

    fn identity(self, image: ModuleImageId, record: &IdentityEntry) -> TypeIdentity {
        let segments = |first: u32, count: u32| -> Arc<[Arc<str>]> {
            slice(&self.data.identity_strings, first, count)
                .iter()
                .map(|&segment| self.text(segment))
                .collect()
        };

        TypeIdentity {
            language: language_of(record.language, record.other_language),
            path: segments(record.path_first, record.path_count),
            inline_namespaces: segments(record.inline_first, record.inline_count),
            base: self.text(record.base),
            arguments: slice(
                &self.data.arguments,
                record.arguments_first,
                record.arguments_count,
            )
            .iter()
            .map(|argument| match argument.kind {
                TYPE_ARGUMENT => TypeArgument::Type(TypeReference {
                    image,
                    id: TypeId::new(argument.reference),
                }),
                VALUE_ARGUMENT => TypeArgument::Value(decode_integer(
                    argument.value_lo,
                    argument.value_hi,
                    argument.value_signed,
                )),
                _ => TypeArgument::Unknown(self.text(argument.reference)),
            })
            .collect(),
            pack: (record.pack != NONE).then_some(record.pack as usize),
            origin: decoded(&ORIGINS, record.origin),
            go: (record.flags & identity_flags::GO != 0).then(|| GoTypeAttributes {
                kind: GoKind::from_abi(record.go_kind),
                runtime_type: (record.flags & identity_flags::RUNTIME_TYPE != 0)
                    .then_some(record.runtime_type),
            }),
        }
    }
}

const fn has(record: &TypeEntry, flag: u16) -> bool {
    record.flags & flag != 0
}

const fn member_layout(layout: u8, offset: u64, bit_size: u64) -> RecordMemberLayout {
    match layout {
        BYTE_OFFSET => RecordMemberLayout::ByteOffset(offset),
        BIT_RANGE => RecordMemberLayout::BitRange {
            bit_offset: offset,
            bit_size,
        },
        _ => RecordMemberLayout::Runtime,
    }
}

/// Lazily decodes and caches [`TypeNode`]s per [`TypeId`] over an [`Arc<Image>`].
///
/// Using per-slot [`OnceLock`]s avoids decoding a binary's entire type graph
/// upfront while handing out stable `&TypeNode` references to callers.
#[derive(Debug)]
pub struct TypeTable {
    image: Arc<Image>,
    id: ModuleImageId,
    decoded: Box<[OnceLock<Box<TypeNode>>]>,

    coroutines: OnceLock<
        std::collections::BTreeMap<TypeId, Result<microscope_core::CoroutineInfo, Arc<str>>>,
    >,
}

impl TypeTable {
    #[must_use]
    pub fn new(image: Arc<Image>, id: ModuleImageId) -> Self {
        let count = count(&image).unwrap_or(0);
        Self {
            image,
            id,
            decoded: (0..count).map(|_| OnceLock::new()).collect(),
            coroutines: OnceLock::new(),
        }
    }

    pub fn tables(&self) -> &Image {
        &self.image
    }

    pub fn view(&self) -> TypeView<'_> {
        TypeView::new(&self.image)
    }

    pub const fn image(&self) -> ModuleImageId {
        self.id
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.decoded.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.decoded.is_empty()
    }

    pub fn node(&self, id: TypeId) -> Option<&TypeNode> {
        Some(self.decoded_node(self.decoded.get(id.index())?, id))
    }

    fn decoded_node<'s>(&'s self, slot: &'s OnceLock<Box<TypeNode>>, id: TypeId) -> &'s TypeNode {
        slot.get_or_init(|| {
            Box::new(self.view().node(self.id, id).unwrap_or_else(|| {
                debug_assert!(false, "type {id:?} has a slot but no record");
                TypeNode::Malformed {
                    reference: TypeReference { image: self.id, id },
                    description: "the image has no record of the type".into(),
                }
            }))
        })
    }

    pub fn info(&self, reference: TypeReference) -> Option<&TypeInfo> {
        if reference.image != self.id {
            return None;
        }

        match self.node(reference.id)? {
            TypeNode::Resolved(info) => Some(info),
            TypeNode::Malformed { .. } => None,
        }
    }

    pub fn coroutine(
        &self,
        id: TypeId,
    ) -> Option<Result<&microscope_core::CoroutineInfo, &Arc<str>>> {
        self.coroutines
            .get_or_init(|| crate::debug_info::coroutines::in_table(self))
            .get(&id)
            .map(Result::as_ref)
    }

    pub fn nodes(&self) -> impl ExactSizeIterator<Item = &TypeNode> + '_ {
        self.decoded
            .iter()
            .zip(crate::image::ids(self.decoded.len()))
            .map(|(slot, id)| self.decoded_node(slot, TypeId::new(id)))
    }
}

impl microscope_core::type_identity::TypeLookup for TypeTable {
    fn type_info(&self, reference: TypeReference) -> Option<&TypeInfo> {
        self.info(reference)
    }
}

pub(in crate::image) fn count(image: &Image) -> Result<usize, String> {
    Ok(image
        .access_rkyv::<TypesBlob>(TableKind::Types)?
        .map_or(0, |blob| blob.types.len()))
}

pub(in crate::image) fn validate(image: &Image) -> Result<(), String> {
    let blob = image.access_rkyv::<TypesBlob>(TableKind::Types)?;
    let types = blob.map_or(0, |blob| blob.types.len());

    if !image
        .table::<GenericRecord>()
        .iter()
        .all(|generic| valid_type(generic.argument.get(), types))
        || !image
            .table::<FunctionRecord>()
            .iter()
            .all(|function| valid_optional_type(function.coroutine.get(), types))
    {
        return Err("a function names a type the image lacks".into());
    }

    let Some(blob) = blob else {
        return Ok(());
    };

    let strings = image.strings();
    validate_types(blob, strings)?;
    validate_lists(image, blob, strings)?;
    validate_indexes(blob, strings)
}

#[derive(Default)]
struct Cursors {
    members: u32,
    bases: u32,
    variants: u32,
    selectors: u32,
    enumerators: u32,
    dimensions: u32,
    runtime_dimensions: u32,
    parameters: u32,
    identities: u32,
}

const fn follows(cursor: &mut u32, first: u32, count: u32) -> bool {
    let fits = first == *cursor;
    *cursor = cursor.saturating_add(count);
    fits
}

const fn empty_span(first: u32, count: u32) -> bool {
    first == 0 && count == 0
}

const fn valid_type(id: u32, types: usize) -> bool {
    (id as usize) < types
}

const fn valid_optional_type(id: u32, types: usize) -> bool {
    id == NONE || valid_type(id, types)
}

#[expect(clippy::too_many_lines, reason = "one rule for each kind of type")]
fn validate_types(blob: &ArchivedTypesBlob, strings: Strings<'_>) -> Result<(), String> {
    use type_flags as f;
    let count = blob.types.len();
    let text = |id: u32| strings.contains(StrId(id));
    let mut cursors = Cursors::default();

    for record in blob.types.iter() {
        let flags = record.flags.to_native();
        let only = |allowed: u16| flags & !allowed == 0;
        let unused = |id: u32| id == NONE;
        let none = |value: u64| value == 0;
        let rec_name = record.name.to_native();
        let rec_text = record.text.to_native();
        let rec_base_name = record.base_name.to_native();
        let rec_identity = record.identity.to_native();
        let rec_target = record.target.to_native();
        let parts_first = record.parts_first.to_native();
        let parts_count = record.parts_count.to_native();
        let bases_first = record.bases_first.to_native();
        let bases_count = record.bases_count.to_native();
        let variants_first = record.variants_first.to_native();
        let variants_count = record.variants_count.to_native();
        let discriminant = record.discriminant.to_native();
        let byte_size = record.byte_size.to_native();
        let value = record.value.to_native();
        let bit_size = record.bit_size.to_native();

        let no_text = unused(rec_text) && unused(rec_base_name);
        let base_type = || {
            text(rec_text)
                && text(rec_base_name)
                && usize::from(record.detail) < ENCODINGS.len()
                && (flags & f::BIT_SIZED != 0 || none(bit_size))
        };

        let plain = no_text
            && none(value)
            && none(bit_size)
            && record.detail == 0
            && empty_span(parts_first, parts_count);
        let no_bases = empty_span(bases_first, bases_count);
        let no_variants = empty_span(variants_first, variants_count) && unused(discriminant);

        if !text(rec_name) {
            return Err("a type is malformed".into());
        }

        let valid = match record.kind {
            kinds::MALFORMED => {
                plain
                    && flags == 0
                    && unused(rec_target)
                    && unused(rec_identity)
                    && none(byte_size)
                    && no_bases
                    && no_variants
            }
            kinds::BASE => {
                base_type()
                    && only(f::SIZED | f::BIT_SIZED)
                    && unused(rec_target)
                    && empty_span(parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::ENUMERATION => {
                base_type()
                    && only(f::SIZED | f::BIT_SIZED | f::NAMED_CONSTANTS | f::SCOPED)
                    && valid_optional_type(rec_target, count)
                    && follows(&mut cursors.enumerators, parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::POINTER => {
                no_text
                    && record.detail == 0
                    && none(bit_size)
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED)
                    && valid_optional_type(rec_target, count)
                    && no_bases
                    && no_variants
            }
            kinds::REFERENCE => {
                no_text
                    && usize::from(record.detail) < REFERENCES.len()
                    && none(bit_size)
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED)
                    && valid_type(rec_target, count)
                    && no_bases
                    && no_variants
            }
            kinds::ARRAY => {
                no_text
                    && usize::from(record.detail) < ORDERINGS.len()
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED)
                    && valid_type(rec_target, count)
                    && follows(&mut cursors.dimensions, parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::RUNTIME_ARRAY => {
                no_text
                    && usize::from(record.detail) < ORDERINGS.len()
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED)
                    && valid_type(rec_target, count)
                    && slice_bounds(parts_first, parts_count, blob.runtime_dimensions.len())
                    && {
                        let start = parts_first as usize;
                        blob.runtime_dimensions
                            .get(start..start + parts_count as usize)
                            .is_some_and(|dimensions| {
                                dimensions
                                    .iter()
                                    .all(super::ArchivedRuntimeDimensionEntry::valid)
                            })
                    }
                    && follows(&mut cursors.runtime_dimensions, parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::SLICE => {
                no_text
                    && valid_slice_words(value)
                    && none(bit_size)
                    && record.detail == 0
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED | f::TEXT)
                    && valid_type(rec_target, count)
                    && no_bases
                    && no_variants
            }
            kinds::RECORD => {
                no_text
                    && usize::from(record.detail) < RECORDS.len()
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED | f::INCOMPLETE)
                    && unused(rec_target)
                    && follows(&mut cursors.members, parts_first, parts_count)
                    && follows(&mut cursors.bases, bases_first, bases_count)
                    && no_variants
            }
            kinds::UNION => {
                no_text
                    && record.detail == 0
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED | f::INCOMPLETE)
                    && unused(rec_target)
                    && follows(&mut cursors.members, parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::VARIANT => {
                let stored = flags & f::STORED != 0;
                let tag = flags & f::TAG_TYPE != 0;
                let ok = no_text
                    && usize::from(record.detail) < STORAGE.len()
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED | f::INCOMPLETE | f::STORED | f::TAG_TYPE)
                    && !(stored && tag)
                    && if tag {
                        valid_type(rec_target, count)
                    } else {
                        unused(rec_target)
                    }
                    && follows(&mut cursors.members, parts_first, parts_count)
                    && follows(&mut cursors.bases, bases_first, bases_count)
                    && follows(&mut cursors.variants, variants_first, variants_count);

                ok && slice_bounds(variants_first, variants_count, blob.variants.len())
                    && blob
                        .variants
                        .get(
                            variants_first as usize
                                ..variants_first as usize + variants_count as usize,
                        )
                        .unwrap_or_default()
                        .iter()
                        .all(|variant| {
                            let v_name = variant.name.to_native();
                            let sel_first = variant.selectors_first.to_native();
                            let sel_count = variant.selectors_count.to_native();
                            let mem_first = variant.members_first.to_native();
                            let mem_count = variant.members_count.to_native();
                            (v_name == NONE || text(v_name))
                                && (!variant.default || sel_count == 0)
                                && follows(&mut cursors.selectors, sel_first, sel_count)
                                && follows(&mut cursors.members, mem_first, mem_count)
                        })
                    && if stored {
                        follows(&mut cursors.members, discriminant, 1)
                    } else {
                        unused(discriminant)
                    }
            }
            kinds::MODIFIED => {
                no_text
                    && usize::from(record.detail) < MODIFIERS.len()
                    && none(value)
                    && none(bit_size)
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED)
                    && valid_type(rec_target, count)
                    && no_bases
                    && no_variants
            }
            kinds::NAMED => {
                no_text
                    && usize::from(record.detail) < RELATIONSHIPS.len()
                    && none(value)
                    && none(bit_size)
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED)
                    && valid_optional_type(rec_target, count)
                    && no_bases
                    && no_variants
            }
            kinds::UNSPECIFIED | kinds::FUNCTION => {
                plain && only(f::SIZED) && unused(rec_target) && no_bases && no_variants
            }
            kinds::SIGNATURE => {
                no_text
                    && record.detail == 0
                    && none(value)
                    && none(bit_size)
                    && only(f::SIZED | f::VARIADIC | f::PROTOTYPED)
                    && valid_optional_type(rec_target, count)
                    && follows(&mut cursors.parameters, parts_first, parts_count)
                    && no_bases
                    && no_variants
            }
            kinds::OPAQUE => {
                text(rec_text)
                    && unused(rec_base_name)
                    && record.detail == 0
                    && none(value)
                    && none(bit_size)
                    && empty_span(parts_first, parts_count)
                    && only(f::SIZED)
                    && unused(rec_target)
                    && no_bases
                    && no_variants
            }
            _ => false,
        };

        let sized = flags & f::SIZED != 0 || none(byte_size);
        let identity = unused(rec_identity) || follows(&mut cursors.identities, rec_identity, 1);

        if !valid || !sized || !identity {
            return Err("a type is malformed".into());
        }
    }

    let lengths = [
        (cursors.members, blob.members.len()),
        (cursors.bases, blob.bases.len()),
        (cursors.variants, blob.variants.len()),
        (cursors.selectors, blob.selectors.len()),
        (cursors.enumerators, blob.enumerators.len()),
        (cursors.dimensions, blob.dimensions.len()),
        (cursors.runtime_dimensions, blob.runtime_dimensions.len()),
        (cursors.parameters, blob.parameters.len()),
        (cursors.identities, blob.identities.len()),
    ];

    if !lengths
        .iter()
        .all(|(cursor, length)| *cursor as usize == *length)
    {
        return Err("the type lists do not match their types".into());
    }

    Ok(())
}

const fn valid_layout(layout: u8, offset: u64, bit_size: u64) -> bool {
    match layout {
        BYTE_OFFSET => bit_size == 0,
        BIT_RANGE => true,
        RUNTIME => offset == 0 && bit_size == 0,
        _ => false,
    }
}

const fn valid_decl(file: u32, line: u64, column: u64, files: usize) -> bool {
    if file == NONE {
        line == 0 && column == 0
    } else {
        (file as usize) < files && line != 0
    }
}

fn validate_lists(
    image: &Image,
    blob: &ArchivedTypesBlob,
    strings: Strings<'_>,
) -> Result<(), String> {
    let text = |id: u32| strings.contains(StrId(id));
    let types = blob.types.len();
    let files = image.table::<crate::image::lines::FileRecord>().len();

    if !blob.members.iter().all(|member| {
        let name = member.name.to_native();
        (name == NONE || text(name))
            && valid_type(member.ty.to_native(), types)
            && valid_layout(
                member.layout,
                member.offset.to_native(),
                member.bit_size.to_native(),
            )
            && usize::from(member.accessibility) < ACCESSIBILITY.len()
            && member.flags & !member_flags::ALL == 0
            && valid_decl(
                member.decl_file.to_native(),
                member.decl_line.to_native(),
                member.decl_column.to_native(),
                files,
            )
    }) || !blob.bases.iter().all(|base| {
        valid_type(base.ty.to_native(), types)
            && valid_layout(
                base.layout,
                base.offset.to_native(),
                base.bit_size.to_native(),
            )
            && usize::from(base.accessibility) < ACCESSIBILITY.len()
    }) || !blob.selectors.iter().all(|selector| {
        selector.range
            || (selector.high_lo.to_native() == 0
                && selector.high_hi.to_native() == 0
                && !selector.high_signed)
    }) || !blob
        .enumerators
        .iter()
        .all(|enumerator| text(enumerator.name.to_native()))
        || !blob
            .parameters
            .iter()
            .all(|parameter| valid_type(parameter.to_native(), types))
    {
        return Err("a type's member, base, selector, enumerator or parameter is malformed".into());
    }

    let mut strings_cursor = 0;
    let mut arguments_cursor = 0;

    for identity in blob.identities.iter() {
        let go = identity.flags & identity_flags::GO != 0;
        let runtime = identity.flags & identity_flags::RUNTIME_TYPE != 0;
        let pack = identity.pack.to_native();
        let arguments_count = identity.arguments_count.to_native();
        if !follows(
            &mut strings_cursor,
            identity.path_first.to_native(),
            identity.path_count.to_native(),
        ) || !follows(
            &mut strings_cursor,
            identity.inline_first.to_native(),
            identity.inline_count.to_native(),
        ) || !follows(
            &mut arguments_cursor,
            identity.arguments_first.to_native(),
            arguments_count,
        ) || !text(identity.base.to_native())
            || (pack != NONE && pack > arguments_count)
            || usize::from(identity.origin) >= ORIGINS.len()
            || !valid_language(identity.language, identity.other_language.to_native())
            || identity.flags & !identity_flags::ALL != 0
            || (runtime && !go)
            || (!runtime && identity.runtime_type.to_native() != 0)
            || (!go && identity.go_kind != 0)
        {
            return Err("a type identity is malformed".into());
        }
    }

    if strings_cursor as usize != blob.identity_strings.len()
        || arguments_cursor as usize != blob.arguments.len()
        || !blob
            .identity_strings
            .iter()
            .all(|segment| text(segment.to_native()))
        || !blob.arguments.iter().all(|argument| {
            let zero_value = argument.value_lo.to_native() == 0
                && argument.value_hi.to_native() == 0
                && !argument.value_signed;
            let reference = argument.reference.to_native();
            match argument.kind {
                TYPE_ARGUMENT => zero_value && valid_type(reference, types),
                VALUE_ARGUMENT => reference == NONE,
                UNKNOWN_ARGUMENT => zero_value && text(reference),
                _ => false,
            }
        })
    {
        return Err("a type identity's segments or arguments are malformed".into());
    }

    Ok(())
}

const fn archived_name_key(entry: &ArchivedNameIndexEntry) -> (u32, u32, u32) {
    (
        entry.hash.to_native(),
        entry.value.to_native(),
        entry.name.to_native(),
    )
}

fn valid_archived_names(
    strings: &Strings<'_>,
    names: &[ArchivedNameIndexEntry],
    values: usize,
) -> bool {
    names.par_iter().all(|entry| {
        let name = StrId(entry.name.to_native());
        strings.contains(name)
            && (entry.value.to_native() as usize) < values
            && entry.hash.to_native() == index::hash(strings.bytes(name))
    }) && names.par_windows(2).all(|pair| {
        matches!(pair, [earlier, later] if archived_name_key(earlier) < archived_name_key(later))
    })
}

fn distinct_entries(strings: Strings<'_>, entries: &[ArchivedNameIndexEntry]) -> bool {
    entries
        .chunk_by(|earlier, later| {
            (earlier.hash.to_native(), earlier.value.to_native())
                == (later.hash.to_native(), later.value.to_native())
        })
        .all(|run| {
            run.len() == 1 || {
                let mut texts = run
                    .iter()
                    .map(|entry| strings.bytes(StrId(entry.name.to_native())))
                    .collect::<Vec<_>>();
                texts.sort_unstable();
                texts
                    .windows(2)
                    .all(|pair| matches!(pair, [a, b] if a != b))
            }
        })
}

#[expect(clippy::too_many_lines, reason = "one check for each index")]
fn validate_indexes(blob: &ArchivedTypesBlob, strings: Strings<'_>) -> Result<(), String> {
    let types = &blob.types;
    let identities = &blob.identities;
    let enumerators = &blob.enumerators;

    let resolved = |entry: &ArchivedNameIndexEntry| {
        types
            .get(entry.value.to_native() as usize)
            .is_some_and(|record| {
                record.kind != kinds::MALFORMED && record.name.to_native() == entry.name.to_native()
            })
    };

    if !valid_archived_names(&strings, &blob.names, types.len())
        || blob.names.len()
            != types
                .iter()
                .filter(|record| record.kind != kinds::MALFORMED)
                .count()
        || !blob.names.iter().all(resolved)
    {
        return Err("the type name index disagrees with the types".into());
    }

    let mut expected_bases = 0_usize;
    for record in types.iter() {
        if record.kind == kinds::MALFORMED || record.identity.to_native() == NONE {
            continue;
        }
        let identity = identities
            .get(record.identity.to_native() as usize)
            .ok_or("a type names no identity")?;
        let base = strings.get(StrId(identity.base.to_native()));
        expected_bases += 1 + usize::from(
            microscope_core::c_type_key_of_name(base).is_some_and(|key| key != base),
        );
    }

    let names_its_type = |entry: &ArchivedNameIndexEntry| {
        let Some(record) = types.get(entry.value.to_native() as usize) else {
            return false;
        };
        if record.kind == kinds::MALFORMED || record.identity.to_native() == NONE {
            return false;
        }
        let Some(identity) = identities.get(record.identity.to_native() as usize) else {
            return false;
        };
        let base = strings.get(StrId(identity.base.to_native()));
        let name = strings.get(StrId(entry.name.to_native()));
        base == name || microscope_core::c_type_key_of_name(base).is_some_and(|key| key == name)
    };

    if !valid_archived_names(&strings, &blob.base_names, types.len())
        || blob.base_names.len() != expected_bases
        || !blob.base_names.iter().all(names_its_type)
        || !distinct_entries(strings, &blob.base_names)
    {
        return Err("the type base index disagrees with the types".into());
    }

    let mut next_class = 0_u32;
    if blob.classes.len() != types.len()
        || !blob.classes.iter().all(|class| {
            let class = class.to_native();
            if class == next_class {
                next_class += 1;
                true
            } else {
                class < next_class
            }
        })
    {
        return Err("the type classes are malformed".into());
    }

    let mut enum_pairs = Vec::with_capacity(enumerators.len());
    for (type_id, record) in (0_u32..).zip(types.iter()) {
        if record.kind != kinds::ENUMERATION {
            continue;
        }
        let first = record.parts_first.to_native() as usize;
        let count = record.parts_count.to_native() as usize;
        let slice = enumerators
            .get(first..first + count)
            .ok_or("an enumeration's enumerators are missing")?;
        enum_pairs.extend(
            slice
                .iter()
                .map(|enumerator| (type_id, enumerator.name.to_native())),
        );
    }
    enum_pairs.sort_unstable();
    enum_pairs.dedup();

    if !valid_archived_names(&strings, &blob.enumerator_names, types.len())
        || blob.enumerator_names.len() != enum_pairs.len()
        || !blob.enumerator_names.iter().all(|entry| {
            enum_pairs
                .binary_search(&(entry.value.to_native(), entry.name.to_native()))
                .is_ok()
        })
        || !distinct_entries(strings, &blob.enumerator_names)
    {
        return Err("the enumerator index disagrees with the types".into());
    }

    let mut runtime_expected = Vec::with_capacity(blob.runtime_types.len());
    for (type_id, record) in (0_u32..).zip(types.iter()) {
        if record.kind == kinds::MALFORMED || record.identity.to_native() == NONE {
            continue;
        }
        let identity = identities
            .get(record.identity.to_native() as usize)
            .ok_or("a type names no identity")?;
        if identity.flags & identity_flags::RUNTIME_TYPE != 0 {
            runtime_expected.push((identity.runtime_type.to_native(), type_id));
        }
    }
    runtime_expected.sort_by_key(|&(offset, _)| offset);
    runtime_expected.dedup_by_key(|(offset, _)| *offset);

    if blob.runtime_types.len() != runtime_expected.len()
        || !blob
            .runtime_types
            .iter()
            .zip(&runtime_expected)
            .all(|(record, &(offset, index))| {
                record.0.to_native() == offset && record.1.to_native() == index
            })
    {
        return Err("the Go runtime type index disagrees with the types".into());
    }

    Ok(())
}
