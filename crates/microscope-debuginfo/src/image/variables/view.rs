use super::{
    AddressRange, Arc, ArchivedVariablesBlob, Capture, CodeInstanceId, ColumnNumber, ConstantValue,
    GlobalEntry, GoDeclaration, Image, ImageAddress, LineNumber, LocationListId, Metadata,
    MetadataAbsence, NONE, ObjectEntry, ReturnConvention, ScopeEntry, SourceFileId, SourceLocation,
    StrId, Strings, SystemV, TableKind, TypeId, TypeResolution, VARIABLE_KINDS, ValueDescription,
    VariableFunctionEntry, VariableKind, VariablesBlob, constant_kinds, function_at,
    function_flags, language_of, object_flags, returns, some, valid_language, value_kinds,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VariableFunctionId(pub u32);

#[derive(Debug, Clone, Copy)]
pub struct VariableView<'a> {
    strings: Strings<'a>,
    data: &'a VariablesBlob,
}

fn find(index: &[(u64, u32)], key: u64) -> Option<u32> {
    index
        .binary_search_by_key(&key, |&(k, _)| k)
        .ok()
        .and_then(|found| index.get(found))
        .map(|&(_, value)| value)
}

fn slice_bounds(first: u32, count: u32, len: usize) -> bool {
    (first as usize)
        .checked_add(count as usize)
        .is_some_and(|end| end <= len)
}

impl<'a> VariableView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .variables
            .get_or_init(|| image.decode_rkyv(TableKind::Variables).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub const fn object_count(self) -> usize {
        self.data.objects.len()
    }

    #[must_use]
    pub const fn function_count(self) -> usize {
        self.data.functions.len()
    }

    #[must_use]
    pub const fn scope_count(self) -> usize {
        self.data.scopes.len()
    }

    #[must_use]
    pub const fn range_count(self) -> usize {
        self.data.ranges.len()
    }

    pub fn function_start_ranges(self) -> impl Iterator<Item = AddressRange<ImageAddress>> + 'a {
        self.data.starts.iter().map(|start| AddressRange {
            start: ImageAddress::new(start.start),
            end: ImageAddress::new(start.end),
        })
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from records and indexes whose validation checks every \
                  object id, and object validation checks every object's scope"
    )]
    #[must_use]
    pub fn object(self, id: ObjectId) -> Object<'a> {
        debug_assert!(
            (id.0 as usize) < self.data.objects.len(),
            "an object id is outside its table"
        );
        let record = &self.data.objects[id.0 as usize];
        Object {
            view: self,
            id,
            record,
            scope: &self.data.scopes[record.scope as usize],
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from indexes whose validation checks every function id"
    )]
    #[must_use]
    pub fn function(self, id: VariableFunctionId) -> VariableFunction<'a> {
        debug_assert!(
            (id.0 as usize) < self.data.functions.len(),
            "a function id is outside its table"
        );
        VariableFunction {
            view: self,
            id,
            record: &self.data.functions[id.0 as usize],
        }
    }

    #[must_use]
    pub fn function_at(self, address: ImageAddress) -> Option<VariableFunction<'a>> {
        function_at(&self.data.starts, address, |id| {
            self.function(VariableFunctionId(id)).contains(address)
        })
        .map(|id| self.function(VariableFunctionId(id)))
    }

    #[must_use]
    pub fn go_function(self, address: ImageAddress) -> Option<VariableFunction<'a>> {
        find(&self.data.go_entries, address.get()).map(|id| self.function(VariableFunctionId(id)))
    }

    #[must_use]
    pub fn object_at_offset(self, offset: u64) -> Option<Object<'a>> {
        find(&self.data.offsets, offset).map(|id| self.object(ObjectId(id)))
    }

    #[must_use]
    pub fn procedure(self, offset: u64) -> Option<Metadata<LocationListId>> {
        let found = self
            .data
            .procedures
            .binary_search_by_key(&offset, |procedure| procedure.offset)
            .ok()?;
        let procedure = self.data.procedures.get(found)?;
        Some(self.location(procedure.location_kind, procedure.location))
    }

    #[must_use]
    pub fn global(self, index: usize) -> Option<Object<'a>> {
        Some(self.global_entry(index)?.object)
    }

    #[must_use]
    pub fn global_entry(self, index: usize) -> Option<GlobalEntry<'a>> {
        let record = self.data.globals.get(index)?;
        Some(GlobalEntry {
            object: self.object(ObjectId(record.object)),
            qualified_name: self.strings.get(StrId(record.qualified_name)),
            linkage_name: some(record.linkage_name).map(|name| self.strings.get(StrId(name))),
            external: record.external,
        })
    }

    #[must_use]
    pub const fn global_count(self) -> usize {
        self.data.globals.len()
    }

    #[must_use]
    pub fn globals(self) -> impl ExactSizeIterator<Item = Object<'a>> + 'a {
        self.data
            .globals
            .iter()
            .map(move |record| self.object(ObjectId(record.object)))
    }

    fn text(self, id: u32) -> Arc<str> {
        self.strings.get(StrId(id)).into()
    }

    fn resolution(self, ty: u32, malformed: bool) -> TypeResolution {
        if malformed {
            TypeResolution::Malformed(self.text(ty))
        } else {
            TypeResolution::Resolved(TypeId::new(ty))
        }
    }

    fn location(self, kind: u8, value: u32) -> Metadata<LocationListId> {
        decode_location(self.strings, kind, value)
    }

    fn constant(self, id: u32) -> Option<ConstantValue> {
        let record = self.data.constants.get(id as usize)?;
        let value = u128::from(record.low) | (u128::from(record.high) << 64);
        Some(match record.kind {
            constant_kinds::UNSIGNED => ConstantValue::Unsigned(value),
            constant_kinds::SIGNED => ConstantValue::Signed(value.cast_signed()),
            constant_kinds::FIXED => ConstantValue::Fixed(value),
            _ => ConstantValue::Bytes(
                self.data
                    .constant_bytes
                    .get(block(record.low, record.high)?)?
                    .into(),
            ),
        })
    }

    fn ranges(self, first: u32, count: u32) -> &'a [(u64, u64)] {
        let start = first as usize;
        self.data
            .ranges
            .get(start..start + count as usize)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Object<'a> {
    view: VariableView<'a>,
    id: ObjectId,
    record: &'a ObjectEntry,
    scope: &'a ScopeEntry,
}

impl<'a> Object<'a> {
    #[must_use]
    pub const fn id(self) -> ObjectId {
        self.id
    }

    #[must_use]
    pub fn name(self) -> &'a str {
        self.view.strings.get(StrId(self.record.name))
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "object validation rejects a kind `VARIABLE_KINDS` lacks"
    )]
    #[must_use]
    pub fn kind(self) -> VariableKind {
        VARIABLE_KINDS[usize::from(self.record.kind)]
    }

    #[must_use]
    pub fn declaration(self) -> Option<SourceLocation> {
        if self.record.decl_file == NONE {
            return None;
        }
        Some(SourceLocation {
            file: SourceFileId::new(self.record.decl_file),
            line: LineNumber::new(self.record.decl_line)?,
            column: ColumnNumber::new(self.record.decl_column),
        })
    }

    #[must_use]
    pub fn ranges(self) -> impl ExactSizeIterator<Item = AddressRange<ImageAddress>> + 'a {
        self.view
            .ranges(self.scope.ranges_first, self.scope.ranges_count)
            .iter()
            .map(|&(start, end)| AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            })
    }

    #[must_use]
    pub fn in_scope(self, address: ImageAddress) -> bool {
        self.ranges().any(|range| range.contains(address))
    }

    pub fn go_declaration(self) -> Option<GoDeclaration> {
        if self.record.flags & object_flags::GO_DECLARED == 0 {
            return None;
        }

        Some(GoDeclaration {
            location: self.declaration()?,
            instance: some(self.scope.go_instance).map(CodeInstanceId::new),
        })
    }

    pub fn instance(self) -> Option<CodeInstanceId> {
        some(self.scope.instance).map(CodeInstanceId::new)
    }

    #[must_use]
    pub const fn lexical_depth(self) -> u32 {
        self.scope.lexical_depth
    }

    #[must_use]
    pub fn type_info(self) -> TypeResolution {
        self.view.resolution(
            self.record.ty,
            self.record.flags & object_flags::TYPE_MALFORMED != 0,
        )
    }

    #[must_use]
    pub fn type_id(self) -> Option<TypeId> {
        (self.record.flags & object_flags::TYPE_MALFORMED == 0).then(|| TypeId::new(self.record.ty))
    }

    pub fn escaped(self) -> Option<TypeId> {
        some(self.record.escaped).map(TypeId::new)
    }

    #[must_use]
    pub const fn hidden(self) -> bool {
        self.record.flags & object_flags::HIDDEN != 0
    }

    pub fn coroutine(self) -> Option<TypeId> {
        some(self.record.coroutine).map(TypeId::new)
    }

    #[must_use]
    pub fn value(self) -> Metadata<ValueDescription> {
        match self.record.value_kind {
            value_kinds::CONSTANT => self.view.constant(self.record.value).map_or_else(
                || Metadata::Malformed("the constant's bytes lie outside the image".into()),
                |value| Metadata::Value(ValueDescription::Constant(Box::new(value))),
            ),
            kind => match self.view.location(kind, self.record.value) {
                Metadata::Value(list) => Metadata::Value(ValueDescription::Location(list)),
                Metadata::Absent(absence) => Metadata::Absent(absence),
                Metadata::Malformed(why) => Metadata::Malformed(why),
            },
        }
    }

    #[must_use]
    pub fn location(self) -> Option<LocationListId> {
        (self.record.value_kind == value_kinds::LOCATION)
            .then_some(LocationListId(self.record.value))
    }

    #[must_use]
    pub fn frame_base(self) -> Metadata<LocationListId> {
        self.view
            .location(self.scope.frame_base_kind, self.scope.frame_base)
    }

    #[must_use]
    pub fn malformed(self) -> Option<Arc<str>> {
        (self.record.malformed != NONE).then(|| self.view.text(self.record.malformed))
    }

    #[must_use]
    pub const fn debug_info_offset(self) -> Option<u64> {
        if self.record.flags & object_flags::OFFSET == 0 {
            None
        } else {
            Some(self.record.debug_info_offset)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VariableFunction<'a> {
    view: VariableView<'a>,
    id: VariableFunctionId,
    record: &'a VariableFunctionEntry,
}

impl<'a> VariableFunction<'a> {
    #[must_use]
    pub const fn id(self) -> VariableFunctionId {
        self.id
    }

    #[must_use]
    pub fn contains(self, address: ImageAddress) -> bool {
        self.view
            .ranges(self.record.ranges_first, self.record.ranges_count)
            .iter()
            .any(|&(start, end)| {
                AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(end),
                }
                .contains(address)
            })
    }

    #[must_use]
    pub fn objects(self) -> impl ExactSizeIterator<Item = Object<'a>> + 'a {
        let view = self.view;
        let start = self.record.objects_first as usize;
        let end = start + self.record.objects_count as usize;
        self.view
            .data
            .function_objects
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(move |&item| view.object(ObjectId(item)))
    }

    #[must_use]
    pub fn name(self) -> Option<&'a str> {
        some(self.record.name).map(|name| self.view.strings.get(StrId(name)))
    }

    pub fn captures(self) -> Result<Vec<Capture>, Arc<str>> {
        if self.record.flags & function_flags::CAPTURES_MALFORMED != 0 {
            return Err(self.view.text(self.record.captures_first));
        }

        let start = self.record.captures_first as usize;
        let end = start + self.record.captures_count as usize;
        Ok(self
            .view
            .data
            .captures
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|capture| Capture {
                name: self.view.text(capture.name),
                offset: capture.offset,
                type_info: self.view.resolution(capture.ty, capture.malformed),
            })
            .collect())
    }

    #[must_use]
    pub fn returns(self) -> Option<ReturnConvention> {
        let record = self.record;

        match record.returns {
            returns::GO_REGISTERS => Some(ReturnConvention::GoRegisters),
            returns::SYSTEM_V | returns::AAPCS64 => {
                let info = Box::new(SystemV {
                    name: self.view.text(record.returned_name),
                    ty: self.view.resolution(
                        record.returned_type,
                        record.flags & function_flags::RETURNED_MALFORMED != 0,
                    ),
                    language: language_of(record.language, record.other_language),
                    rewritten: record.flags & function_flags::REWRITTEN != 0,
                });
                if record.returns == returns::AAPCS64 {
                    Some(ReturnConvention::Aapcs64(info))
                } else {
                    Some(ReturnConvention::SystemV(info))
                }
            }
            _ => None,
        }
    }
}

fn block(low: u64, high: u64) -> Option<std::ops::Range<usize>> {
    let first = usize::try_from(low).ok()?;
    let length = usize::try_from(high).ok()?;
    Some(first..first.checked_add(length)?)
}

fn decode_location(strings: Strings<'_>, kind: u8, value: u32) -> Metadata<LocationListId> {
    match kind {
        value_kinds::LOCATION => Metadata::Value(LocationListId(value)),
        value_kinds::NO_LOCATION => Metadata::Absent(MetadataAbsence::NoLocation),
        value_kinds::NO_FRAME_BASE => Metadata::Absent(MetadataAbsence::NoFrameBase),
        value_kinds::NOT_APPLICABLE => Metadata::Absent(MetadataAbsence::NotApplicable),
        _ => Metadata::Malformed(strings.get(StrId(value)).into()),
    }
}

fn valid_location(kind: u8, value: u32, lists: usize, strings: Strings<'_>) -> bool {
    match kind {
        value_kinds::LOCATION => (value as usize) < lists,
        value_kinds::NO_LOCATION | value_kinds::NO_FRAME_BASE | value_kinds::NOT_APPLICABLE => {
            value == 0
        }
        value_kinds::MALFORMED => strings.contains(StrId(value)),
        _ => false,
    }
}

struct Bounds<'a> {
    strings: Strings<'a>,
    types: usize,
    instances: usize,
    lists: usize,
    files: usize,
}

impl Bounds<'_> {
    fn string(&self, id: u32) -> bool {
        self.strings.contains(StrId(id))
    }

    fn optional_string(&self, id: u32) -> bool {
        id == NONE || self.string(id)
    }

    const fn optional_type(&self, id: u32) -> bool {
        id == NONE || (id as usize) < self.types
    }

    const fn optional_instance(&self, id: u32) -> bool {
        id == NONE || (id as usize) < self.instances
    }

    fn resolution(&self, ty: u32, malformed: bool) -> bool {
        if malformed {
            self.string(ty)
        } else {
            (ty as usize) < self.types
        }
    }

    fn location(&self, kind: u8, value: u32) -> bool {
        valid_location(kind, value, self.lists, self.strings)
    }

    const fn declaration(&self, file: u32, line: u64, column: u64) -> bool {
        if file == NONE {
            line == 0 && column == 0
        } else {
            (file as usize) < self.files && line != 0
        }
    }
}

pub(in crate::image) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<VariablesBlob>(TableKind::Variables)? else {
        return Ok(());
    };
    let bounds = Bounds {
        strings: image.strings(),
        types: image.table::<crate::image::types::TypeRecord>().len(),
        instances: image
            .table::<crate::image::functions::InstanceRecord>()
            .len(),
        lists: crate::image::locations::counts(image)?.1,
        files: image.table::<crate::image::lines::FileRecord>().len(),
    };

    validate_objects(blob, &bounds)?;
    validate_functions(blob, &bounds)?;
    validate_indexes(blob, &bounds)
}

fn validate_objects(blob: &ArchivedVariablesBlob, bounds: &Bounds<'_>) -> Result<(), String> {
    if !blob
        .ranges
        .iter()
        .all(|range| range.0.to_native() < range.1.to_native())
    {
        return Err("a scope's code is empty".into());
    }

    if !blob.scopes.iter().all(|scope| {
        slice_bounds(
            scope.ranges_first.to_native(),
            scope.ranges_count.to_native(),
            blob.ranges.len(),
        ) && bounds.optional_instance(scope.instance.to_native())
            && bounds.optional_instance(scope.go_instance.to_native())
            && scope.frame_base_kind != value_kinds::CONSTANT
            && bounds.location(scope.frame_base_kind, scope.frame_base.to_native())
    }) {
        return Err("a scope is malformed".into());
    }

    if !blob.constants.iter().all(|constant| match constant.kind {
        constant_kinds::UNSIGNED | constant_kinds::SIGNED | constant_kinds::FIXED => true,
        constant_kinds::BYTES => block(constant.low.to_native(), constant.high.to_native())
            .is_some_and(|block| block.end <= blob.constant_bytes.len()),
        _ => false,
    }) {
        return Err("a constant is malformed".into());
    }

    if !blob.objects.iter().all(|object| {
        let decl_file = object.decl_file.to_native();
        bounds.string(object.name.to_native())
            && bounds.declaration(
                decl_file,
                object.decl_line.to_native(),
                object.decl_column.to_native(),
            )
            && (object.scope.to_native() as usize) < blob.scopes.len()
            && usize::from(object.kind) < VARIABLE_KINDS.len()
            && object.flags & !object_flags::ALL == 0
            && bounds.resolution(
                object.ty.to_native(),
                object.flags & object_flags::TYPE_MALFORMED != 0,
            )
            && bounds.optional_type(object.escaped.to_native())
            && bounds.optional_type(object.coroutine.to_native())
            && bounds.optional_string(object.malformed.to_native())
            && (object.flags & object_flags::OFFSET != 0
                || object.debug_info_offset.to_native() == 0)
            && (object.flags & object_flags::GO_DECLARED == 0 || decl_file != NONE)
            && match object.value_kind {
                value_kinds::CONSTANT => (object.value.to_native() as usize) < blob.constants.len(),
                kind => bounds.location(kind, object.value.to_native()),
            }
    }) {
        return Err("a data object is malformed".into());
    }

    Ok(())
}

fn validate_functions(blob: &ArchivedVariablesBlob, bounds: &Bounds<'_>) -> Result<(), String> {
    if !blob.captures.iter().all(|capture| {
        bounds.string(capture.name.to_native())
            && bounds.resolution(capture.ty.to_native(), capture.malformed)
    }) {
        return Err("a capture is malformed".into());
    }

    let objects = blob.objects.len();

    if !blob
        .function_objects
        .iter()
        .all(|item| (item.to_native() as usize) < objects)
    {
        return Err("a list names no data object".into());
    }

    if !blob.globals.iter().all(|global| {
        (global.object.to_native() as usize) < objects
            && bounds.string(global.qualified_name.to_native())
            && bounds.optional_string(global.linkage_name.to_native())
    }) {
        return Err("a global is malformed".into());
    }

    if !blob.functions.iter().all(|function| {
        slice_bounds(
            function.ranges_first.to_native(),
            function.ranges_count.to_native(),
            blob.ranges.len(),
        ) && slice_bounds(
            function.objects_first.to_native(),
            function.objects_count.to_native(),
            blob.function_objects.len(),
        ) && bounds.optional_string(function.name.to_native())
            && function.flags & !function_flags::ALL == 0
            && if function.flags & function_flags::CAPTURES_MALFORMED == 0 {
                slice_bounds(
                    function.captures_first.to_native(),
                    function.captures_count.to_native(),
                    blob.captures.len(),
                )
            } else {
                bounds.string(function.captures_first.to_native())
                    && function.captures_count.to_native() == 0
            }
            && match function.returns {
                returns::UNKNOWN | returns::GO_REGISTERS => {
                    function.returned_name.to_native() == NONE
                        && function.returned_type.to_native() == NONE
                        && function.language == 0
                        && function.other_language.to_native() == 0
                        && function.flags
                            & (function_flags::RETURNED_MALFORMED | function_flags::REWRITTEN)
                            == 0
                }
                returns::SYSTEM_V | returns::AAPCS64 => {
                    bounds.string(function.returned_name.to_native())
                        && bounds.resolution(
                            function.returned_type.to_native(),
                            function.flags & function_flags::RETURNED_MALFORMED != 0,
                        )
                        && valid_language(function.language, function.other_language.to_native())
                }
                _ => false,
            }
    }) {
        return Err("a function's variables are malformed".into());
    }

    Ok(())
}

fn validate_indexes(blob: &ArchivedVariablesBlob, bounds: &Bounds<'_>) -> Result<(), String> {
    let functions = blob.functions.len();
    let mut prefix_max_end = 0;
    let mut previous = None;

    for start in blob.starts.iter() {
        let lo = start.start.to_native();
        let hi = start.end.to_native();
        let function = start.function.to_native();
        prefix_max_end = prefix_max_end.max(hi);
        let key = (lo, function);
        if lo >= hi
            || start.prefix_max_end.to_native() != prefix_max_end
            || (function as usize) >= functions
            || previous.is_some_and(|previous| previous > key)
        {
            return Err("the function starts are malformed".into());
        }

        previous = Some(key);
    }

    let keyed = |index: &[rkyv::Archived<(u64, u32)>], length: usize| {
        index.is_sorted_by(|earlier, later| earlier.0.to_native() < later.0.to_native())
            && index
                .iter()
                .all(|entry| (entry.1.to_native() as usize) < length)
    };

    if !keyed(&blob.go_entries, functions) || !keyed(&blob.offsets, blob.objects.len()) {
        return Err("an index of variables is malformed".into());
    }

    if !blob
        .procedures
        .is_sorted_by(|earlier, later| earlier.offset.to_native() < later.offset.to_native())
        || !blob.procedures.iter().all(|procedure| {
            procedure.location_kind != value_kinds::CONSTANT
                && bounds.location(procedure.location_kind, procedure.location.to_native())
        })
    {
        return Err("a DWARF procedure is malformed".into());
    }

    Ok(())
}
