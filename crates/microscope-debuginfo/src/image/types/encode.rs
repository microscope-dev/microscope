use rayon::slice::ParallelSliceMut as _;

use super::{
    ACCESSIBILITY, Arc, ArgumentEntry, BIT_RANGE, BYTE_OFFSET, BaseClass, BaseClassVirtuality,
    BaseEntry, BaseType, Builder, ColumnNumber, DimensionEntry, ENCODINGS, EnumerationOrigin,
    EnumeratorEntry, GoKind, IdentityEntry, MODIFIERS, MemberEntry, NONE, NameIndexEntry,
    ORDERINGS, ORIGINS, RECORDS, REFERENCES, RELATIONSHIPS, RUNTIME, RecordMember,
    RecordMemberLayout, RuntimeDimensionEntry, STORAGE, SelectorEntry, SliceWords, StringsBuilder,
    TYPE_ARGUMENT, TableKind, TypeArgument, TypeEntry, TypeIdentity, TypeKind, TypeNode,
    TypeReference, Types, TypesBlob, UNKNOWN_ARGUMENT, VALUE_ARGUMENT, VariantDiscriminant,
    VariantEntry, VariantSelection, VariantSelector, code, encode_integer, identity_flags, index,
    kinds, language_code, member_flags, split_u128, type_flags,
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

struct Encoder {
    types: Vec<TypeEntry>,
    members: Vec<MemberEntry>,
    bases: Vec<BaseEntry>,
    variants: Vec<VariantEntry>,
    selectors: Vec<SelectorEntry>,
    enumerators: Vec<EnumeratorEntry>,
    dimensions: Vec<DimensionEntry>,
    runtime_dimensions: Vec<RuntimeDimensionEntry>,
    parameters: Vec<u32>,
    identities: Vec<IdentityEntry>,
    identity_strings: Vec<u32>,
    arguments: Vec<ArgumentEntry>,
}

impl Encoder {
    fn with_capacity(nodes: usize) -> Self {
        Self {
            types: Vec::with_capacity(nodes),
            members: Vec::new(),
            bases: Vec::new(),
            variants: Vec::new(),
            selectors: Vec::new(),
            enumerators: Vec::new(),
            dimensions: Vec::new(),
            runtime_dimensions: Vec::new(),
            parameters: Vec::new(),
            identities: Vec::new(),
            identity_strings: Vec::new(),
            arguments: Vec::new(),
        }
    }

    fn text(strings: &mut StringsBuilder, text: &str) -> Result<u32, TooMany> {
        Ok(strings.push(text).ok_or(TooMany)?.0)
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

        let (decl_file, decl_line, decl_column) =
            member
                .declaration
                .as_ref()
                .map_or((NONE, 0, 0), |location| {
                    (
                        location.file.get(),
                        location.line.get(),
                        location.column.map_or(0, ColumnNumber::get),
                    )
                });

        self.members.push(MemberEntry {
            offset,
            bit_size,
            decl_line,
            decl_column,
            name: match &member.name {
                Some(name) => Self::text(strings, name)?,
                None => NONE,
            },
            ty: member.type_ref.id.get(),
            decl_file,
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
    ) -> Result<(u32, u32), TooMany> {
        let first = number(self.members.len())?;
        for member in members {
            self.member(strings, member)?;
        }

        Ok((first, number(members.len())?))
    }

    fn bases(&mut self, bases: &[BaseClass]) -> Result<(u32, u32), TooMany> {
        let first = number(self.bases.len())?;
        for base in bases {
            let (layout, offset, bit_size) = layout(base.layout);
            self.bases.push(BaseEntry {
                offset,
                bit_size,
                ty: base.type_ref.id.get(),
                layout,
                accessibility: code(&ACCESSIBILITY, &base.accessibility)?,
                virtual_base: base.virtuality == BaseClassVirtuality::Virtual,
            });
        }

        Ok((first, number(bases.len())?))
    }

    fn base_type(
        record: &mut TypeEntry,
        strings: &mut StringsBuilder,
        base: &BaseType,
    ) -> Result<(), TooMany> {
        record.text = Self::text(strings, &base.name)?;
        record.base_name = Self::text(strings, &base.base_name)?;
        record.detail = code(&ENCODINGS, &base.encoding)?;
        record.value = base.byte_size;
        if let Some(bits) = base.bit_size {
            record.bit_size = bits;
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
            |segments: &[Arc<str>], this: &mut Self| -> Result<(u32, u32), TooMany> {
                let first = number(this.identity_strings.len())?;
                for segment in segments {
                    this.identity_strings.push(Self::text(strings, segment)?);
                }

                Ok((first, number(segments.len())?))
            };
        let (path_first, path_count) = segments(&identity.path, self)?;
        let (inline_first, inline_count) = segments(&identity.inline_namespaces, self)?;
        let arguments_first = number(self.arguments.len())?;

        for argument in identity.arguments.iter() {
            self.arguments.push(match argument {
                TypeArgument::Type(ty) => ArgumentEntry {
                    value_lo: 0,
                    value_hi: 0,
                    reference: ty.id.get(),
                    value_signed: false,
                    kind: TYPE_ARGUMENT,
                },
                TypeArgument::Value(value) => {
                    let (value_lo, value_hi, value_signed) = encode_integer(*value);
                    ArgumentEntry {
                        value_lo,
                        value_hi,
                        reference: NONE,
                        value_signed,
                        kind: VALUE_ARGUMENT,
                    }
                }
                TypeArgument::Unknown(text) => ArgumentEntry {
                    value_lo: 0,
                    value_hi: 0,
                    reference: Self::text(strings, text)?,
                    value_signed: false,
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
        self.identities.push(IdentityEntry {
            runtime_type,
            path_first,
            path_count,
            inline_first,
            inline_count,
            base: Self::text(strings, &identity.base)?,
            arguments_first,
            arguments_count: number(identity.arguments.len())?,
            pack: match identity.pack {
                Some(pack) => number(pack)?,
                None => NONE,
            },
            other_language,
            language,
            origin: code(&ORIGINS, &identity.origin)?,
            go_kind,
            flags,
        });
        Ok(index)
    }

    #[expect(clippy::too_many_lines, reason = "one arm for each kind of type")]
    fn add(&mut self, strings: &mut StringsBuilder, node: &TypeNode) -> Result<(), TooMany> {
        let mut record = TypeEntry {
            byte_size: 0,
            value: 0,
            bit_size: 0,
            name: NONE,
            text: NONE,
            base_name: NONE,
            identity: NONE,
            target: NONE,
            parts_first: 0,
            parts_count: 0,
            bases_first: 0,
            bases_count: 0,
            variants_first: 0,
            variants_count: 0,
            discriminant: NONE,
            flags: 0,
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
            record.byte_size = size;
            record.set(type_flags::SIZED);
        }

        let flag = |record: &mut TypeEntry, set: bool, flag: u16| {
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
                record.parts_first = number(self.enumerators.len())?;
                record.parts_count = number(enumerators.len())?;
                for enumerator in enumerators.iter() {
                    let (value_lo, value_hi, signed) = encode_integer(enumerator.value);
                    self.enumerators.push(EnumeratorEntry {
                        value_lo,
                        value_hi,
                        name: Self::text(strings, &enumerator.name)?,
                        signed,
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
                record.value = *address_class;
            }

            TypeKind::Reference {
                kind,
                target,
                address_class,
            } => {
                record.kind = kinds::REFERENCE;
                record.detail = code(&REFERENCES, kind)?;
                record.target = reference(Some(*target));
                record.value = *address_class;
            }

            TypeKind::Array {
                element,
                dimensions,
                ordering,
            } => {
                record.kind = kinds::ARRAY;
                record.detail = code(&ORDERINGS, ordering)?;
                record.target = reference(Some(*element));
                record.parts_first = number(self.dimensions.len())?;
                record.parts_count = number(dimensions.len())?;
                self.dimensions.extend(dimensions.iter().map(|dimension| {
                    let (lower_lo, lower_hi) = split_u128(dimension.lower_bound.cast_unsigned());
                    DimensionEntry {
                        lower_lo,
                        lower_hi,
                        count: dimension.count,
                    }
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
                record.parts_first = number(self.runtime_dimensions.len())?;
                record.parts_count = number(dimensions.len())?;
                self.runtime_dimensions
                    .extend(dimensions.iter().map(RuntimeDimensionEntry::of));
            }

            TypeKind::Slice {
                element,
                words,
                text,
            } => {
                record.kind = kinds::SLICE;
                record.target = reference(Some(*element));
                record.value = slice_words(*words);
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
                (record.parts_first, record.parts_count) = self.members(strings, members)?;
                (record.bases_first, record.bases_count) = self.bases(bases)?;
                flag(&mut record, *incomplete, type_flags::INCOMPLETE);
            }

            TypeKind::Union {
                members,
                incomplete,
            } => {
                record.kind = kinds::UNION;
                (record.parts_first, record.parts_count) = self.members(strings, members)?;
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
                (record.parts_first, record.parts_count) = self.members(strings, common_members)?;
                (record.bases_first, record.bases_count) = self.bases(bases)?;
                record.variants_first = number(self.variants.len())?;
                record.variants_count = number(variants.len())?;
                for variant in variants.iter() {
                    let selectors_first = number(self.selectors.len())?;
                    let (default, selectors_count) = match &variant.selection {
                        VariantSelection::Default => (true, 0),
                        VariantSelection::Selectors(selectors) => {
                            for selector in selectors.iter() {
                                self.selectors.push(match selector {
                                    VariantSelector::Value(value) => {
                                        let (low_lo, low_hi, low_signed) = encode_integer(*value);
                                        SelectorEntry {
                                            low_lo,
                                            low_hi,
                                            high_lo: 0,
                                            high_hi: 0,
                                            low_signed,
                                            high_signed: false,
                                            range: false,
                                        }
                                    }
                                    VariantSelector::Range { low, high } => {
                                        let (low_lo, low_hi, low_signed) = encode_integer(*low);
                                        let (high_lo, high_hi, high_signed) = encode_integer(*high);
                                        SelectorEntry {
                                            low_lo,
                                            low_hi,
                                            high_lo,
                                            high_hi,
                                            low_signed,
                                            high_signed,
                                            range: true,
                                        }
                                    }
                                });
                            }

                            (false, number(selectors.len())?)
                        }
                    };

                    let (members_first, members_count) = self.members(strings, &variant.members)?;
                    self.variants.push(VariantEntry {
                        name: match &variant.name {
                            Some(name) => Self::text(strings, name)?,
                            None => NONE,
                        },
                        selectors_first,
                        selectors_count,
                        members_first,
                        members_count,
                        default,
                    });
                }

                match discriminant.as_ref() {
                    VariantDiscriminant::Stored(member) => {
                        record.discriminant = number(self.members.len())?;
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
                record.parts_first = number(self.parameters.len())?;
                record.parts_count = number(parameters.len())?;
                self.parameters
                    .extend(parameters.iter().map(|parameter| parameter.id.get()));
                flag(&mut record, *variadic, type_flags::VARIADIC);
                flag(&mut record, *prototyped, type_flags::PROTOTYPED);
            }
            TypeKind::Opaque { description } => {
                record.kind = kinds::OPAQUE;
                record.text = Self::text(strings, description)?;
            }
        }

        if let Some(identity) = &info.identity {
            record.identity = self.identity(strings, identity)?;
        }

        self.types.push(record);
        Ok(())
    }
}

const fn reference(reference: Option<TypeReference>) -> u32 {
    match reference {
        Some(reference) => reference.id.get(),
        None => NONE,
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

fn name_entry(text: &str, name: u32, value: u32) -> NameIndexEntry {
    NameIndexEntry {
        hash: index::hash(text.as_bytes()),
        name,
        value,
    }
}

fn sort_names(mut entries: Vec<NameIndexEntry>) -> Vec<NameIndexEntry> {
    let key = |entry: &NameIndexEntry| (entry.hash, entry.value, entry.name);
    entries.par_sort_unstable_by_key(key);
    entries.dedup_by_key(|entry| key(entry));
    entries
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
    if types.nodes.is_empty() {
        return Ok(());
    }

    let mut encoder = Encoder::with_capacity(types.nodes.len());
    for node in types.nodes {
        encoder.add(strings, node)?;
    }

    let mut names = Vec::with_capacity(types.nodes.len());
    let mut bases = Vec::with_capacity(encoder.identities.len());
    let mut enumerators = Vec::with_capacity(encoder.enumerators.len());
    let mut runtime_types = Vec::<(u64, u32)>::new();
    let mut seen_enumerators = foldhash::HashSet::default();

    for ((index, node), record) in types.nodes.iter().enumerate().zip(&encoder.types) {
        let TypeNode::Resolved(info) = node else {
            continue;
        };

        let id = number(index)?;
        names.push(name_entry(&info.name, record.name, id));
        if let Some(identity) = &info.identity
            && let Some(encoded) = encoder.identities.get(record.identity as usize)
        {
            bases.push(name_entry(&identity.base, encoded.base, id));
            if let Some(key) = microscope_core::c_type_key_of_name(&identity.base)
                && key != identity.base.as_ref()
            {
                let key_id = Encoder::text(strings, &key)?;
                bases.push(name_entry(&key, key_id, id));
            }

            if let Some(offset) = identity.go.and_then(|go| go.runtime_type) {
                runtime_types.push((offset, id));
            }
        }

        if let TypeKind::Enumeration {
            enumerators: listed,
            ..
        } = &info.kind
        {
            let first = record.parts_first as usize;
            seen_enumerators.clear();
            let rows = encoder.enumerators.get(first..).unwrap_or_default();
            for (enumerator, encoded) in listed.iter().zip(rows) {
                if seen_enumerators.insert(&enumerator.name) {
                    enumerators.push(name_entry(&enumerator.name, encoded.name, id));
                }
            }
        }
    }

    runtime_types.sort_by_key(|&(offset, _)| offset);
    runtime_types.dedup_by_key(|(offset, _)| *offset);

    let blob = TypesBlob {
        types: encoder.types,
        members: encoder.members,
        bases: encoder.bases,
        variants: encoder.variants,
        selectors: encoder.selectors,
        enumerators: encoder.enumerators,
        dimensions: encoder.dimensions,
        runtime_dimensions: encoder.runtime_dimensions,
        parameters: encoder.parameters,
        identities: encoder.identities,
        identity_strings: encoder.identity_strings,
        arguments: encoder.arguments,
        names: sort_names(names),
        base_names: sort_names(bases),
        classes: types.classes.to_vec(),
        enumerator_names: sort_names(enumerators),
        runtime_types,
    };
    let capacity = blob.estimated_bytes();
    builder
        .rkyv_with_capacity(TableKind::Types, &blob, capacity)
        .map_err(|_| TooMany)?;
    Ok(())
}
