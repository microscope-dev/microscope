use super::{
    ACCESSIBILITY, Arc, ArgumentRecord, ArrayDimension, BIT_RANGE, BYTE_OFFSET, BaseClass,
    BaseClassVirtuality, BaseRecord, BaseType, DimensionRecord, ENCODINGS, EnumerationOrigin,
    Enumerator, EnumeratorRecord, FunctionRecord, GenericRecord, GoKind, GoTypeAttributes,
    IdentityRecord, Image, IntegerRecord, Item, MODIFIERS, MemberRecord, ModuleImageId, NONE,
    NameEntry, ORDERINGS, ORIGINS, OnceLock, RECORDS, REFERENCES, RELATIONSHIPS, RUNTIME,
    RecordMember, RecordMemberLayout, RuntimeDimensionRecord, RuntimeTypeRecord, STORAGE,
    SelectorRecord, Span, StrId, Strings, TYPE_ARGUMENT, TableKind, TypeArgument, TypeId,
    TypeIdentity, TypeInfo, TypeKind, TypeNode, TypeRecord, TypeReference, U32, U64,
    UNKNOWN_ARGUMENT, VALUE_ARGUMENT, Variant, VariantDiscriminant, VariantRecord,
    VariantSelection, VariantSelector, decoded, identity_flags, index, kinds, language_of,
    member_flags, slice_words_of, type_flags, valid_language, valid_slice_words,
};

#[derive(Debug, Clone, Copy)]
pub struct TypeView<'a> {
    strings: Strings<'a>,
    types: &'a [TypeRecord],
    members: &'a [MemberRecord],
    bases: &'a [BaseRecord],
    variants: &'a [VariantRecord],
    selectors: &'a [SelectorRecord],
    enumerators: &'a [EnumeratorRecord],
    dimensions: &'a [DimensionRecord],
    runtime_dimensions: &'a [RuntimeDimensionRecord],
    parameters: &'a [Item],
    identities: &'a [IdentityRecord],
    identity_strings: &'a [Item],
    arguments: &'a [ArgumentRecord],
    names: &'a [NameEntry],
    base_names: &'a [NameEntry],
    classes: &'a [Item],
    enumerator_names: &'a [NameEntry],
    runtime_types: &'a [RuntimeTypeRecord],
}

impl<'a> TypeView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        Self {
            strings: image.strings(),
            types: image.table(),
            members: image.table(),
            bases: image.table(),
            variants: image.table(),
            selectors: image.table(),
            enumerators: image.table(),
            dimensions: image.table(),
            runtime_dimensions: image.table(),
            parameters: image.shared(TableKind::TypeParameters),
            identities: image.table(),
            identity_strings: image.shared(TableKind::IdentityStrings),
            arguments: image.table(),
            names: image.shared(TableKind::TypeNames),
            base_names: image.shared(TableKind::TypeBaseNames),
            classes: image.shared(TableKind::TypeClasses),
            enumerator_names: image.shared(TableKind::EnumeratorNames),
            runtime_types: image.table(),
        }
    }

    #[must_use]
    pub const fn len(self) -> usize {
        self.types.len()
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.types.is_empty()
    }

    pub fn named(self, name: &str) -> impl Iterator<Item = TypeId> + 'a {
        index::named(self.strings, self.names, name).map(TypeId::new)
    }

    pub fn with_base(self, base: &str) -> impl Iterator<Item = TypeId> + 'a {
        index::named(self.strings, self.base_names, base).map(TypeId::new)
    }

    pub fn with_enumerator(self, name: &str) -> impl Iterator<Item = TypeId> + 'a {
        index::named(self.strings, self.enumerator_names, name).map(TypeId::new)
    }

    #[must_use]
    pub fn class(self, id: TypeId) -> Option<u32> {
        Some(self.classes.get(id.index())?.value.get())
    }

    #[must_use]
    pub fn go_runtime_type(self, offset: u64) -> Option<TypeId> {
        let index = self
            .runtime_types
            .binary_search_by_key(&offset, |record| record.offset.get())
            .ok()?;
        Some(TypeId::new(self.runtime_types.get(index)?.ty.get()))
    }

    pub fn go_runtime_types(self) -> impl Iterator<Item = (u64, TypeId)> + 'a {
        self.runtime_types
            .iter()
            .map(|record| (record.offset.get(), TypeId::new(record.ty.get())))
    }

    fn text(self, id: U32) -> Arc<str> {
        self.strings.get(StrId(id.get())).into()
    }

    pub fn aggregates_named(
        self,
        keep: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = TypeId> + 'a {
        (0_u32..)
            .zip(self.types)
            .filter(move |(_, record)| {
                matches!(record.kind, kinds::RECORD | kinds::VARIANT)
                    && keep(self.strings.get(StrId(record.name.get())))
            })
            .map(|(id, _)| TypeId::new(id))
    }

    fn optional_text(self, id: U32) -> Option<Arc<str>> {
        (id.get() != NONE).then(|| self.text(id))
    }

    #[must_use]
    pub fn node(self, image: ModuleImageId, id: TypeId) -> Option<TypeNode> {
        let record = self.types.get(id.index())?;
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
            byte_size: has(record, type_flags::SIZED).then(|| record.byte_size.get()),
            kind,
            identity: (record.identity.get() != NONE)
                .then(|| self.identities.get(record.identity.get() as usize))
                .flatten()
                .map(|identity| Arc::new(self.identity(image, identity))),
        }))
    }

    fn reference(image: ModuleImageId, id: U32) -> Option<TypeReference> {
        (id.get() != NONE).then(|| TypeReference {
            image,
            id: TypeId::new(id.get()),
        })
    }

    fn base_type(self, record: &TypeRecord) -> BaseType {
        BaseType {
            name: self.text(record.text),
            base_name: self.text(record.base_name),
            encoding: decoded(&ENCODINGS, record.detail),
            byte_size: record.value.get(),
            bit_size: has(record, type_flags::BIT_SIZED).then(|| record.bit_size.get()),
        }
    }

    fn member(self, image: ModuleImageId, member: &MemberRecord) -> RecordMember {
        RecordMember {
            name: self.optional_text(member.name),
            type_ref: TypeReference {
                image,
                id: TypeId::new(member.ty.get()),
            },
            layout: member_layout(member.layout, member.offset.get(), member.bit_size.get()),
            accessibility: decoded(&ACCESSIBILITY, member.accessibility),
            artificial: member.flags & member_flags::ARTIFICIAL != 0,
            embedded: member.flags & member_flags::EMBEDDED != 0,
            declaration: member.declaration.get(),
        }
    }

    fn members(self, image: ModuleImageId, members: Span<MemberRecord>) -> Arc<[RecordMember]> {
        members
            .rows(self.members)
            .iter()
            .map(|member| self.member(image, member))
            .collect()
    }

    fn bases(self, image: ModuleImageId, record: &TypeRecord) -> Arc<[BaseClass]> {
        record
            .bases
            .rows(self.bases)
            .iter()
            .map(|base| BaseClass {
                type_ref: TypeReference {
                    image,
                    id: TypeId::new(base.ty.get()),
                },
                layout: member_layout(base.layout, base.offset.get(), base.bit_size.get()),
                accessibility: decoded(&ACCESSIBILITY, base.accessibility),
                virtuality: if base.virtual_base == 0 {
                    BaseClassVirtuality::None
                } else {
                    BaseClassVirtuality::Virtual
                },
            })
            .collect()
    }

    #[expect(clippy::too_many_lines, reason = "one arm for each kind of type")]
    #[expect(
        clippy::indexing_slicing,
        reason = "`validate_types` checks each kind's parts, and a stored discriminant, follow \
                  the last type's to the end of the tables they name"
    )]
    fn kind(self, image: ModuleImageId, record: &TypeRecord) -> Option<TypeKind> {
        let target = Self::reference(image, record.target);
        let required = || target;
        let parts = record.parts.range();
        let incomplete = has(record, type_flags::INCOMPLETE);
        Some(match record.kind {
            kinds::BASE => TypeKind::Base(self.base_type(record)),
            kinds::ENUMERATION => TypeKind::Enumeration {
                representation: self.base_type(record),
                underlying: target,
                enumerators: self.enumerators[parts]
                    .iter()
                    .map(|enumerator| Enumerator {
                        name: self.text(enumerator.name),
                        value: enumerator.value.get(),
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
                address_class: record.value.get(),
            },
            kinds::REFERENCE => TypeKind::Reference {
                kind: decoded(&REFERENCES, record.detail),
                target: required()?,
                address_class: record.value.get(),
            },
            kinds::ARRAY => TypeKind::Array {
                element: required()?,
                dimensions: self.dimensions[parts]
                    .iter()
                    .map(|dimension| ArrayDimension {
                        lower_bound: dimension.lower_bound.get(),
                        count: dimension.count.get(),
                    })
                    .collect(),
                ordering: decoded(&ORDERINGS, record.detail),
            },
            kinds::RUNTIME_ARRAY => TypeKind::RuntimeArray {
                element: required()?,
                dimensions: self.runtime_dimensions[parts]
                    .iter()
                    .map(|dimension| dimension.dimension())
                    .collect::<Option<_>>()?,
                ordering: decoded(&ORDERINGS, record.detail),
            },
            kinds::SLICE => TypeKind::Slice {
                element: required()?,
                words: slice_words_of(record.value.get()),
                text: has(record, type_flags::TEXT),
            },
            kinds::RECORD => TypeKind::Record {
                kind: decoded(&RECORDS, record.detail),
                members: self.members(image, record.parts.cast()),
                bases: self.bases(image, record),
                incomplete,
            },
            kinds::UNION => TypeKind::Union {
                members: self.members(image, record.parts.cast()),
                incomplete,
            },
            kinds::VARIANT => {
                let variants = record
                    .variants
                    .rows(self.variants)
                    .iter()
                    .map(|variant| Variant {
                        name: self.optional_text(variant.name),
                        selection: if variant.default == 0 {
                            VariantSelection::Selectors(
                                variant
                                    .selectors
                                    .rows(self.selectors)
                                    .iter()
                                    .map(|selector| {
                                        if selector.range == 0 {
                                            VariantSelector::Value(selector.low.get())
                                        } else {
                                            VariantSelector::Range {
                                                low: selector.low.get(),
                                                high: selector.high.get(),
                                            }
                                        }
                                    })
                                    .collect(),
                            )
                        } else {
                            VariantSelection::Default
                        },
                        members: self.members(image, variant.members),
                    })
                    .collect();
                let discriminant = if has(record, type_flags::STORED) {
                    VariantDiscriminant::Stored(
                        self.member(image, &self.members[record.discriminant.get() as usize]),
                    )
                } else if has(record, type_flags::TAG_TYPE) {
                    VariantDiscriminant::TagType(required()?)
                } else {
                    VariantDiscriminant::Absent
                };

                TypeKind::Variant {
                    storage: decoded(&STORAGE, record.detail),
                    common_members: self.members(image, record.parts.cast()),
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
                parameters: self.parameters[parts]
                    .iter()
                    .map(|parameter| TypeReference {
                        image,
                        id: TypeId::new(parameter.value.get()),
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

    fn identity(self, image: ModuleImageId, record: &IdentityRecord) -> TypeIdentity {
        let segments = |segments: Span<Item>| -> Arc<[Arc<str>]> {
            segments
                .rows(self.identity_strings)
                .iter()
                .map(|segment| self.text(segment.value))
                .collect()
        };

        TypeIdentity {
            language: language_of(record.language, record.other_language.get()),
            path: segments(record.path),
            inline_namespaces: segments(record.inline),
            base: self.text(record.base),
            arguments: record
                .arguments
                .rows(self.arguments)
                .iter()
                .map(|argument| match argument.kind {
                    TYPE_ARGUMENT => TypeArgument::Type(TypeReference {
                        image,
                        id: TypeId::new(argument.reference.get()),
                    }),
                    VALUE_ARGUMENT => TypeArgument::Value(argument.value.get()),
                    _ => TypeArgument::Unknown(self.text(argument.reference)),
                })
                .collect(),
            pack: (record.pack.get() != NONE).then(|| record.pack.get() as usize),
            origin: decoded(&ORIGINS, record.origin),
            go: (record.flags & identity_flags::GO != 0).then(|| GoTypeAttributes {
                kind: GoKind::from_abi(record.go_kind),
                runtime_type: (record.flags & identity_flags::RUNTIME_TYPE != 0)
                    .then(|| record.runtime_type.get()),
            }),
        }
    }
}

const fn has(record: &TypeRecord, flag: u16) -> bool {
    record.flags.get() & flag != 0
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
        let count = TypeView::new(&image).len();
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

pub(in crate::image) fn validate(image: &Image) -> Result<(), String> {
    validate_types(image)?;
    validate_lists(image)?;
    validate_indexes(image)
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

const fn follows<T>(cursor: &mut u32, list: Span<T>) -> bool {
    let fits = list.first() == *cursor;
    *cursor = cursor.saturating_add(list.count());
    fits
}

const fn valid_type(id: U32, types: usize) -> bool {
    (id.get() as usize) < types
}

const fn valid_optional_type(id: U32, types: usize) -> bool {
    id.get() == NONE || valid_type(id, types)
}

#[expect(clippy::too_many_lines, reason = "one rule for each kind of type")]
fn validate_types(image: &Image) -> Result<(), String> {
    use type_flags as f;
    let strings = image.strings();
    let types = image.table::<TypeRecord>();
    let members = image.table::<MemberRecord>();
    let variants = image.table::<VariantRecord>();
    let runtime_dimensions = image.table::<RuntimeDimensionRecord>();
    let count = types.len();
    let text = |id: U32| strings.contains(StrId(id.get()));
    let mut cursors = Cursors::default();

    for record in types {
        let flags = record.flags.get();
        let only = |allowed: u16| flags & !allowed == 0;
        let unused = |id: U32| id.get() == NONE;
        let none = |value: U64| value.get() == 0;
        let no_text = unused(record.text) && unused(record.base_name);
        let base_type = || {
            text(record.text)
                && text(record.base_name)
                && usize::from(record.detail) < ENCODINGS.len()
                && (flags & f::BIT_SIZED != 0 || none(record.bit_size))
        };

        let plain = no_text
            && none(record.value)
            && none(record.bit_size)
            && record.detail == 0
            && record.parts == Span::EMPTY;
        let no_bases = record.bases == Span::EMPTY;
        let no_variants = record.variants == Span::EMPTY && unused(record.discriminant);

        if !text(record.name) {
            return Err("a type is malformed".into());
        }

        let valid = match record.kind {
            kinds::MALFORMED => {
                plain
                    && flags == 0
                    && unused(record.target)
                    && unused(record.identity)
                    && none(record.byte_size)
                    && no_bases
                    && no_variants
            }
            kinds::BASE => {
                base_type()
                    && only(f::SIZED | f::BIT_SIZED)
                    && unused(record.target)
                    && record.parts == Span::EMPTY
                    && no_bases
                    && no_variants
            }
            kinds::ENUMERATION => {
                base_type()
                    && only(f::SIZED | f::BIT_SIZED | f::NAMED_CONSTANTS | f::SCOPED)
                    && valid_optional_type(record.target, count)
                    && follows(&mut cursors.enumerators, record.parts)
                    && no_bases
                    && no_variants
            }
            kinds::POINTER => {
                no_text
                    && record.detail == 0
                    && none(record.bit_size)
                    && record.parts == Span::EMPTY
                    && only(f::SIZED)
                    && valid_optional_type(record.target, count)
                    && no_bases
                    && no_variants
            }
            kinds::REFERENCE => {
                no_text
                    && usize::from(record.detail) < REFERENCES.len()
                    && none(record.bit_size)
                    && record.parts == Span::EMPTY
                    && only(f::SIZED)
                    && valid_type(record.target, count)
                    && no_bases
                    && no_variants
            }
            kinds::ARRAY => {
                no_text
                    && usize::from(record.detail) < ORDERINGS.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED)
                    && valid_type(record.target, count)
                    && follows(&mut cursors.dimensions, record.parts)
                    && no_bases
                    && no_variants
            }
            kinds::RUNTIME_ARRAY => {
                no_text
                    && usize::from(record.detail) < ORDERINGS.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED)
                    && valid_type(record.target, count)
                    && record.parts.within(runtime_dimensions.len())
                    && runtime_dimensions
                        .get(record.parts.range())
                        .is_some_and(|dimensions| {
                            dimensions
                                .iter()
                                .all(|dimension| dimension.dimension().is_some())
                        })
                    && follows(&mut cursors.runtime_dimensions, record.parts)
                    && no_bases
                    && no_variants
            }
            kinds::SLICE => {
                no_text
                    && valid_slice_words(record.value.get())
                    && none(record.bit_size)
                    && record.detail == 0
                    && record.parts == Span::EMPTY
                    && only(f::SIZED | f::TEXT)
                    && valid_type(record.target, count)
                    && no_bases
                    && no_variants
            }
            kinds::RECORD => {
                no_text
                    && usize::from(record.detail) < RECORDS.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED | f::INCOMPLETE)
                    && unused(record.target)
                    && follows(&mut cursors.members, record.parts)
                    && follows(&mut cursors.bases, record.bases)
                    && no_variants
            }
            kinds::UNION => {
                no_text
                    && record.detail == 0
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED | f::INCOMPLETE)
                    && unused(record.target)
                    && follows(&mut cursors.members, record.parts)
                    && no_bases
                    && no_variants
            }
            kinds::VARIANT => {
                let stored = flags & f::STORED != 0;
                let tag = flags & f::TAG_TYPE != 0;
                let ok = no_text
                    && usize::from(record.detail) < STORAGE.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED | f::INCOMPLETE | f::STORED | f::TAG_TYPE)
                    && !(stored && tag)
                    && if tag {
                        valid_type(record.target, count)
                    } else {
                        unused(record.target)
                    }
                    && follows(&mut cursors.members, record.parts)
                    && follows(&mut cursors.bases, record.bases)
                    && follows(&mut cursors.variants, record.variants);

                ok && record.variants.within(variants.len())
                    && record.variants.rows(variants).iter().all(|variant| {
                        (variant.name.get() == NONE || text(variant.name))
                            && variant.default <= 1
                            && (variant.default == 0 || variant.selectors.count() == 0)
                            && follows(&mut cursors.selectors, variant.selectors)
                            && follows(&mut cursors.members, variant.members)
                    })
                    && if stored {
                        follows(
                            &mut cursors.members,
                            Span::<MemberRecord>::new(record.discriminant.get(), 1),
                        )
                    } else {
                        unused(record.discriminant)
                    }
            }
            kinds::MODIFIED => {
                no_text
                    && usize::from(record.detail) < MODIFIERS.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && record.parts == Span::EMPTY
                    && only(f::SIZED)
                    && valid_type(record.target, count)
                    && no_bases
                    && no_variants
            }
            kinds::NAMED => {
                no_text
                    && usize::from(record.detail) < RELATIONSHIPS.len()
                    && none(record.value)
                    && none(record.bit_size)
                    && record.parts == Span::EMPTY
                    && only(f::SIZED)
                    && valid_optional_type(record.target, count)
                    && no_bases
                    && no_variants
            }
            kinds::UNSPECIFIED | kinds::FUNCTION => {
                plain && only(f::SIZED) && unused(record.target) && no_bases && no_variants
            }
            kinds::SIGNATURE => {
                no_text
                    && record.detail == 0
                    && none(record.value)
                    && none(record.bit_size)
                    && only(f::SIZED | f::VARIADIC | f::PROTOTYPED)
                    && valid_optional_type(record.target, count)
                    && follows(&mut cursors.parameters, record.parts)
                    && no_bases
                    && no_variants
            }
            kinds::OPAQUE => {
                text(record.text)
                    && unused(record.base_name)
                    && record.detail == 0
                    && none(record.value)
                    && none(record.bit_size)
                    && record.parts == Span::EMPTY
                    && only(f::SIZED)
                    && unused(record.target)
                    && no_bases
                    && no_variants
            }
            _ => false,
        };

        let sized = flags & f::SIZED != 0 || none(record.byte_size);

        let identity = unused(record.identity)
            || follows(
                &mut cursors.identities,
                Span::<IdentityRecord>::new(record.identity.get(), 1),
            );

        if !valid || !sized || !identity {
            return Err("a type is malformed".into());
        }
    }

    let lengths = [
        (cursors.members, members.len()),
        (cursors.bases, image.table::<BaseRecord>().len()),
        (cursors.variants, variants.len()),
        (cursors.selectors, image.table::<SelectorRecord>().len()),
        (cursors.enumerators, image.table::<EnumeratorRecord>().len()),
        (cursors.dimensions, image.table::<DimensionRecord>().len()),
        (cursors.runtime_dimensions, runtime_dimensions.len()),
        (
            cursors.parameters,
            image.shared::<Item>(TableKind::TypeParameters).len(),
        ),
        (cursors.identities, image.table::<IdentityRecord>().len()),
    ];

    if !lengths
        .iter()
        .all(|(cursor, length)| *cursor as usize == *length)
    {
        return Err("the type lists do not match their types".into());
    }

    Ok(())
}

const fn valid_integer(value: &IntegerRecord) -> bool {
    value.signed <= 1
}

const fn valid_layout(layout: u8, offset: U64, bit_size: U64) -> bool {
    match layout {
        BYTE_OFFSET => bit_size.get() == 0,
        BIT_RANGE => true,
        RUNTIME => offset.get() == 0 && bit_size.get() == 0,
        _ => false,
    }
}

fn validate_lists(image: &Image) -> Result<(), String> {
    let strings = image.strings();
    let text = |id: U32| strings.contains(StrId(id.get()));
    let types = image.table::<TypeRecord>().len();
    let files = image.table::<crate::image::lines::FileRecord>().len();

    if !image.table::<MemberRecord>().iter().all(|member| {
        (member.name.get() == NONE || text(member.name))
            && valid_type(member.ty, types)
            && valid_layout(member.layout, member.offset, member.bit_size)
            && usize::from(member.accessibility) < ACCESSIBILITY.len()
            && member.flags & !member_flags::ALL == 0
            && member.declaration.valid(files)
    }) || !image.table::<BaseRecord>().iter().all(|base| {
        valid_type(base.ty, types)
            && valid_layout(base.layout, base.offset, base.bit_size)
            && usize::from(base.accessibility) < ACCESSIBILITY.len()
            && base.virtual_base <= 1
    }) || !image.table::<SelectorRecord>().iter().all(|selector| {
        valid_integer(&selector.low)
            && valid_integer(&selector.high)
            && match selector.range {
                0 => selector.high == IntegerRecord::ZERO,
                1 => true,
                _ => false,
            }
    }) || !image
        .table::<EnumeratorRecord>()
        .iter()
        .all(|enumerator| text(enumerator.name) && valid_integer(&enumerator.value))
        || !image
            .shared::<Item>(TableKind::TypeParameters)
            .iter()
            .all(|parameter| valid_type(parameter.value, types))
    {
        return Err("a type's member, base, selector, enumerator or parameter is malformed".into());
    }

    let identity_strings = image.shared::<Item>(TableKind::IdentityStrings);
    let arguments = image.table::<ArgumentRecord>();
    let mut strings_cursor = 0;
    let mut arguments_cursor = 0;

    for identity in image.table::<IdentityRecord>() {
        let go = identity.flags & identity_flags::GO != 0;
        let runtime = identity.flags & identity_flags::RUNTIME_TYPE != 0;
        if !follows(&mut strings_cursor, identity.path)
            || !follows(&mut strings_cursor, identity.inline)
            || !follows(&mut arguments_cursor, identity.arguments)
            || !text(identity.base)
            || (identity.pack.get() != NONE && identity.pack.get() > identity.arguments.count())
            || usize::from(identity.origin) >= ORIGINS.len()
            || !valid_language(identity.language, identity.other_language.get())
            || identity.flags & !identity_flags::ALL != 0
            || (runtime && !go)
            || (!runtime && identity.runtime_type.get() != 0)
            || (!go && identity.go_kind != 0)
        {
            return Err("a type identity is malformed".into());
        }
    }

    if strings_cursor as usize != identity_strings.len()
        || arguments_cursor as usize != arguments.len()
        || !identity_strings.iter().all(|segment| text(segment.value))
        || !arguments.iter().all(|argument| {
            valid_integer(&argument.value)
                && match argument.kind {
                    TYPE_ARGUMENT => {
                        argument.value == IntegerRecord::ZERO
                            && valid_type(argument.reference, types)
                    }
                    VALUE_ARGUMENT => argument.reference.get() == NONE,
                    UNKNOWN_ARGUMENT => {
                        argument.value == IntegerRecord::ZERO && text(argument.reference)
                    }
                    _ => false,
                }
        })
    {
        return Err("a type identity's segments or arguments are malformed".into());
    }

    if !image
        .table::<GenericRecord>()
        .iter()
        .all(|generic| valid_type(generic.argument, types))
        || !image
            .table::<FunctionRecord>()
            .iter()
            .all(|function| valid_optional_type(function.coroutine, types))
    {
        return Err("a function names a type the image lacks".into());
    }

    Ok(())
}

fn distinct_entries(strings: Strings<'_>, entries: &[NameEntry]) -> bool {
    entries
        .chunk_by(|earlier, later| (earlier.hash, earlier.value) == (later.hash, later.value))
        .all(|run| {
            run.len() == 1 || {
                let mut texts = run
                    .iter()
                    .map(|entry| strings.bytes(StrId(entry.name.get())))
                    .collect::<Vec<_>>();
                texts.sort_unstable();
                texts
                    .windows(2)
                    .all(|pair| matches!(pair, [a, b] if a != b))
            }
        })
}

#[expect(clippy::too_many_lines, reason = "one check for each index")]
fn validate_indexes(image: &Image) -> Result<(), String> {
    let strings = image.strings();
    let types = image.table::<TypeRecord>();
    let identities = image.table::<IdentityRecord>();
    let enumerators = image.table::<EnumeratorRecord>();
    let resolved = |entry: &NameEntry| {
        types
            .get(entry.value.get() as usize)
            .is_some_and(|record| record.kind != kinds::MALFORMED && record.name == entry.name)
    };
    let names = image.shared::<NameEntry>(TableKind::TypeNames);

    if !index::valid_names(&strings, names, types.len())
        || names.len()
            != types
                .iter()
                .filter(|record| record.kind != kinds::MALFORMED)
                .count()
        || !names.iter().all(resolved)
    {
        return Err("the type name index disagrees with the types".into());
    }

    let base_names = image.shared::<NameEntry>(TableKind::TypeBaseNames);
    let mut expected = 0;
    let mut keys = Vec::with_capacity(types.len());

    for record in types {
        let key = if record.kind == kinds::MALFORMED || record.identity.get() == NONE {
            None
        } else {
            let identity = identities
                .get(record.identity.get() as usize)
                .ok_or("a type names no identity")?;
            let base = strings.get(StrId(identity.base.get()));
            let key = microscope_core::c_type_key_of_name(base).filter(|key| key != base);
            expected += 1 + usize::from(key.is_some());
            Some((base, key))
        };

        keys.push(key);
    }

    let names_its_type = |entry: &NameEntry| {
        let name = strings.get(StrId(entry.name.get()));
        keys.get(entry.value.get() as usize)
            .and_then(Option::as_ref)
            .is_some_and(|(base, key)| *base == name || key.as_deref() == Some(name))
    };

    if !index::valid_names(&strings, base_names, types.len())
        || base_names.len() != expected
        || !base_names.iter().all(names_its_type)
        || !distinct_entries(strings, base_names)
    {
        return Err("the type base index disagrees with the types".into());
    }

    let classes = image.shared::<Item>(TableKind::TypeClasses);
    let mut next_class = 0;

    if classes.len() != types.len()
        || !classes.iter().all(|class| {
            let class = class.value.get();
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

    let enumerator_names = image.shared::<NameEntry>(TableKind::EnumeratorNames);
    let mut expected = 0;
    let mut listed = vec![Vec::new(); types.len()];

    for (record, listed) in types.iter().zip(&mut listed) {
        if record.kind != kinds::ENUMERATION {
            continue;
        }

        let mut names = enumerators
            .get(record.parts.range())
            .ok_or("an enumeration's enumerators are missing")?
            .iter()
            .map(|enumerator| enumerator.name.get())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        expected += names.len();
        *listed = names;
    }

    if !index::valid_names(&strings, enumerator_names, types.len())
        || enumerator_names.len() != expected
        || !enumerator_names.iter().all(|entry| {
            listed
                .get(entry.value.get() as usize)
                .is_some_and(|names| names.binary_search(&entry.name.get()).is_ok())
        })
        || !distinct_entries(strings, enumerator_names)
    {
        return Err("the enumerator index disagrees with the types".into());
    }

    let runtime_types = image.table::<RuntimeTypeRecord>();
    let mut first = std::collections::BTreeMap::new();

    for (index, record) in types.iter().enumerate() {
        if record.kind == kinds::MALFORMED || record.identity.get() == NONE {
            continue;
        }

        let identity = identities
            .get(record.identity.get() as usize)
            .ok_or("a type names no identity")?;
        if identity.flags & identity_flags::RUNTIME_TYPE != 0 {
            first.entry(identity.runtime_type.get()).or_insert(index);
        }
    }

    if runtime_types.len() != first.len()
        || !runtime_types
            .iter()
            .zip(&first)
            .all(|(record, (offset, index))| {
                record.offset.get() == *offset && record.ty.get() as usize == *index
            })
    {
        return Err("the Go runtime type index disagrees with the types".into());
    }

    Ok(())
}
