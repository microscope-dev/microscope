use super::{
    AddressRange, Arc, Capture, CaptureRecord, CodeInstanceId, CodeRange, ConstantRecord,
    ConstantValue, DwarfProcedureRecord, FunctionStartRecord, GlobalEntry, GlobalRecord,
    GoDeclaration, Image, ImageAddress, Item, Keyed, LocationListId, Metadata, MetadataAbsence,
    NONE, ObjectRecord, ReturnConvention, ScopeRecord, SourceLocation, Span, StrId, Strings,
    SystemV, TableKind, TypeId, TypeResolution, U32, VARIABLE_KINDS, ValueDescription,
    VariableFunctionRecord, VariableKind, constant_kinds, function_at, function_flags, language_of,
    object_flags, returns, some, valid_language, value_kinds,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VariableFunctionId(pub u32);

#[derive(Debug, Clone, Copy)]
pub struct VariableView<'a> {
    strings: Strings<'a>,
    ranges: &'a [CodeRange],
    scopes: &'a [ScopeRecord],
    objects: &'a [ObjectRecord],
    constants: &'a [ConstantRecord],
    constant_bytes: &'a [u8],
    functions: &'a [VariableFunctionRecord],
    function_objects: &'a [Item],
    captures: &'a [CaptureRecord],
    starts: &'a [FunctionStartRecord],
    go_entries: &'a [Keyed],
    offsets: &'a [Keyed],
    procedures: &'a [DwarfProcedureRecord],
    globals: &'a [GlobalRecord],
}

fn find(index: &[Keyed], key: u64) -> Option<u32> {
    index
        .binary_search_by_key(&key, |entry| entry.key.get())
        .ok()
        .and_then(|found| index.get(found))
        .map(|entry| entry.value.get())
}

impl<'a> VariableView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        Self {
            strings: image.strings(),
            ranges: image.table(),
            scopes: image.table(),
            objects: image.table(),
            constants: image.table(),
            constant_bytes: image.bytes(TableKind::ConstantBytes),
            functions: image.table(),
            function_objects: image.shared(TableKind::FunctionObjects),
            captures: image.table(),
            starts: image.table(),
            go_entries: image.shared(TableKind::GoEntries),
            offsets: image.shared(TableKind::ObjectOffsets),
            procedures: image.table(),
            globals: image.table(),
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from records and indexes whose validation checks every \
                  object id, and object validation checks every object's scope"
    )]
    #[must_use]
    pub const fn object(self, id: ObjectId) -> Object<'a> {
        debug_assert!(
            (id.0 as usize) < self.objects.len(),
            "an object id is outside its table"
        );
        let record = &self.objects[id.0 as usize];
        Object {
            view: self,
            id,
            record,
            scope: &self.scopes[record.scope.get() as usize],
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from indexes whose validation checks every function id"
    )]
    #[must_use]
    pub const fn function(self, id: VariableFunctionId) -> VariableFunction<'a> {
        debug_assert!(
            (id.0 as usize) < self.functions.len(),
            "a function id is outside its table"
        );
        VariableFunction {
            view: self,
            id,
            record: &self.functions[id.0 as usize],
        }
    }

    #[must_use]
    pub fn function_at(self, address: ImageAddress) -> Option<VariableFunction<'a>> {
        function_at(self.starts, address, |id| {
            self.function(VariableFunctionId(id)).contains(address)
        })
        .map(|id| self.function(VariableFunctionId(id)))
    }

    #[must_use]
    pub fn go_function(self, address: ImageAddress) -> Option<VariableFunction<'a>> {
        find(self.go_entries, address.get()).map(|id| self.function(VariableFunctionId(id)))
    }

    #[must_use]
    pub fn object_at_offset(self, offset: u64) -> Option<Object<'a>> {
        find(self.offsets, offset).map(|id| self.object(ObjectId(id)))
    }

    #[must_use]
    pub fn procedure(self, offset: u64) -> Option<Metadata<LocationListId>> {
        let found = self
            .procedures
            .binary_search_by_key(&offset, |procedure| procedure.offset.get())
            .ok()?;
        let procedure = self.procedures.get(found)?;
        Some(self.location(procedure.location_kind, procedure.location))
    }

    #[must_use]
    pub fn global(self, index: usize) -> Option<Object<'a>> {
        Some(self.global_entry(index)?.object)
    }

    #[must_use]
    pub fn global_entry(self, index: usize) -> Option<GlobalEntry<'a>> {
        let record = self.globals.get(index)?;
        Some(GlobalEntry {
            object: self.object(ObjectId(record.object.get())),
            qualified_name: self.strings.get(StrId(record.qualified_name.get())),
            linkage_name: some(record.linkage_name).map(|name| self.strings.get(StrId(name))),
            external: record.external != 0,
        })
    }

    #[must_use]
    pub const fn global_count(self) -> usize {
        self.globals.len()
    }

    #[must_use]
    pub fn globals(self) -> impl ExactSizeIterator<Item = Object<'a>> + 'a {
        self.globals
            .iter()
            .map(move |record| self.object(ObjectId(record.object.get())))
    }

    fn text(self, id: U32) -> Arc<str> {
        self.strings.get(StrId(id.get())).into()
    }

    fn resolution(self, ty: U32, malformed: bool) -> TypeResolution {
        if malformed {
            TypeResolution::Malformed(self.text(ty))
        } else {
            TypeResolution::Resolved(TypeId::new(ty.get()))
        }
    }

    fn location(self, kind: u8, value: U32) -> Metadata<LocationListId> {
        decode_location(self.strings, kind, value)
    }

    fn constant(self, id: U32) -> Option<ConstantValue> {
        let record = self.constants.get(id.get() as usize)?;
        let value = u128::from(record.low.get()) | (u128::from(record.high.get()) << 64);
        Some(match record.kind {
            constant_kinds::UNSIGNED => ConstantValue::Unsigned(value),
            constant_kinds::SIGNED => ConstantValue::Signed(value.cast_signed()),
            constant_kinds::FIXED => ConstantValue::Fixed(value),
            _ => ConstantValue::Bytes(self.constant_bytes.get(block(record)?)?.into()),
        })
    }

    fn ranges(self, ranges: Span<CodeRange>) -> &'a [CodeRange] {
        ranges.rows(self.ranges)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Object<'a> {
    view: VariableView<'a>,
    id: ObjectId,
    record: &'a ObjectRecord,
    scope: &'a ScopeRecord,
}

impl<'a> Object<'a> {
    #[must_use]
    pub const fn id(self) -> ObjectId {
        self.id
    }

    #[must_use]
    pub fn name(self) -> &'a str {
        self.view.strings.get(StrId(self.record.name.get()))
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
        self.record.declaration.get()
    }

    pub fn ranges(self) -> impl ExactSizeIterator<Item = AddressRange<ImageAddress>> + 'a {
        self.view
            .ranges(self.scope.ranges)
            .iter()
            .map(CodeRange::get)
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
        self.scope.lexical_depth.get()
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
        (self.record.flags & object_flags::TYPE_MALFORMED == 0)
            .then(|| TypeId::new(self.record.ty.get()))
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
            .then(|| LocationListId(self.record.value.get()))
    }

    #[must_use]
    pub fn frame_base(self) -> Metadata<LocationListId> {
        self.view
            .location(self.scope.frame_base_kind, self.scope.frame_base)
    }

    #[must_use]
    pub fn malformed(self) -> Option<Arc<str>> {
        (self.record.malformed.get() != NONE).then(|| self.view.text(self.record.malformed))
    }

    #[must_use]
    pub const fn debug_info_offset(self) -> Option<u64> {
        if self.record.flags & object_flags::OFFSET == 0 {
            None
        } else {
            Some(self.record.debug_info_offset.get())
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VariableFunction<'a> {
    view: VariableView<'a>,
    id: VariableFunctionId,
    record: &'a VariableFunctionRecord,
}

impl<'a> VariableFunction<'a> {
    #[must_use]
    pub const fn id(self) -> VariableFunctionId {
        self.id
    }

    #[must_use]
    pub fn contains(self, address: ImageAddress) -> bool {
        self.view
            .ranges(self.record.ranges)
            .iter()
            .any(|range| range.get().contains(address))
    }

    #[must_use]
    pub fn objects(self) -> impl ExactSizeIterator<Item = Object<'a>> + 'a {
        let view = self.view;
        self.record
            .objects
            .rows(self.view.function_objects)
            .iter()
            .map(move |item| view.object(ObjectId(item.value.get())))
    }

    #[must_use]
    pub fn name(self) -> Option<&'a str> {
        some(self.record.name).map(|name| self.view.strings.get(StrId(name)))
    }

    pub fn captures(self) -> Result<Vec<Capture>, Arc<str>> {
        if self.record.flags & function_flags::CAPTURES_MALFORMED != 0 {
            return Err(self.view.text(self.record.captures.first().into()));
        }

        Ok(self
            .record
            .captures
            .rows(self.view.captures)
            .iter()
            .map(|capture| Capture {
                name: self.view.text(capture.name),
                offset: capture.offset.get(),
                type_info: self.view.resolution(capture.ty, capture.malformed != 0),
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
                    language: language_of(record.language, record.other_language.get()),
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

fn block(record: &ConstantRecord) -> Option<std::ops::Range<usize>> {
    let first = usize::try_from(record.low.get()).ok()?;
    let length = usize::try_from(record.high.get()).ok()?;
    Some(first..first.checked_add(length)?)
}

pub(in crate::image) fn decode_location(
    strings: Strings<'_>,
    kind: u8,
    value: U32,
) -> Metadata<LocationListId> {
    match kind {
        value_kinds::LOCATION => Metadata::Value(LocationListId(value.get())),
        value_kinds::NO_LOCATION => Metadata::Absent(MetadataAbsence::NoLocation),
        value_kinds::NO_FRAME_BASE => Metadata::Absent(MetadataAbsence::NoFrameBase),
        value_kinds::NOT_APPLICABLE => Metadata::Absent(MetadataAbsence::NotApplicable),
        _ => Metadata::Malformed(strings.get(StrId(value.get())).into()),
    }
}

pub(in crate::image) fn valid_location(
    kind: u8,
    value: U32,
    lists: usize,
    strings: Strings<'_>,
) -> bool {
    match kind {
        value_kinds::LOCATION => (value.get() as usize) < lists,
        value_kinds::NO_LOCATION | value_kinds::NO_FRAME_BASE | value_kinds::NOT_APPLICABLE => {
            value.get() == 0
        }
        value_kinds::MALFORMED => strings.contains(StrId(value.get())),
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
    fn string(&self, id: U32) -> bool {
        self.strings.contains(StrId(id.get()))
    }

    fn optional_string(&self, id: U32) -> bool {
        id.get() == NONE || self.string(id)
    }

    const fn optional_type(&self, id: U32) -> bool {
        id.get() == NONE || (id.get() as usize) < self.types
    }

    const fn optional_instance(&self, id: U32) -> bool {
        id.get() == NONE || (id.get() as usize) < self.instances
    }

    fn resolution(&self, ty: U32, malformed: bool) -> bool {
        if malformed {
            self.string(ty)
        } else {
            (ty.get() as usize) < self.types
        }
    }

    fn location(&self, kind: u8, value: U32) -> bool {
        valid_location(kind, value, self.lists, self.strings)
    }
}

pub(in crate::image) fn validate(image: &Image) -> Result<(), String> {
    let view = VariableView::new(image);
    let bounds = Bounds {
        strings: view.strings,
        types: image.table::<crate::image::types::TypeRecord>().len(),
        instances: image
            .table::<crate::image::functions::InstanceRecord>()
            .len(),
        lists: image
            .table::<crate::image::locations::LocationListRecord>()
            .len(),
        files: image.table::<crate::image::lines::FileRecord>().len(),
    };

    validate_objects(view, &bounds)?;
    validate_functions(view, &bounds)?;
    validate_indexes(view, &bounds)
}

fn validate_objects(view: VariableView<'_>, bounds: &Bounds<'_>) -> Result<(), String> {
    if !view
        .ranges
        .iter()
        .all(|range| range.start.get() < range.end.get())
    {
        return Err("a scope's code is empty".into());
    }

    if !view.scopes.iter().all(|scope| {
        scope.ranges.within(view.ranges.len())
            && bounds.optional_instance(scope.instance)
            && bounds.optional_instance(scope.go_instance)
            && scope.frame_base_kind != value_kinds::CONSTANT
            && bounds.location(scope.frame_base_kind, scope.frame_base)
    }) {
        return Err("a scope is malformed".into());
    }

    if !view.constants.iter().all(|constant| match constant.kind {
        constant_kinds::UNSIGNED | constant_kinds::SIGNED | constant_kinds::FIXED => true,
        constant_kinds::BYTES => {
            block(constant).is_some_and(|block| block.end <= view.constant_bytes.len())
        }
        _ => false,
    }) {
        return Err("a constant is malformed".into());
    }

    if !view.objects.iter().all(|object| {
        bounds.string(object.name)
            && object.declaration.valid(bounds.files)
            && (object.scope.get() as usize) < view.scopes.len()
            && usize::from(object.kind) < VARIABLE_KINDS.len()
            && object.flags & !object_flags::ALL == 0
            && bounds.resolution(object.ty, object.flags & object_flags::TYPE_MALFORMED != 0)
            && bounds.optional_type(object.escaped)
            && bounds.optional_type(object.coroutine)
            && bounds.optional_string(object.malformed)
            && (object.flags & object_flags::OFFSET != 0 || object.debug_info_offset.get() == 0)
            && (object.flags & object_flags::GO_DECLARED == 0 || object.declaration.get().is_some())
            && match object.value_kind {
                value_kinds::CONSTANT => (object.value.get() as usize) < view.constants.len(),
                kind => bounds.location(kind, object.value),
            }
    }) {
        return Err("a data object is malformed".into());
    }

    Ok(())
}

fn validate_functions(view: VariableView<'_>, bounds: &Bounds<'_>) -> Result<(), String> {
    if !view.captures.iter().all(|capture| {
        bounds.string(capture.name)
            && capture.malformed <= 1
            && bounds.resolution(capture.ty, capture.malformed != 0)
    }) {
        return Err("a capture is malformed".into());
    }

    let objects = view.objects.len();

    if !view
        .function_objects
        .iter()
        .all(|item| (item.value.get() as usize) < objects)
    {
        return Err("a list names no data object".into());
    }

    if !view.globals.iter().all(|global| {
        (global.object.get() as usize) < objects
            && bounds.string(global.qualified_name)
            && bounds.optional_string(global.linkage_name)
            && global.external <= 1
    }) {
        return Err("a global is malformed".into());
    }

    if !view.functions.iter().all(|function| {
        function.ranges.within(view.ranges.len())
            && function.objects.within(view.function_objects.len())
            && bounds.optional_string(function.name)
            && function.flags & !function_flags::ALL == 0
            && if function.flags & function_flags::CAPTURES_MALFORMED == 0 {
                function.captures.within(view.captures.len())
            } else {
                bounds.string(function.captures.first().into()) && function.captures.count() == 0
            }
            && match function.returns {
                returns::UNKNOWN | returns::GO_REGISTERS => {
                    function.returned_name.get() == NONE
                        && function.returned_type.get() == NONE
                        && function.language == 0
                        && function.other_language.get() == 0
                        && function.flags
                            & (function_flags::RETURNED_MALFORMED | function_flags::REWRITTEN)
                            == 0
                }
                returns::SYSTEM_V | returns::AAPCS64 => {
                    bounds.string(function.returned_name)
                        && bounds.resolution(
                            function.returned_type,
                            function.flags & function_flags::RETURNED_MALFORMED != 0,
                        )
                        && valid_language(function.language, function.other_language.get())
                }
                _ => false,
            }
    }) {
        return Err("a function's variables are malformed".into());
    }

    Ok(())
}

fn validate_indexes(view: VariableView<'_>, bounds: &Bounds<'_>) -> Result<(), String> {
    let functions = view.functions.len();
    let mut prefix_max_end = 0;
    let mut previous = None;

    for start in view.starts {
        prefix_max_end = prefix_max_end.max(start.end.get());
        let key = (start.start.get(), start.function.get());
        if start.start.get() >= start.end.get()
            || start.prefix_max_end.get() != prefix_max_end
            || (start.function.get() as usize) >= functions
            || previous.is_some_and(|previous| previous > key)
        {
            return Err("the function starts are malformed".into());
        }

        previous = Some(key);
    }

    let keyed = |index: &[Keyed], length: usize| {
        index.is_sorted_by(|earlier, later| earlier.key.get() < later.key.get())
            && index
                .iter()
                .all(|entry| (entry.value.get() as usize) < length)
    };

    if !keyed(view.go_entries, functions) || !keyed(view.offsets, view.objects.len()) {
        return Err("an index of variables is malformed".into());
    }

    if !view
        .procedures
        .is_sorted_by(|earlier, later| earlier.offset.get() < later.offset.get())
        || !view.procedures.iter().all(|procedure| {
            procedure.location_kind != value_kinds::CONSTANT
                && bounds.location(procedure.location_kind, procedure.location)
        })
    {
        return Err("a DWARF procedure is malformed".into());
    }

    Ok(())
}
