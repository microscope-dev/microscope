use super::{
    ACCESSIBILITY, Arc, ArgumentRecord, BIT_RANGE, BYTE_OFFSET, BaseClass, BaseClassVirtuality,
    BaseRecord, BaseType, Builder, DimensionRecord, ENCODINGS, EnumerationOrigin, EnumeratorRecord,
    GoKind, IdentityRecord, IntegerRecord, Item, LocationRecord, MODIFIERS, MemberRecord, NONE,
    ORDERINGS, ORIGINS, RECORDS, REFERENCES, RELATIONSHIPS, RUNTIME, RecordMember,
    RecordMemberLayout, RuntimeDimensionRecord, RuntimeTypeRecord, STORAGE, SelectorRecord,
    SliceWords, Span, StrId, StringsBuilder, TYPE_ARGUMENT, TableKind, TypeArgument, TypeIdentity,
    TypeKind, TypeNode, TypeRecord, TypeReference, Types, U32, UNKNOWN_ARGUMENT, VALUE_ARGUMENT,
    VariantDiscriminant, VariantRecord, VariantSelection, VariantSelector, code, identity_flags,
    index, kinds, language_code, member_flags, type_flags,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the types do not fit an image")]
pub struct TooMany;

fn number(count: usize) -> Result<u32, TooMany> {
    u32::try_from(count)
        .ok()
        .filter(|count| *count < NONE)
        .ok_or(TooMany)
}

#[derive(Default)]
struct Encoder {
    types: Vec<TypeRecord>,
    members: Vec<MemberRecord>,
    bases: Vec<BaseRecord>,
    variants: Vec<VariantRecord>,
    selectors: Vec<SelectorRecord>,
    enumerators: Vec<EnumeratorRecord>,
    dimensions: Vec<DimensionRecord>,
    runtime_dimensions: Vec<RuntimeDimensionRecord>,
    parameters: Vec<Item>,
    identities: Vec<IdentityRecord>,
    identity_strings: Vec<Item>,
    arguments: Vec<ArgumentRecord>,
}

fn reference(reference: Option<TypeReference>) -> U32 {
    reference
        .map_or(NONE, |reference| reference.id.get())
        .into()
}

impl Encoder {
    fn text(strings: &mut StringsBuilder, text: &str) -> Result<U32, TooMany> {
        Ok(strings.push(text).ok_or(TooMany)?.0.into())
    }

    fn member(
        &mut self,
        strings: &mut StringsBuilder,
        member: &RecordMember,
    ) -> Result<(), TooMany> {
        let (layout, offset, bit_size) = layout(member.layout);
        let mut flags = 0;

        if member.artificial {
            flags |= member_flags::ARTIFICIAL;
        }

        if member.embedded {
            flags |= member_flags::EMBEDDED;
        }

        self.members.push(MemberRecord {
            name: match &member.name {
                Some(name) => Self::text(strings, name)?,
                None => NONE.into(),
            },
            ty: member.type_ref.id.get().into(),
            offset: offset.into(),
            bit_size: bit_size.into(),
            declaration: LocationRecord::of(member.declaration.as_ref()),
            layout,
            accessibility: code(&ACCESSIBILITY, &member.accessibility)?,
            flags,
        });
        Ok(())
    }

    fn members(
        &mut self,
        strings: &mut StringsBuilder,
        members: &[RecordMember],
    ) -> Result<Span<MemberRecord>, TooMany> {
        let first = number(self.members.len())?;
        for member in members {
            self.member(strings, member)?;
        }

        Ok(Span::new(first, number(members.len())?))
    }

    fn bases(&mut self, bases: &[BaseClass]) -> Result<Span<BaseRecord>, TooMany> {
        let first = number(self.bases.len())?;
        for base in bases {
            let (layout, offset, bit_size) = layout(base.layout);
            self.bases.push(BaseRecord {
                ty: base.type_ref.id.get().into(),
                offset: offset.into(),
                bit_size: bit_size.into(),
                layout,
                accessibility: code(&ACCESSIBILITY, &base.accessibility)?,
                virtual_base: u8::from(base.virtuality == BaseClassVirtuality::Virtual),
            });
        }

        Ok(Span::new(first, number(bases.len())?))
    }

    fn base_type(
        record: &mut TypeRecord,
        strings: &mut StringsBuilder,
        base: &BaseType,
    ) -> Result<(), TooMany> {
        record.text = Self::text(strings, &base.name)?;
        record.base_name = Self::text(strings, &base.base_name)?;
        record.detail = code(&ENCODINGS, &base.encoding)?;
        record.value = base.byte_size.into();
        if let Some(bits) = base.bit_size {
            record.bit_size = bits.into();
            record.set(type_flags::BIT_SIZED);
        }

        Ok(())
    }

    fn identity(
        &mut self,
        strings: &mut StringsBuilder,
        identity: &TypeIdentity,
    ) -> Result<u32, TooMany> {
        let mut segments =
            |segments: &[Arc<str>], this: &mut Self| -> Result<Span<Item>, TooMany> {
                let first = number(this.identity_strings.len())?;
                for segment in segments {
                    this.identity_strings.push(Item {
                        value: Self::text(strings, segment)?,
                    });
                }

                Ok(Span::new(first, number(segments.len())?))
            };
        let path = segments(&identity.path, self)?;
        let inline = segments(&identity.inline_namespaces, self)?;
        let arguments = number(self.arguments.len())?;

        for argument in identity.arguments.iter() {
            self.arguments.push(match argument {
                TypeArgument::Type(ty) => ArgumentRecord {
                    value: IntegerRecord::ZERO,
                    reference: ty.id.get().into(),
                    kind: TYPE_ARGUMENT,
                },
                TypeArgument::Value(value) => ArgumentRecord {
                    value: IntegerRecord::of(*value),
                    reference: NONE.into(),
                    kind: VALUE_ARGUMENT,
                },
                TypeArgument::Unknown(text) => ArgumentRecord {
                    value: IntegerRecord::ZERO,
                    reference: Self::text(strings, text)?,
                    kind: UNKNOWN_ARGUMENT,
                },
            });
        }

        let (language, other_language) = language_code(identity.language).ok_or(TooMany)?;
        let mut flags = 0;
        let (go_kind, runtime_type) = match identity.go {
            Some(go) => {
                flags |= identity_flags::GO;
                if go.runtime_type.is_some() {
                    flags |= identity_flags::RUNTIME_TYPE;
                }

                (go_kind_code(go.kind)?, go.runtime_type.unwrap_or(0))
            }
            None => (0, 0),
        };

        let index = number(self.identities.len())?;
        self.identities.push(IdentityRecord {
            path,
            inline,
            base: Self::text(strings, &identity.base)?,
            arguments: Span::new(arguments, number(identity.arguments.len())?),
            pack: match identity.pack {
                Some(pack) => number(pack)?,
                None => NONE,
            }
            .into(),
            runtime_type: runtime_type.into(),
            other_language: other_language.into(),
            language,
            origin: code(&ORIGINS, &identity.origin)?,
            go_kind,
            flags,
        });
        Ok(index)
    }

    #[expect(clippy::too_many_lines, reason = "one arm for each kind of type")]
    fn add(&mut self, strings: &mut StringsBuilder, node: &TypeNode) -> Result<(), TooMany> {
        let mut record = TypeRecord {
            name: NONE.into(),
            text: NONE.into(),
            base_name: NONE.into(),
            identity: NONE.into(),
            target: NONE.into(),
            parts: Span::new(0, 0),
            bases: Span::new(0, 0),
            variants: Span::new(0, 0),
            discriminant: NONE.into(),
            byte_size: 0.into(),
            value: 0.into(),
            bit_size: 0.into(),
            flags: 0.into(),
            kind: kinds::MALFORMED,
            detail: 0,
        };

        let info = match node {
            TypeNode::Malformed { description, .. } => {
                record.name = Self::text(strings, description)?;
                self.types.push(record);
                return Ok(());
            }
            TypeNode::Resolved(info) => info,
        };

        record.name = Self::text(strings, &info.name)?;
        if let Some(size) = info.byte_size {
            record.byte_size = size.into();
            record.set(type_flags::SIZED);
        }

        let flag = |record: &mut TypeRecord, set: bool, flag: u16| {
            if set {
                record.set(flag);
            }
        };

        match &info.kind {
            TypeKind::Base(base) => {
                record.kind = kinds::BASE;
                Self::base_type(&mut record, strings, base)?;
            }

            TypeKind::Enumeration {
                representation,
                underlying,
                enumerators,
                origin,
                scoped,
            } => {
                record.kind = kinds::ENUMERATION;
                Self::base_type(&mut record, strings, representation)?;
                record.target = reference(*underlying);
                record.parts =
                    Span::new(number(self.enumerators.len())?, number(enumerators.len())?);
                for enumerator in enumerators.iter() {
                    self.enumerators.push(EnumeratorRecord {
                        name: Self::text(strings, &enumerator.name)?,
                        value: IntegerRecord::of(enumerator.value),
                    });
                }

                flag(
                    &mut record,
                    *origin == EnumerationOrigin::NamedConstants,
                    type_flags::NAMED_CONSTANTS,
                );
                flag(&mut record, *scoped, type_flags::SCOPED);
            }

            TypeKind::Pointer {
                target,
                address_class,
            } => {
                record.kind = kinds::POINTER;
                record.target = reference(*target);
                record.value = (*address_class).into();
            }

            TypeKind::Reference {
                kind,
                target,
                address_class,
            } => {
                record.kind = kinds::REFERENCE;
                record.detail = code(&REFERENCES, kind)?;
                record.target = reference(Some(*target));
                record.value = (*address_class).into();
            }

            TypeKind::Array {
                element,
                dimensions,
                ordering,
            } => {
                record.kind = kinds::ARRAY;
                record.detail = code(&ORDERINGS, ordering)?;
                record.target = reference(Some(*element));
                record.parts = Span::new(number(self.dimensions.len())?, number(dimensions.len())?);
                self.dimensions
                    .extend(dimensions.iter().map(|dimension| DimensionRecord {
                        lower_bound: dimension.lower_bound.into(),
                        count: dimension.count.into(),
                    }));
            }

            TypeKind::RuntimeArray {
                element,
                dimensions,
                ordering,
            } => {
                record.kind = kinds::RUNTIME_ARRAY;
                record.detail = code(&ORDERINGS, ordering)?;
                record.target = reference(Some(*element));
                record.parts = Span::new(
                    number(self.runtime_dimensions.len())?,
                    number(dimensions.len())?,
                );
                self.runtime_dimensions
                    .extend(dimensions.iter().map(RuntimeDimensionRecord::of));
            }

            TypeKind::Slice {
                element,
                words,
                text,
            } => {
                record.kind = kinds::SLICE;
                record.target = reference(Some(*element));
                record.value = slice_words(*words).into();
                flag(&mut record, *text, type_flags::TEXT);
            }

            TypeKind::Record {
                kind,
                members,
                bases,
                incomplete,
            } => {
                record.kind = kinds::RECORD;
                record.detail = code(&RECORDS, kind)?;
                record.parts = self.members(strings, members)?.cast();
                record.bases = self.bases(bases)?;
                flag(&mut record, *incomplete, type_flags::INCOMPLETE);
            }

            TypeKind::Union {
                members,
                incomplete,
            } => {
                record.kind = kinds::UNION;
                record.parts = self.members(strings, members)?.cast();
                flag(&mut record, *incomplete, type_flags::INCOMPLETE);
            }

            TypeKind::Variant {
                storage,
                common_members,
                bases,
                discriminant,
                variants,
                incomplete,
            } => {
                record.kind = kinds::VARIANT;
                record.detail = code(&STORAGE, storage)?;
                record.parts = self.members(strings, common_members)?.cast();
                record.bases = self.bases(bases)?;
                record.variants = Span::new(number(self.variants.len())?, number(variants.len())?);
                for variant in variants.iter() {
                    let selectors = number(self.selectors.len())?;
                    let (default, selector_count) = match &variant.selection {
                        VariantSelection::Default => (1, 0),
                        VariantSelection::Selectors(selectors) => {
                            for selector in selectors.iter() {
                                self.selectors.push(match selector {
                                    VariantSelector::Value(value) => SelectorRecord {
                                        low: IntegerRecord::of(*value),
                                        high: IntegerRecord::ZERO,
                                        range: 0,
                                    },
                                    VariantSelector::Range { low, high } => SelectorRecord {
                                        low: IntegerRecord::of(*low),
                                        high: IntegerRecord::of(*high),
                                        range: 1,
                                    },
                                });
                            }

                            (0, number(selectors.len())?)
                        }
                    };

                    let members = self.members(strings, &variant.members)?;
                    self.variants.push(VariantRecord {
                        name: match &variant.name {
                            Some(name) => Self::text(strings, name)?,
                            None => NONE.into(),
                        },
                        selectors: Span::new(selectors, selector_count),
                        members,
                        default,
                    });
                }

                match discriminant.as_ref() {
                    VariantDiscriminant::Stored(member) => {
                        record.discriminant = number(self.members.len())?.into();
                        self.member(strings, member)?;
                        record.set(type_flags::STORED);
                    }
                    VariantDiscriminant::TagType(tag) => {
                        record.target = reference(Some(*tag));
                        record.set(type_flags::TAG_TYPE);
                    }
                    VariantDiscriminant::Absent => {}
                }

                flag(&mut record, *incomplete, type_flags::INCOMPLETE);
            }
            TypeKind::Modified { modifier, target } => {
                record.kind = kinds::MODIFIED;
                record.detail = code(&MODIFIERS, modifier)?;
                record.target = reference(Some(*target));
            }

            TypeKind::Named {
                target,
                relationship,
            } => {
                record.kind = kinds::NAMED;
                record.detail = code(&RELATIONSHIPS, relationship)?;
                record.target = reference(*target);
            }
            TypeKind::Unspecified => record.kind = kinds::UNSPECIFIED,
            TypeKind::Function => record.kind = kinds::FUNCTION,
            TypeKind::Signature {
                returns,
                parameters,
                variadic,
                prototyped,
            } => {
                record.kind = kinds::SIGNATURE;
                record.target = reference(*returns);
                record.parts = Span::new(number(self.parameters.len())?, number(parameters.len())?);
                self.parameters
                    .extend(parameters.iter().map(|parameter| Item {
                        value: parameter.id.get().into(),
                    }));
                flag(&mut record, *variadic, type_flags::VARIADIC);
                flag(&mut record, *prototyped, type_flags::PROTOTYPED);
            }
            TypeKind::Opaque { description } => {
                record.kind = kinds::OPAQUE;
                record.text = Self::text(strings, description)?;
            }
        }

        if let Some(identity) = &info.identity {
            record.identity = self.identity(strings, identity)?.into();
        }

        self.types.push(record);
        Ok(())
    }
}

fn slice_words(words: SliceWords) -> u64 {
    u64::from(words.data)
        | u64::from(words.length) << 8
        | u64::from(words.capacity.unwrap_or(NO_SLICE_WORD)) << 16
}

pub(super) fn slice_words_of(value: u64) -> SliceWords {
    let [data, length, capacity, ..] = value.to_le_bytes();
    SliceWords {
        data,
        length,
        capacity: Some(capacity).filter(|word| *word != NO_SLICE_WORD),
    }
}

pub(super) fn valid_slice_words(value: u64) -> bool {
    value >> 24 == 0 && slice_words(slice_words_of(value)) == value
}

const NO_SLICE_WORD: u8 = 0xff;

const fn layout(layout: RecordMemberLayout) -> (u8, u64, u64) {
    match layout {
        RecordMemberLayout::ByteOffset(offset) => (BYTE_OFFSET, offset, 0),
        RecordMemberLayout::BitRange {
            bit_offset,
            bit_size,
        } => (BIT_RANGE, bit_offset, bit_size),
        RecordMemberLayout::Runtime => (RUNTIME, 0, 0),
    }
}

fn go_kind_code(kind: GoKind) -> Result<u8, TooMany> {
    let code = match kind {
        GoKind::Other(code) => code,
        kind => (1..=26)
            .find(|code| GoKind::from_abi(*code) == kind)
            .ok_or(TooMany)?,
    };

    (GoKind::from_abi(code) == kind)
        .then_some(code)
        .ok_or(TooMany)
}

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    types: &Types<'_>,
) -> Result<(), TooMany> {
    assert_eq!(
        types.nodes.len(),
        types.classes.len(),
        "one class for each type"
    );
    let mut encoder = Encoder::default();
    for node in types.nodes {
        encoder.add(strings, node)?;
    }

    let mut names = Vec::new();
    let mut bases = Vec::new();
    let mut enumerators = Vec::new();
    let mut runtime_types = Vec::<RuntimeTypeRecord>::new();
    let mut base_keys = Vec::new();

    for ((index, node), record) in types.nodes.iter().enumerate().zip(&encoder.types) {
        let TypeNode::Resolved(info) = node else {
            continue;
        };

        let id = number(index)?;
        names.push((&*info.name, StrId(record.name.get()), id));
        if let Some(identity) = &info.identity
            && let Some(encoded) = encoder.identities.get(record.identity.get() as usize)
        {
            bases.push((&*identity.base, StrId(encoded.base.get()), id));
            if let Some(key) = microscope_core::c_type_key_of_name(&identity.base)
                && key != identity.base.as_ref()
            {
                base_keys.push((key, id));
            }

            if let Some(offset) = identity.go.and_then(|go| go.runtime_type) {
                runtime_types.push(RuntimeTypeRecord {
                    offset: offset.into(),
                    ty: id.into(),
                });
            }
        }

        if let TypeKind::Enumeration {
            enumerators: listed,
            ..
        } = &info.kind
        {
            let first = record.parts.first() as usize;
            let mut seen = foldhash::HashSet::default();
            let rows = encoder.enumerators.get(first..).unwrap_or_default();
            for (enumerator, encoded) in listed.iter().zip(rows) {
                if seen.insert(&enumerator.name) {
                    enumerators.push((&*enumerator.name, StrId(encoded.name.get()), id));
                }
            }
        }
    }

    let base_keys = base_keys
        .iter()
        .map(|(key, id)| Ok((key.as_str(), StrId(Encoder::text(strings, key)?.get()), *id)))
        .collect::<Result<Vec<_>, TooMany>>()?;
    bases.extend(base_keys);

    runtime_types.sort_by_key(|record| record.offset.get());
    runtime_types.dedup_by_key(|record| record.offset.get());

    let classes = types
        .classes
        .iter()
        .map(|class| Item {
            value: (*class).into(),
        })
        .collect::<Vec<_>>();

    builder
        .owned_table(encoder.types)
        .owned_table(encoder.members)
        .owned_table(encoder.bases)
        .owned_table(encoder.variants)
        .owned_table(encoder.selectors)
        .owned_table(encoder.enumerators)
        .owned_table(encoder.dimensions)
        .owned_table(encoder.runtime_dimensions)
        .owned_shared(TableKind::TypeParameters, encoder.parameters)
        .owned_table(encoder.identities)
        .owned_shared(TableKind::IdentityStrings, encoder.identity_strings)
        .owned_table(encoder.arguments)
        .owned_shared(TableKind::TypeNames, index::names(names))
        .owned_shared(TableKind::TypeBaseNames, index::names(bases))
        .owned_shared(TableKind::TypeClasses, classes)
        .owned_shared(TableKind::EnumeratorNames, index::names(enumerators))
        .owned_table(runtime_types);
    Ok(())
}
