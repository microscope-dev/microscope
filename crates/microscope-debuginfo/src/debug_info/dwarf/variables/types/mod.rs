//! DWARF DIE-to-`TypeInfo` arena builder for C/C++, Rust, Go, and Zig type graphs.
//!
//! Resolves cross-unit forward declarations, type signatures, and dynamic
//! aggregate layouts while enforcing the load budget.

use crate::debug_info::dwarf::DwarfSet;
use crate::image::lines::Files;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};
use rayon::prelude::*;

use crate::debug_info::dwarf::{
    DieKey, DieMap, DieWalk, Reader, TypeSignatures, Units, die_reference_with_signatures,
    unit_dwarf,
};

use crate::image::type_facts::BoundPart;
use crate::model::{ArrayDimension, ArrayOrdering};
use microscope_core::{
    Accessibility, ArrayBound, ArrayExtent, BaseClass, BaseClassVirtuality, BaseType,
    BaseTypeEncoding, ByteOrder, EnumerationOrigin, Enumerator, GoKind, IntegerValue,
    ModuleImageId, NamedTypeRelationship, RecordKind, RecordMember, RecordMemberLayout,
    ReferenceKind, RuntimeDimension, SliceWords, SourceLanguage, SourceLocation, TypeId, TypeInfo,
    TypeKind, TypeModifier, TypeReference, Variant, VariantDiscriminant, VariantSelection,
    VariantSelector, VariantStorageKind,
};

use super::codec::{complex_part, enumeration_constant};
use super::die::{
    ByteSize, DW_AT_ZIG_PARENT, DeclaredSource, Seen, UnsignedConstant, array_bound,
    base_type_encoding, byte_size_attribute, constant_member_offset, copy_name, declared_source,
    index_type_is_signed, origin_chain, strict_flag, string_with_origins, type_with_origins,
    unsigned_constant, zig_qualified_name,
};

use super::identity::{
    GoParts, IdentityParts, ScopePath, ScopeSegment, go_embedded, inline_namespace_path,
    module_segments, produced_language, scope_segment, source_language,
};

use super::layered::{Layered, Marks, Rows};
use super::location::copy_expression;
use super::variant::{
    VariantMetadataBudget, VariantMetadataError, copy_variant_selection,
    validate_variant_selections,
};

use super::{MAX_BUILT_TYPES, MAX_RECORD_CHILDREN, MAX_TYPE_RESOLUTION_DEPTH};
use crate::image::locations::ExpressionId;

pub(super) use crate::image::variables::TypeResolution;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum TypeEntry {
    Building,
    Resolved(TypeInfo),
    Malformed(Arc<str>),
}

pub(super) struct TypeArenaBuilder<'a, 'data> {
    pub(super) dwarf: &'a DwarfSet<'data>,
    pub(super) units: &'a Units<'data>,
    pub(super) type_signatures: &'a TypeSignatures,
    pub(super) image: ModuleImageId,
    pub(super) by_die: Layered<DieMap<TypeId>>,

    pub(super) context: Arc<TypeContext>,
    pub(super) entries: Rows<TypeEntry>,
    pub(super) explicit_names: Marks,

    pub(super) pending_arguments: Vec<super::identity::PendingArguments>,
    pub(super) resolution_depth: usize,
    pub(super) byte_order: ByteOrder,
    pub(super) limit_type: Option<TypeId>,

    pub(super) void_type: Option<TypeId>,

    pub(super) character_type: Option<TypeId>,
    pub(super) dynamic_record_layouts: HashMap<DynamicAggregateLayoutKey, ExpressionId>,

    pub(super) pool: &'a std::sync::Mutex<super::location::LocationsBuilder>,

    pub(super) die_buffers: &'a DieBuffers<'data>,
    pub(super) record_member_declarations: Vec<AggregateMemberDeclaration>,

    pub(super) budget: crate::debug_info::dwarf::budget::Meter,

    pub(super) identity_parts: Rows<Option<IdentityParts>>,

    pub(super) go_identity_parts: Layered<HashMap<TypeId, GoParts>>,

    pub(super) complex_parts: HashMap<(Arc<str>, u64), TypeId>,

    pub(super) go_dict_indices: Layered<HashMap<TypeId, u64>>,

    pub(super) passed_by_value: Layered<HashMap<TypeId, bool>>,

    pub(super) trail: Option<super::merge::Trail>,
}

#[derive(Clone)]
pub(super) struct TypeContext {
    pub(super) type_definitions: DieMap<DieKey>,
    pub(super) ambiguous_type_declarations: DieMap<()>,

    pub(super) die_offsets: Vec<Bits>,
    pub(super) unit_languages: Vec<Option<gimli::DwLang>>,

    pub(super) produced_languages: Vec<Option<SourceLanguage>>,

    pub(super) type_scopes: DieMap<ScopePath>,

    pub(super) definition_declarations: DieMap<DieKey>,
}

#[derive(Clone, Default)]
pub(super) struct Bits {
    words: Vec<u64>,
}

impl Bits {
    fn with_length(length: usize) -> Self {
        Self {
            words: vec![0; length.div_ceil(64)],
        }
    }

    pub(super) fn insert(&mut self, value: usize) {
        let word = value / 64;

        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }

        #[expect(
            clippy::indexing_slicing,
            reason = "the words were just grown to hold `word`"
        )]
        let bits = &mut self.words[word];
        *bits |= 1 << (value % 64);
    }

    pub(super) fn contains(&self, value: usize) -> bool {
        self.words
            .get(value / 64)
            .is_some_and(|word| word & (1 << (value % 64)) != 0)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.words.iter().all(|word| *word == 0)
    }

    pub(super) fn union(&mut self, other: &Self) {
        if other.words.len() > self.words.len() {
            self.words.resize(other.words.len(), 0);
        }

        for (word, other) in self.words.iter_mut().zip(&other.words) {
            *word |= other;
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(index, word)| {
            let mut word = *word;
            std::iter::from_fn(move || {
                (word != 0).then(|| {
                    let bit = word.trailing_zeros() as usize;
                    word &= word - 1;
                    index * 64 + bit
                })
            })
        })
    }
}

const MEMBER_DECLARATION_CHUNK: usize = 1 << 15;

struct UnitPrepass {
    offsets: Bits,
    language: Option<gimli::DwLang>,

    produced: Option<SourceLanguage>,

    scoped_types: Vec<(DieKey, Arc<[ScopeSegment]>)>,
    inline_namespaces: Vec<Vec<Arc<str>>>,

    definitions: Vec<(DieKey, DieKey)>,
}

impl UnitPrepass {
    fn read(
        dwarf: &DwarfSet<'_>,
        units: &Units<'_>,
        type_signatures: &TypeSignatures,
        unit_index: usize,
    ) -> Self {
        let unit = super::unit_at(units, unit_index);
        let mut prepass = Self {
            offsets: Bits::with_length(unit.header.length_including_self()),
            language: None,
            produced: None,
            scoped_types: Vec::new(),
            inline_namespaces: Vec::new(),
            definitions: Vec::new(),
        };

        let mut cpp = false;
        let mut d = false;
        let mut first = true;
        let mut scopes = Vec::<(isize, ScopeSegment)>::new();

        let mut paths_at = Vec::<Option<Arc<[ScopeSegment]>>>::new();
        let Ok(mut walk) = DieWalk::new(unit) else {
            return prepass;
        };

        while let Ok(Some(die)) = walk.next() {
            prepass.offsets.insert(die.offset.0);
            let depth = die.depth;
            while scopes.last().is_some_and(|(scope, _)| *scope >= depth) {
                scopes.pop();
            }

            paths_at.truncate(scopes.len() + 1);
            let key = DieKey {
                unit: unit_index,
                offset: die.offset.0,
            };

            if is_type_die_tag(die.tag) && !scopes.is_empty() {
                paths_at.resize(scopes.len() + 1, None);

                #[expect(
                    clippy::indexing_slicing,
                    reason = "`paths_at` was just resized to hold `scopes.len()`"
                )]
                let segments = paths_at[scopes.len()].get_or_insert_with(|| {
                    scopes.iter().map(|(_, segment)| segment.clone()).collect()
                });
                prepass.scoped_types.push((key, Arc::clone(segments)));
            }

            if die.tag == gimli::DW_TAG_subprogram && !first {
                scopes.push((depth, ScopeSegment::Function(key)));
                continue;
            }

            let scopes_or_names = first
                || die.tag == gimli::DW_TAG_namespace
                || (d && die.tag == gimli::DW_TAG_module)
                || is_type_die_tag(die.tag);
            if !scopes_or_names {
                continue;
            }

            let Ok(entry) = walk.decode() else {
                break;
            };

            if first {
                first = false;
                prepass.language = match entry.attr_value(gimli::DW_AT_language) {
                    Some(gimli::AttributeValue::Language(language)) => Some(language),
                    _ => units.inherited_language(unit_index),
                };

                prepass.produced = unit_produced_language(dwarf, unit, entry);
                cpp = source_language(prepass.language, prepass.produced) == SourceLanguage::Cpp;
                d = source_language(prepass.language, prepass.produced) == SourceLanguage::D;
            }

            if entry.tag() == gimli::DW_TAG_module {
                scopes.extend(
                    module_segments(dwarf, unit, entry)
                        .into_iter()
                        .map(|segment| (depth, segment)),
                );
            } else if let Some(segment) = scope_segment(dwarf, unit, unit_index, entry, cpp) {
                if let ScopeSegment::Inline(name) = &segment {
                    prepass
                        .inline_namespaces
                        .push(inline_namespace_path(&scopes, name));
                }

                scopes.push((depth, segment));
            }

            if !is_type_die_tag(entry.tag()) {
                continue;
            }

            let Ok(Some(declaration)) = die_reference_with_signatures(
                entry.attr_value(gimli::DW_AT_specification),
                unit_index,
                units,
                type_signatures,
            ) else {
                continue;
            };

            prepass.definitions.push((
                DieKey {
                    unit: unit_index,
                    offset: entry.offset().0,
                },
                declaration,
            ));
        }

        prepass
    }
}

fn unit_produced_language(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    root: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Option<SourceLanguage> {
    let text = |attribute| {
        root.attr_value(attribute)
            .and_then(|value| unit_dwarf(dwarf, unit).attr_string(unit, value).ok())
            .map(|text| text.to_string_lossy())
    };

    produced_language(
        text(gimli::DW_AT_producer).as_deref(),
        text(gimli::DW_AT_name).as_deref(),
    )
}

pub(super) struct BuiltTypes {
    pub(super) entries: Vec<TypeEntry>,
    pub(super) dynamic_record_layouts: HashMap<DynamicAggregateLayoutKey, ExpressionId>,
    pub(super) complex_parts: HashMap<(Arc<str>, u64), TypeId>,
    pub(super) go_dict_indices: HashMap<TypeId, u64>,
    pub(super) passed_by_value: HashMap<TypeId, bool>,
    pub(super) image: ModuleImageId,

    pub(super) pending_arguments: Vec<super::identity::PendingArguments>,
}

#[derive(Clone, Copy)]
pub(super) struct AggregateMemberDeclaration {
    pub(super) aggregate: TypeId,
    pub(super) member: AggregateMemberPath,
    pub(super) die: DieKey,
}

#[derive(Clone, Copy)]
pub(super) enum AggregateMemberPath {
    Direct(usize),
    Discriminant,
    Variant { variant: usize, member: usize },
}

pub(super) enum NamedConstantCollection {
    Enumerators(Vec<Enumerator>),
    Malformed(Arc<str>),
    Limit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct DynamicAggregateLayoutKey {
    pub(super) aggregate: TypeId,
    pub(super) child: DynamicAggregateChild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DynamicAggregateChild {
    Member(usize),
    Base(usize),
    Discriminant,
    VariantMember {
        variant: usize,
        member: usize,
    },

    Bound {
        dimension: usize,
        part: crate::image::type_facts::BoundPart,
    },

    DataLocation,

    Allocated,

    Associated,
}

const DEREFERENCE_OBJECT: [u8; 2] = [gimli::DW_OP_push_object_address.0, gimli::DW_OP_deref.0];

pub(super) enum SubrangeBound<'data> {
    Constant(i128),

    Computed {
        expression: gimli::Expression<Reader<'data>>,
        byte_size: u8,
        signed: bool,
    },

    Stored {
        expression: gimli::Expression<Reader<'data>>,
        byte_size: u8,
    },

    Variable(u64),
}

type Subrange<'data> = (
    SubrangeBound<'data>,
    Extent<'data>,
    Option<SubrangeBound<'data>>,
);

pub(super) enum Extent<'data> {
    Upper(SubrangeBound<'data>),
    Count(SubrangeBound<'data>),
    Unknown,
}

const fn is_scope_only_child(tag: gimli::DwTag) -> bool {
    is_type_die_tag(tag)
        || matches!(
            tag,
            gimli::DW_TAG_subprogram
                | gimli::DW_TAG_variable
                | gimli::DW_TAG_template_type_parameter
                | gimli::DW_TAG_template_value_parameter
                | gimli::DW_TAG_GNU_template_parameter_pack
                | gimli::DW_TAG_GNU_template_template_param
                | gimli::DW_TAG_friend
                | gimli::DW_TAG_imported_declaration
                | gimli::DW_TAG_imported_module
                | gimli::DW_TAG_access_declaration
        )
}

pub(super) fn zig_optional_payload_name(name: &str) -> Option<&str> {
    name.strip_prefix('?').filter(|payload| !payload.is_empty())
}

pub(super) fn zig_error_union_type_names(name: &str) -> Option<(&str, &str)> {
    let (error, payload) = name.split_once('!')?;
    if payload.is_empty()
        || !(error == "anyerror" || error.starts_with("error{") && error.ends_with('}'))
    {
        return None;
    }

    Some((error, payload))
}

impl<'a, 'data> TypeArenaBuilder<'a, 'data> {
    #[expect(
        clippy::too_many_arguments,
        reason = "the module's debug information and what building shares"
    )]
    pub(super) fn new(
        dwarf: &'a DwarfSet<'data>,
        units: &'a Units<'data>,
        type_signatures: &'a TypeSignatures,
        image: ModuleImageId,
        byte_order: ByteOrder,
        pool: &'a std::sync::Mutex<super::location::LocationsBuilder>,
        die_buffers: &'a DieBuffers<'data>,
        budget: crate::debug_info::dwarf::budget::Meter,
    ) -> Self {
        let prepasses = (0..units.len())
            .into_par_iter()
            .map(|unit_index| UnitPrepass::read(dwarf, units, type_signatures, unit_index))
            .collect::<Vec<_>>();
        let mut die_offsets = Vec::with_capacity(units.len());
        let mut unit_languages = Vec::with_capacity(units.len());
        let mut produced_languages = Vec::with_capacity(units.len());
        let mut type_definitions = DieMap::default();
        let mut definition_declarations = DieMap::default();
        let mut ambiguous_type_declarations = DieMap::default();
        let mut scoped_types = Vec::new();
        let mut inline_namespaces = HashSet::new();

        for prepass in prepasses {
            die_offsets.push(prepass.offsets);
            unit_languages.push(prepass.language);
            produced_languages.push(prepass.produced);
            scoped_types.extend(prepass.scoped_types);
            inline_namespaces.extend(prepass.inline_namespaces);

            for (definition, declaration) in prepass.definitions {
                definition_declarations.insert(definition, declaration);
                if type_definitions
                    .insert(declaration, definition)
                    .is_some_and(|existing| existing != definition)
                {
                    ambiguous_type_declarations.insert(declaration, ());
                }
            }
        }

        let mut builder = Self {
            dwarf,
            units,
            type_signatures,
            image,
            by_die: Layered::default(),
            context: Arc::new(TypeContext {
                type_definitions,
                ambiguous_type_declarations,
                die_offsets,
                unit_languages,
                produced_languages,
                type_scopes: DieMap::default(),
                definition_declarations,
            }),
            entries: Rows::default(),
            explicit_names: Marks::default(),
            pending_arguments: Vec::new(),
            resolution_depth: 0,
            byte_order,
            limit_type: None,
            void_type: None,
            character_type: None,
            dynamic_record_layouts: HashMap::new(),
            pool,
            die_buffers,
            record_member_declarations: Vec::new(),
            budget,
            identity_parts: Rows::default(),
            go_identity_parts: Layered::default(),
            complex_parts: HashMap::new(),
            passed_by_value: Layered::default(),
            go_dict_indices: Layered::default(),
            trail: None,
        };

        let mut distinct = HashMap::<*const ScopeSegment, usize>::new();
        let mut lists = Vec::new();
        let scoped_types = scoped_types
            .into_iter()
            .map(|(key, segments)| {
                let index = *distinct.entry(segments.as_ptr()).or_insert_with(|| {
                    lists.push(Arc::clone(&segments));
                    lists.len() - 1
                });
                (key, index)
            })
            .collect::<Vec<_>>();
        let paths = lists
            .par_iter()
            .map(|segments| builder.scope_path(segments, &inline_namespaces))
            .collect::<Vec<_>>();
        let context = Arc::make_mut(&mut builder.context);

        for (key, index) in scoped_types {
            #[expect(
                clippy::indexing_slicing,
                reason = "`index` is a position in `lists`, which `paths` holds a path for each of"
            )]
            let path = &paths[index];
            if !path.is_empty() {
                context.type_scopes.insert(key, path.clone());
            }
        }

        builder
    }

    pub(super) fn freeze(&mut self) {
        self.by_die.freeze();
        self.entries.freeze();
        self.explicit_names.freeze();
        self.identity_parts.freeze();
        self.go_identity_parts.freeze();
        self.go_dict_indices.freeze();
        self.passed_by_value.freeze();
    }

    pub(super) fn variable_type(
        &mut self,
        unit_index: usize,
        value: Option<gimli::AttributeValue<Reader<'data>>>,
    ) -> TypeResolution {
        let key = match die_reference_with_signatures(
            value,
            unit_index,
            self.units,
            self.type_signatures,
        ) {
            Ok(Some(key)) => key,
            Ok(None) => return TypeResolution::Malformed("variable has no type".into()),
            Err(error) => return TypeResolution::Malformed(error.to_string().into()),
        };

        let id = self.resolve(key);

        match self.entries.get(id.index()) {
            Some(TypeEntry::Malformed(reason)) => TypeResolution::Malformed(Arc::clone(reason)),
            Some(TypeEntry::Building) => {
                TypeResolution::Malformed("type graph did not finish building".into())
            }
            Some(TypeEntry::Resolved(_)) => TypeResolution::Resolved(id),
            None => TypeResolution::Malformed("type ID is outside the arena".into()),
        }
    }

    pub(super) fn reference(
        &self,
        unit_index: usize,
        value: Option<gimli::AttributeValue<Reader<'data>>>,
    ) -> Option<DieKey> {
        die_reference_with_signatures(value, unit_index, self.units, self.type_signatures)
            .ok()
            .flatten()
    }

    pub(super) fn reach(
        &mut self,
        unit_index: usize,
        value: Option<gimli::AttributeValue<Reader<'data>>>,
    ) {
        let _ = self.type_reference(unit_index, value);
    }

    fn type_reference(
        &mut self,
        unit_index: usize,
        value: Option<gimli::AttributeValue<Reader<'data>>>,
    ) -> std::result::Result<Option<TypeReference>, Arc<str>> {
        let key =
            die_reference_with_signatures(value, unit_index, self.units, self.type_signatures)
                .map_err(malformed)?;

        Ok(key.map(|key| TypeReference {
            image: self.image,
            id: self.resolve(key),
        }))
    }

    pub(super) fn lock_pool(&self) -> std::sync::MutexGuard<'_, super::location::LocationsBuilder> {
        super::lock_unpoisoned(self.pool)
    }

    pub(super) fn children(
        &self,
        unit_index: usize,
        offset: gimli::UnitOffset,
    ) -> std::result::Result<Children<'a, 'data>, Arc<str>> {
        let units: &'a Units<'data> = self.units;
        let unit = units.get(unit_index).ok_or("DIE unit is unavailable")?;

        Ok(Children::new(
            unit.entries_raw(Some(offset)).map_err(malformed)?,
            self.die_buffers,
        ))
    }

    pub(super) fn produced_language(&self, unit_index: usize) -> Option<SourceLanguage> {
        self.context
            .produced_languages
            .get(unit_index)
            .copied()
            .flatten()
    }

    pub(super) fn dwarf_language(&self, unit_index: usize) -> Option<gimli::DwLang> {
        self.context
            .unit_languages
            .get(unit_index)
            .copied()
            .flatten()
    }

    pub(super) fn is_zig(&self, unit_index: usize) -> bool {
        self.produced_language(unit_index) == Some(SourceLanguage::Zig)
    }

    fn next_id(&self) -> Option<TypeId> {
        (self.entries.len() < MAX_BUILT_TYPES).then(|| self.reserved_id())
    }

    fn reserved_id(&self) -> TypeId {
        TypeId::new(super::row(self.entries.len()))
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`reserved_id` names the next row, which is pushed before any type refers to it"
    )]
    fn entry_mut(&mut self, id: TypeId) -> &mut TypeEntry {
        &mut self.entries[id.index()]
    }

    fn unnamed(&self, mut id: TypeId) -> Option<&TypeInfo> {
        for _ in 0..MAX_TYPE_RESOLUTION_DEPTH {
            match self.entries.get(id.index())? {
                TypeEntry::Resolved(TypeInfo {
                    kind:
                        TypeKind::Named {
                            target: Some(target),
                            ..
                        },
                    ..
                }) => id = target.id,
                TypeEntry::Resolved(info) => return Some(info),
                TypeEntry::Building | TypeEntry::Malformed(_) => return None,
            }
        }

        None
    }

    fn byte_size_of(&self, id: TypeId) -> Option<u64> {
        match self.entries.get(id.index())? {
            TypeEntry::Resolved(info) => info.byte_size,
            TypeEntry::Building | TypeEntry::Malformed(_) => None,
        }
    }

    pub(super) fn resolve(&mut self, key: DieKey) -> TypeId {
        if let Some(id) = self.by_die.get(&key) {
            return *id;
        }

        let canonical = self.canonical_type_key(key);
        if let Ok(canonical) = canonical
            && canonical != key
        {
            let id = self.resolve(canonical);
            self.by_die.insert(key, id);
            if let Some(trail) = &mut self.trail {
                trail.alias(key);
            }

            return id;
        }

        let Some(id) = self.next_id() else {
            return self.type_limit(key);
        };

        let mark = self.trail.is_some().then(|| self.build_mark());
        if self.budget.charge("types", size_of::<TypeEntry>()).is_err() {
            return self.type_limit(key);
        }

        self.by_die.insert(key, id);
        self.push_entry(TypeEntry::Building, Some(key));
        if let Some(trail) = &mut self.trail {
            trail.open(id);
        }

        let entry = match canonical {
            Err(reason) => TypeEntry::Malformed(reason),
            Ok(_) if self.resolution_depth >= MAX_TYPE_RESOLUTION_DEPTH => {
                TypeEntry::Malformed("type wrapper depth exceeds its limit".into())
            }
            Ok(_) => {
                self.resolution_depth += 1;
                let entry = self.build(key, id).unwrap_or_else(TypeEntry::Malformed);
                self.resolution_depth -= 1;
                entry
            }
        };

        *self.entry_mut(id) = entry;
        if let Some(mark) = mark {
            self.close_build(id, mark);
        }

        id
    }

    fn type_limit(&mut self, key: DieKey) -> TypeId {
        let id = if let Some(id) = self.limit_type {
            id
        } else {
            let id = self.reserved_id();
            self.push_entry(
                TypeEntry::Malformed("type graph exceeds its work limit".into()),
                None,
            );
            self.limit_type = Some(id);
            id
        };

        self.by_die.insert(key, id);
        id
    }

    pub(super) fn void_type(&mut self) -> TypeReference {
        let reference = TypeReference {
            image: self.image,
            id: self.void_type.unwrap_or_else(|| self.reserved_id()),
        };

        if self.void_type.is_none() {
            self.push_entry(
                resolved(reference, "void".into(), None, TypeKind::Unspecified),
                None,
            );
            self.void_type = Some(reference.id);
        }

        reference
    }

    fn character_type(&mut self) -> TypeReference {
        let reference = TypeReference {
            image: self.image,
            id: self.character_type.unwrap_or_else(|| self.reserved_id()),
        };

        if self.character_type.is_none() {
            let name: Arc<str> = "character".into();
            self.push_entry(
                resolved(
                    reference,
                    Arc::clone(&name),
                    Some(1),
                    TypeKind::Base(BaseType {
                        base_name: Arc::clone(&name),
                        name,
                        encoding: BaseTypeEncoding::UnsignedCharacter,
                        byte_size: 1,
                        bit_size: None,
                    }),
                ),
                None,
            );
            self.explicit_names.insert(reference.id.index());
            self.character_type = Some(reference.id);
        }

        reference
    }

    fn read_die(
        &self,
        key: DieKey,
    ) -> std::result::Result<buffers::SpareEntry<'a, 'data>, Arc<str>> {
        let units: &'a Units<'data> = self.units;
        let unit = units
            .get(key.unit)
            .ok_or_else(|| Arc::from("type reference is outside loaded units"))?;
        let buffers: &'a DieBuffers<'data> = self.die_buffers;
        let offset = gimli::UnitOffset(key.offset);
        unit.entries_raw(Some(offset))
            .and_then(|raw| buffers.read(raw, offset))
            .map_err(malformed)
    }

    fn canonical_type_key(&self, key: DieKey) -> std::result::Result<DieKey, Arc<str>> {
        let mut current = key;
        let mut visited = Seen::default();

        while visited.insert(current) {
            if !self
                .context
                .die_offsets
                .get(current.unit)
                .is_some_and(|offsets| offsets.contains(current.offset))
            {
                return Err(if self.units.get(current.unit).is_none() {
                    "type reference is outside loaded units"
                } else {
                    "type reference does not identify a DIE"
                }
                .into());
            }

            let entry = self.read_die(current)?;
            if !is_type_die_tag(entry.tag()) {
                return Err(format!("DW_AT_type target has non-type tag {:?}", entry.tag()).into());
            }

            if self
                .context
                .ambiguous_type_declarations
                .contains_key(&current)
            {
                return Err("type declaration has multiple definitions".into());
            }

            if let Some(definition) = self.context.type_definitions.get(&current).copied() {
                current = definition;
                continue;
            }

            let Some(signature) = entry.attr_value(gimli::DW_AT_signature) else {
                return Ok(current);
            };

            current = die_reference_with_signatures(
                Some(signature),
                current.unit,
                self.units,
                self.type_signatures,
            )
            .map_err(malformed)?
            .ok_or_else(|| Arc::from("type declaration signature has no definition"))?;
        }

        Err("type declaration/definition references form a cycle".into())
    }

    fn build(&mut self, key: DieKey, id: TypeId) -> Built {
        let units: &'a Units<'data> = self.units;
        let unit = units
            .get(key.unit)
            .ok_or("type reference is outside loaded units")?;
        let entry = self.read_die(key)?;
        let reference = TypeReference {
            image: self.image,
            id,
        };

        let origins = origin_chain(units, key.unit, &entry).map_err(malformed)?;
        let explicit_name =
            string_with_origins(self.dwarf, units, unit, &entry, &origins, gimli::DW_AT_name)
                .map_err(malformed)?;

        let explicit_name = match explicit_name {
            Some(name) if self.is_zig(key.unit) && entry.attr_value(DW_AT_ZIG_PARENT).is_some() => {
                Some(
                    zig_qualified_name(self.dwarf, units, key.unit, &entry, name)
                        .map_err(malformed)?,
                )
            }
            name => name,
        };

        if explicit_name.is_some() {
            self.explicit_names.insert(id.index());
        }

        if let Some(defect) = self.mandatory_attribute_defect(&entry, key.unit) {
            return Err(defect);
        }

        let address_class = match resolve_address_class(&entry, reference, explicit_name.clone()) {
            Ok(address_class) => address_class,
            Err(entry) => return Ok(*entry),
        };

        let explicit_size = match resolve_explicit_size(&entry, reference, explicit_name.clone()) {
            Ok(size) => size,
            Err(entry) => return Ok(*entry),
        };

        let pointer_size = explicit_size
            .or_else(|| (address_class == 0).then_some(u64::from(unit.encoding().address_size)));
        let named = explicit_name.is_some();
        let slice_layout = if entry.tag() == gimli::DW_TAG_structure_type {
            slices::slice_layout(self, &entry, key, explicit_name.as_deref())
        } else {
            None
        };

        if slice_layout.is_none()
            && let Some(array) = self.ada_fat_pointer(&entry, key.unit)
        {
            let array = super::unit_at(self.units, key.unit)
                .entry(array)
                .map_err(|_| Arc::<str>::from("an array's record names no array"))?;
            let endian = gimli::Reader::endian(gimli::Section::reader(&self.dwarf.debug_info));
            let dereference_object = gimli::Expression(Reader::new(&DEREFERENCE_OBJECT, endian));
            let built = self.build_array(
                &array,
                key.unit,
                reference,
                explicit_name,
                explicit_size,
                Some(dereference_object),
            )?;

            if named && matches!(built, TypeEntry::Resolved(_)) {
                self.record_identity_parts(&entry, key, id);
            }

            return Ok(built);
        }

        let built = match slice_layout {
            Some(layout) => self.build_slice_type(
                &entry,
                key.unit,
                reference,
                explicit_name,
                explicit_size,
                layout,
            ),
            None => self.build_kind(
                &entry,
                key.unit,
                reference,
                explicit_name,
                explicit_size,
                pointer_size,
                address_class,
            ),
        }?;
        if named && matches!(built, TypeEntry::Resolved(_)) {
            self.record_identity_parts(&entry, key, id);
        }

        Ok(built)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the tag's builders take the attributes validated for every type"
    )]
    fn build_kind(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
        pointer_size: Option<u64>,
        address_class: u64,
    ) -> Built {
        match entry.tag() {
            gimli::DW_TAG_base_type => {
                Self::build_base_type(entry, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_enumeration_type => self.build_enumeration_type(
                entry,
                unit_index,
                reference,
                explicit_name,
                explicit_size,
            ),
            gimli::DW_TAG_pointer_type => self.build_pointer_type(
                entry,
                unit_index,
                reference,
                explicit_name,
                pointer_size,
                address_class,
            ),
            gimli::DW_TAG_reference_type | gimli::DW_TAG_rvalue_reference_type => self
                .build_reference_type(
                    entry,
                    unit_index,
                    reference,
                    explicit_name,
                    pointer_size,
                    address_class,
                ),
            gimli::DW_TAG_array_type => {
                self.build_array_type(entry, unit_index, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_string_type => {
                self.build_string_type(entry, unit_index, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_subrange_type => {
                self.build_subrange_type(entry, unit_index, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type => {
                self.build_record_type(entry, unit_index, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_union_type => {
                self.build_union_type(entry, unit_index, reference, explicit_name, explicit_size)
            }

            gimli::DW_TAG_typedef
            | gimli::DW_TAG_template_alias
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_immutable_type
            | gimli::DW_TAG_packed_type
            | gimli::DW_TAG_shared_type => {
                self.build_wrapper_type(entry, unit_index, reference, explicit_name, explicit_size)
            }
            gimli::DW_TAG_unspecified_type => Ok(resolved(
                reference,
                explicit_name.unwrap_or_else(|| Arc::from("void")),
                explicit_size,
                TypeKind::Unspecified,
            )),
            gimli::DW_TAG_subroutine_type
                if self.language(unit_index) == SourceLanguage::Go
                    && Self::go_kind(entry) == Some(GoKind::Func)
                    && explicit_size == Some(8) =>
            {
                Ok(resolved(
                    reference,
                    explicit_name.unwrap_or_else(|| Arc::from("func")),
                    explicit_size,
                    TypeKind::Function,
                ))
            }
            gimli::DW_TAG_subroutine_type => {
                self.build_signature_type(entry, unit_index, reference, explicit_name)
            }

            tag => Ok(opaque(
                reference,
                explicit_name.unwrap_or_else(|| Arc::from(format!("{tag:?}"))),
                explicit_size,
                format!("type tag {tag:?} is unsupported"),
            )),
        }
    }
}

mod arrays;
mod attrs;
mod buffers;
mod graph;
mod records;
mod resolve;
pub(super) mod slices;

pub(super) use attrs::is_type_die_tag;
use attrs::{
    Built, DW_AT_GO_DICT_INDEX, TargetRequirement, declare_members, default_lower_bound,
    integer_encoding, is_floating, malformed, modifier_keyword, modifier_type_name,
    named_type_relationship, opaque, resolve_address_class, resolve_explicit_size, resolved,
    type_modifier,
};
pub(super) use buffers::{Children, DieBuffers};
pub(super) use graph::{
    TypeEntries, TypeMetadataEntry, inline_storage_cycle_nodes, propagate_wrapper_sizes,
    type_info_from,
};
pub(super) use slices::SliceLayout;
