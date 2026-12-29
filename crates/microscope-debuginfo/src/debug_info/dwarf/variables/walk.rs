use super::{
    Arc, Capture, CodeInstanceId, DW_AT_GO_CLOSURE_OFFSET, DataObject, DieKey, DieWalk, DwarfError,
    DwarfSet, Files, Function, HashMap, HashMapExt, ImageAddress, IntoParallelRefMutIterator,
    Locals, Metadata, MetadataAbsence, Names, Paged, ParallelIterator, PoisonError, Reader,
    RustScope, Scope, SourceLanguage, SourceLocation, TypeArenaBuilder, TypeId, TypeResolution,
    Units, VariableKind, WalkContext, Walked, abi_returns, copy_data_object_value, copy_name,
    copy_optional_location, data_object_scope_ranges, debug_info_offset, declaration_with_origins,
    declared_file, dedup, die, die_code_ranges, die_reference, fused_block_ranges, identity,
    is_type_scope, origin_chain, returns, row, source_language, strict_flag, string_with_origins,
    type_with_origins, types, unit_at, unit_dwarf, unit_producer, visibility,
};

#[expect(
    clippy::struct_excessive_bools,
    reason = "per-unit language flags cached once before walking every DIE in the unit"
)]
#[derive(Clone, Copy)]
struct UnitFlags {
    go: bool,
    fortran: bool,
    d: bool,
    nim: bool,
    ada: bool,
    rust: bool,
    go_registers: bool,
    native_abi: bool,
    language: SourceLanguage,
}

impl UnitFlags {
    fn for_unit<'data>(
        cx: &WalkContext<'_, 'data>,
        unit_index: usize,
        unit: &gimli::Unit<Reader<'data>>,
        types: &TypeArenaBuilder<'_, 'data>,
    ) -> std::result::Result<Self, DwarfError> {
        #[expect(
            clippy::indexing_slicing,
            reason = "`languages` holds one language for each of `units`"
        )]
        let unit_language = cx.languages[unit_index];

        let go = unit_language == Some(gimli::DW_LANG_Go);
        let fortran = source_language(unit_language, None) == SourceLanguage::Fortran;
        let d = unit_language == Some(gimli::DW_LANG_D);
        let nim = types.produced_language(unit_index) == Some(SourceLanguage::Nim);
        let ada = source_language(unit_language, None) == SourceLanguage::Ada;
        let rust = unit_language == Some(gimli::DW_LANG_Rust);

        let go_registers =
            go && matches!(
                cx.target.architecture,
                microscope_core::Architecture::X86_64 | microscope_core::Architecture::Aarch64
            ) && unit_producer(cx.dwarf, unit)?.is_some_and(|producer| {
                producer
                    .split_once(';')
                    .is_some_and(|(_, flags)| flags.split_whitespace().any(|flag| flag == "regabi"))
            });

        let language = source_language(unit_language, types.produced_language(unit_index));
        let native_abi = matches!(
            cx.target.architecture,
            microscope_core::Architecture::X86_64 | microscope_core::Architecture::Aarch64
        ) && matches!(
            language,
            SourceLanguage::C
                | SourceLanguage::Cpp
                | SourceLanguage::Rust
                | SourceLanguage::Zig
                | SourceLanguage::Nim
                | SourceLanguage::Odin
                | SourceLanguage::Fortran
                | SourceLanguage::D
                | SourceLanguage::Ada
        );

        Ok(Self {
            go,
            fortran,
            d,
            nim,
            ada,
            rust,
            go_registers,
            native_abi,
            language,
        })
    }
}

struct UnitWalker<'a, 'b, 'c, 'data> {
    cx: &'a WalkContext<'a, 'data>,
    unit_index: usize,
    unit: &'a gimli::Unit<Reader<'data>>,
    flags: UnitFlags,
    fused_blocks: HashMap<usize, Vec<microscope_core::AddressRange<ImageAddress>>>,
    walked: &'b mut Walked,
    types: &'b mut TypeArenaBuilder<'c, 'data>,
    files: &'b mut Files,
    declared_files: &'b mut die::DeclaredFiles,
}

impl<'data> UnitWalker<'_, '_, '_, 'data> {
    fn subprogram_go_name(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> Option<Arc<str>> {
        if !self.flags.go {
            return None;
        }
        let units = &self.cx.catalog.units;
        origin_chain(units, self.unit_index, entry)
            .ok()
            .and_then(|chain| {
                string_with_origins(
                    self.cx.dwarf,
                    units,
                    self.unit,
                    entry,
                    &chain,
                    gimli::DW_AT_name,
                )
                .ok()
            })
            .flatten()
    }

    fn subprogram_returns(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        defined: bool,
    ) -> Option<returns::ReturnConvention> {
        if !defined {
            return None;
        }
        if self.flags.go_registers {
            return Some(returns::ReturnConvention::GoRegisters);
        }
        if self.flags.native_abi {
            return abi_returns(
                self.cx.dwarf,
                &self.cx.catalog.units,
                self.unit_index,
                self.unit,
                entry,
                self.flags.language,
                self.cx.target.calling_convention(),
                self.types,
            );
        }
        None
    }

    fn enter_subprogram(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> std::result::Result<Scope, DwarfError> {
        let units = &self.cx.catalog.units;
        let defined = strict_flag(entry, gimli::DW_AT_declaration) == Ok(false);

        if defined {
            self.types
                .reach(self.unit_index, entry.attr_value(gimli::DW_AT_type));
        }

        let ranges = die_code_ranges(self.cx.dwarf, self.unit, entry, &self.cx.catalog.code)
            .map(Arc::<[_]>::from)?;
        let key = DieKey {
            unit: self.unit_index,
            offset: entry.offset().0,
        };

        if self.flags.rust
            && defined
            && !ranges.is_empty()
            && let Some(instance) = self.cx.instance_ids.get(&key)
        {
            let generics = self.types.function_generics(key);
            if !generics.is_empty() {
                self.walked
                    .function_generics
                    .insert(*instance, Arc::from(generics));
            }
        }

        let function = self.walked.functions.len();

        if self.flags.go && defined {
            let entry_address = entry
                .attr_value(gimli::DW_AT_low_pc)
                .map(|value| unit_dwarf(self.cx.dwarf, self.unit).attr_address(self.unit, value))
                .transpose()?
                .flatten()
                .map(ImageAddress::new)
                .filter(|address| ranges.iter().any(|range| range.contains(*address)));
            if let Some(address) = entry_address {
                self.walked
                    .go_function_entries
                    .push((address, row(function)));
            }
        }

        let name = self.subprogram_go_name(entry);
        let returns = self.subprogram_returns(entry, defined);
        self.walked.functions.push(Function {
            ranges: Arc::clone(&ranges),
            objects: Vec::new(),
            name,
            captures: Ok(Vec::new()),
            returns,
        });
        let frame_base = copy_optional_location(
            self.cx.dwarf,
            &mut self
                .types
                .pool
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            self.unit_index,
            self.unit,
            entry.attr_value(gimli::DW_AT_frame_base),
            MetadataAbsence::NoFrameBase,
        );
        self.walked.calls.function(
            self.cx.dwarf,
            units,
            self.unit_index,
            entry,
            &ranges,
            frame_base.clone(),
        );

        Ok(Scope {
            ranges,
            lexical_depth: 0,
            frame_base,
            routine: true,
            function,
            instance: None,
            code_instance: self.cx.instance_ids.get(&key).copied(),
            go_file: if self.flags.go {
                declared_file(self.cx.dwarf, units, self.unit_index, entry, self.files)
            } else {
                None
            },
            malformed: None,
            defined,
            rust: self.flags.rust.then(|| {
                RustScope::routine(self.cx.dwarf, units, self.unit_index, self.unit, entry)
            }),
            awaitee: None,
        })
    }

    fn enter_lexical_block(
        &self,
        parent: &Scope,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> Scope {
        let own = self.fused_blocks.get(&entry.offset().0).map_or_else(
            || die_code_ranges(self.cx.dwarf, self.unit, entry, &self.cx.catalog.code),
            |fused| Ok(fused.clone()),
        );
        let (ranges, malformed) = match own.map(Arc::<[_]>::from) {
            Ok(ranges) if !ranges.is_empty() => (ranges, None),
            Ok(_) => (Arc::clone(&parent.ranges), None),
            Err(error) => (Arc::clone(&parent.ranges), Some(error.to_string().into())),
        };

        Scope {
            ranges,
            lexical_depth: parent.lexical_depth.saturating_add(1),
            frame_base: parent.frame_base.clone(),
            routine: parent.routine,
            function: parent.function,
            instance: parent.instance,
            code_instance: parent.code_instance,
            go_file: parent.go_file,
            rust: parent.rust.map(|_| RustScope::Other),
            awaitee: if parent.rust.is_some() {
                origin_awaitee(
                    self.cx.dwarf,
                    &self.cx.catalog.units,
                    self.unit_index,
                    entry,
                )
                .or(parent.awaitee)
            } else {
                None
            },
            malformed: malformed.or_else(|| parent.malformed.clone()),
            defined: parent.defined,
        }
    }

    fn enter_inlined_subroutine(
        &mut self,
        parent: &Scope,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> Scope {
        let units = &self.cx.catalog.units;
        let instance = self
            .cx
            .instance_ids
            .get(&DieKey {
                unit: self.unit_index,
                offset: entry.offset().0,
            })
            .copied();
        let (ranges, malformed) =
            match die_code_ranges(self.cx.dwarf, self.unit, entry, &self.cx.catalog.code)
                .map(Arc::<[_]>::from)
            {
                Ok(ranges) if ranges.is_empty() => (
                    Vec::new().into(),
                    Some(Arc::from("inlined subroutine has no address ranges")),
                ),
                Ok(_) if instance.is_none() => (
                    Vec::new().into(),
                    Some(Arc::from("inlined subroutine has no code instance")),
                ),
                Ok(ranges) => (ranges, None),
                Err(error) => (Vec::new().into(), Some(error.to_string().into())),
            };

        Scope {
            ranges,
            lexical_depth: parent.lexical_depth.saturating_add(1),
            frame_base: parent.frame_base.clone(),
            routine: true,
            function: parent.function,
            instance,
            code_instance: instance,
            go_file: if self.flags.go {
                declared_file(self.cx.dwarf, units, self.unit_index, entry, self.files)
            } else {
                None
            },
            rust: parent.rust.map(|_| {
                RustScope::routine(self.cx.dwarf, units, self.unit_index, self.unit, entry)
            }),
            awaitee: None,
            malformed: malformed.or_else(|| parent.malformed.clone()),
            defined: parent.defined,
        }
    }

    fn enter_scope(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        parent: Option<&Scope>,
    ) -> std::result::Result<Option<Scope>, DwarfError> {
        let scope = match entry.tag() {
            gimli::DW_TAG_subprogram => Some(self.enter_subprogram(entry)?),
            gimli::DW_TAG_lexical_block => {
                parent.map(|parent| self.enter_lexical_block(parent, entry))
            }
            gimli::DW_TAG_inlined_subroutine => {
                parent.map(|parent| self.enter_inlined_subroutine(parent, entry))
            }
            tag if is_type_scope(tag) => None,
            _ => parent.cloned(),
        };

        if entry.tag() != gimli::DW_TAG_subprogram
            && parent.is_some_and(|parent| parent.ranges.is_empty())
        {
            return Ok(scope.map(|mut scope| {
                scope.ranges = Vec::new().into();
                scope
            }));
        }
        Ok(scope)
    }

    fn record_aux_entries(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        parent: Option<&Scope>,
        depth: usize,
    ) {
        let units = &self.cx.catalog.units;
        match entry.tag() {
            gimli::DW_TAG_call_site | gimli::DW_TAG_GNU_call_site => {
                if let Some(parent) = parent.filter(|parent| parent.defined) {
                    self.walked.calls.site(
                        self.cx.dwarf,
                        &mut self
                            .types
                            .pool
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner),
                        units,
                        self.unit_index,
                        entry,
                        parent.function,
                        depth,
                    );
                }
            }
            gimli::DW_TAG_call_site_parameter | gimli::DW_TAG_GNU_call_site_parameter => {
                self.walked.calls.parameter(
                    self.cx.dwarf,
                    &mut self
                        .types
                        .pool
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                    units,
                    self.unit_index,
                    entry,
                    depth,
                );
            }
            gimli::DW_TAG_dwarf_procedure => {
                if let Some(offset) = debug_info_offset(units, self.unit_index, entry) {
                    let location = copy_optional_location(
                        self.cx.dwarf,
                        &mut self
                            .types
                            .pool
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner),
                        self.unit_index,
                        self.unit,
                        entry.attr_value(gimli::DW_AT_location),
                        MetadataAbsence::NoLocation,
                    );
                    self.walked.procedures.push((offset, location));
                }
            }
            _ => {}
        }

        if depth == 1
            && entry.tag() == gimli::DW_TAG_variable
            && let Some((address, ty)) =
                rust_vtable(self.cx.dwarf, self.unit_index, self.unit, entry, self.types)
        {
            self.walked.vtables.push((address, ty));
        }

        if depth == 1
            && types::is_type_die_tag(entry.tag())
            && identity::go_runtime_type(entry).is_some()
        {
            self.types.resolve(DieKey {
                unit: self.unit_index,
                offset: entry.offset().0,
            });
        }
    }

    fn record_go_closure_capture(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        parent: Option<&Scope>,
    ) {
        if entry.tag() != gimli::DW_TAG_variable {
            return;
        }
        let Some(scope) = parent.filter(|scope| scope.routine) else {
            return;
        };
        let Some(offset) = entry.attr_value(DW_AT_GO_CLOSURE_OFFSET) else {
            return;
        };

        let (type_unit, type_value) = type_with_origins(self.unit_index, entry, &[]);
        let capture = match (
            offset.udata_value(),
            copy_name(self.cx.dwarf, self.unit, entry),
        ) {
            (Some(offset), Ok(Some(name))) => Ok(Capture {
                name,
                offset,
                type_info: self.types.variable_type(type_unit, type_value),
            }),
            _ => Err(Arc::from("a closure's captured variable is malformed")),
        };

        #[expect(
            clippy::indexing_slicing,
            reason = "a scope's function is the index the walk pushed it at"
        )]
        let captures = &mut self.walked.functions[scope.function].captures;

        match capture {
            Ok(capture) => {
                if let Ok(captures) = captures {
                    captures.push(capture);
                }
            }
            Err(reason) => *captures = Err(reason),
        }
    }

    fn record_left_out_parameter(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        owning_scope: Option<&Scope>,
    ) {
        let Some(instance) = owning_scope.and_then(|scope| scope.code_instance) else {
            return;
        };
        let units = &self.cx.catalog.units;
        let chain = origin_chain(units, self.unit_index, entry).unwrap_or_default();
        let named = matches!(
            string_with_origins(
                self.cx.dwarf,
                units,
                self.unit,
                entry,
                &chain,
                gimli::DW_AT_name,
            ),
            Ok(Some(_))
        );
        let (type_unit, type_value) = type_with_origins(self.unit_index, entry, &chain);
        if !named
            && let TypeResolution::Resolved(ty) = self.types.variable_type(type_unit, type_value)
        {
            self.walked.unnamed_parameters.push((instance, ty, None));
        }
    }

    fn resolve_variable_declaration(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        chain: &[(usize, gimli::DebuggingInformationEntry<Reader<'data>>)],
        scope: &Scope,
    ) -> std::result::Result<Option<SourceLocation>, DwarfError> {
        die::declaration_remembering_files(
            self.cx.dwarf,
            &self.cx.catalog.units,
            self.unit,
            entry,
            chain,
            self.files,
            self.declared_files,
        )
        .map(|declaration| {
            declaration.or_else(|| {
                let line = entry
                    .attr(gimli::DW_AT_decl_line)
                    .and_then(gimli::Attribute::udata_value)
                    .and_then(microscope_core::LineNumber::new)?;
                Some(SourceLocation {
                    file: scope.go_file?,
                    line,
                    column: None,
                })
            })
        })
    }

    fn record_variable(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        parent: Option<&Scope>,
        scopes: &mut [Option<Scope>],
    ) -> std::result::Result<(), DwarfError> {
        let Some(kind) = (match entry.tag() {
            gimli::DW_TAG_variable => Some(VariableKind::Local),
            gimli::DW_TAG_formal_parameter => Some(VariableKind::Parameter),
            _ => None,
        }) else {
            return Ok(());
        };

        let owning_scope = parent.filter(|scope| {
            !scope.ranges.is_empty() && (kind == VariableKind::Local || scope.routine)
        });
        let units = &self.cx.catalog.units;

        if self.cx.locals == Locals::LeftOut {
            if kind == VariableKind::Parameter {
                self.record_left_out_parameter(entry, owning_scope);
            }
            return Ok(());
        }

        let Some(scope) = owning_scope else {
            if parent.is_some_and(|scope| scope.defined) {
                self.types
                    .reach(self.unit_index, entry.attr_value(gimli::DW_AT_type));
            }
            return Ok(());
        };

        let (chain, chain_error) = match origin_chain(units, self.unit_index, entry) {
            Ok(chain) => (chain, None),
            Err(error) => (Vec::new(), Some(Arc::from(error.to_string()))),
        };

        let kind = resolve_go_result_kind(kind, self.flags.go, entry, &chain);
        let (name, name_error, nameless) =
            resolve_variable_name(self.cx.dwarf, units, self.unit, entry, &chain, kind);

        // Go 1.26 describes a result twice when a deferred function changes it.
        if self.flags.go && kind == VariableKind::Result && self.has_result(scope, &name) {
            return Ok(());
        }

        self.walked.order = self.walked.order.checked_add(1).ok_or_else(|| {
            DwarfError::MalformedVariable("data-object DIE order overflows".into())
        })?;
        let declaration = self.resolve_variable_declaration(entry, &chain, scope);
        let (ranges, scope_error) = data_object_scope_ranges(scope, entry);
        let go_declaration = match (self.flags.go, kind, &declaration) {
            (true, VariableKind::Local, Ok(Some(declared))) => {
                Some(Box::new(visibility::GoDeclaration {
                    location: declared.clone(),
                    instance: scope.code_instance,
                }))
            }
            _ => None,
        };

        let (type_unit, type_value) = type_with_origins(self.unit_index, entry, &chain);
        let type_info = self.types.variable_type(type_unit, type_value);
        let (name, type_info, escaped) =
            unwrap_go_heap_escape(self.flags.go, name, type_info, self.types);

        let rust_unnamed =
            scope.rust.is_some() && kind == VariableKind::Parameter && name_error.is_some();
        let declared_line = declaration
            .as_ref()
            .ok()
            .and_then(|declared| declared.as_ref().map(|declared| declared.line));
        let (name, compilers, hidden) = classify_variable_visibility(
            self.flags,
            scope,
            entry,
            kind,
            name,
            nameless,
            rust_unnamed,
            declared_line,
        );

        if scope.rust.is_some()
            && &*name == "__awaitee"
            && let Some(Some(enclosing)) = scopes.last_mut()
        {
            enclosing.awaitee = declared_line;
        }
        if kind == VariableKind::Parameter
            && name_error.is_some()
            && let (Some(instance), TypeResolution::Resolved(ty)) =
                (scope.code_instance, &type_info)
        {
            self.walked
                .unnamed_parameters
                .push((instance, *ty, Some(self.walked.objects.len())));
        }

        self.push_data_object(
            entry,
            scope,
            kind,
            name,
            declaration,
            ranges,
            go_declaration,
            type_info,
            escaped,
            hidden,
            scope_error,
            chain_error,
            name_error.filter(|_| !rust_unnamed && !compilers),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "constructs and records one resolved DataObject entry with all pre-decoded attributes"
    )]
    fn push_data_object(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        scope: &Scope,
        kind: VariableKind,
        name: Arc<str>,
        declaration: std::result::Result<Option<SourceLocation>, DwarfError>,
        ranges: Arc<[microscope_core::AddressRange<ImageAddress>]>,
        go_declaration: Option<Box<visibility::GoDeclaration>>,
        type_info: TypeResolution,
        escaped: Option<TypeId>,
        hidden: bool,
        scope_error: Option<Arc<str>>,
        chain_error: Option<Arc<str>>,
        name_error: Option<Arc<str>>,
    ) -> std::result::Result<(), DwarfError> {
        let units = &self.cx.catalog.units;
        self.types
            .budget
            .charge("data objects", size_of::<DataObject>())?;

        #[expect(
            clippy::indexing_slicing,
            reason = "a scope's function is the index the walk pushed it at"
        )]
        let owner = &mut self.walked.functions[scope.function];
        owner.objects.push(row(self.walked.objects.len()));
        self.walked.objects.push(DataObject {
            debug_info_offset: debug_info_offset(units, self.unit_index, entry),
            kind,
            name: self.walked.names.intern(name),
            declaration: declaration.as_ref().ok().cloned().flatten(),
            ranges,
            go_declaration,
            instance: scope.instance,
            lexical_depth: scope.lexical_depth,
            order: self.walked.order,
            type_info,
            escaped,
            hidden,
            coroutine: None,
            value: copy_data_object_value(
                self.cx.dwarf,
                &mut self
                    .types
                    .pool
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
                self.unit_index,
                self.unit,
                entry,
            ),
            frame_base: scope.frame_base.clone(),
            malformed: declaration
                .err()
                .map(|error| error.to_string().into())
                .or(scope_error)
                .or_else(|| scope.malformed.clone())
                .or(chain_error)
                .or(name_error),
        });
        Ok(())
    }

    fn has_result(&self, scope: &Scope, name: &str) -> bool {
        let Some(owner) = self.walked.functions.get(scope.function) else {
            return false;
        };

        owner
            .objects
            .iter()
            .filter_map(|row| self.walked.objects.get(*row as usize))
            .any(|object| {
                object.kind == VariableKind::Result
                    && object.instance == scope.instance
                    && *object.name == *name
            })
    }

    fn flush_abstract(&mut self, routine: &ConcreteRoutine) -> std::result::Result<(), DwarfError> {
        add_abstract_only_variables(
            self.cx.dwarf,
            &self.cx.catalog.units,
            routine,
            &mut AbstractTargets {
                objects: &mut self.walked.objects,
                functions: &mut self.walked.functions,
                order: &mut self.walked.order,
                names: &mut self.walked.names,
                types: self.types,
                files: self.files,
                bodies: &mut self.walked.abstract_bodies,
                locals: self.cx.locals,
                go: self.flags.go,
            },
        )
    }
}

fn resolve_go_result_kind<'data>(
    kind: VariableKind,
    go: bool,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    chain: &[(usize, gimli::DebuggingInformationEntry<Reader<'data>>)],
) -> VariableKind {
    if kind == VariableKind::Parameter
        && go
        && entry
            .attr_value(gimli::DW_AT_variable_parameter)
            .or_else(|| {
                chain
                    .iter()
                    .find_map(|(_, origin)| origin.attr_value(gimli::DW_AT_variable_parameter))
            })
            .is_some_and(|value| {
                matches!(value, gimli::AttributeValue::Flag(true)) || value.udata_value() == Some(1)
            })
    {
        VariableKind::Result
    } else {
        kind
    }
}

fn resolve_variable_name<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    chain: &[(usize, gimli::DebuggingInformationEntry<Reader<'data>>)],
    kind: VariableKind,
) -> (Arc<str>, Option<Arc<str>>, bool) {
    let object_name = match kind {
        VariableKind::Parameter => "parameter",
        VariableKind::Result | VariableKind::Returned => "result",
        VariableKind::Local
        | VariableKind::Captured
        | VariableKind::Module
        | VariableKind::Unnamed => "variable",
        VariableKind::Global => "global",
    };

    match string_with_origins(dwarf, units, unit, entry, chain, gimli::DW_AT_name) {
        Ok(Some(name)) => (name, None, false),
        Ok(None) => (
            format!("<anonymous {object_name} at {:#x}>", entry.offset().0).into(),
            Some(Arc::from(format!("{object_name} has no name"))),
            true,
        ),
        Err(error) => (
            format!("<malformed {object_name} at {:#x}>", entry.offset().0).into(),
            Some(error.to_string().into()),
            false,
        ),
    }
}

fn unwrap_go_heap_escape(
    go: bool,
    name: Arc<str>,
    type_info: TypeResolution,
    types: &TypeArenaBuilder<'_, '_>,
) -> (Arc<str>, TypeResolution, Option<TypeId>) {
    let (true, Some(variable)) = (go, name.strip_prefix('&')) else {
        return (name, type_info, None);
    };
    let variable = Arc::from(variable);
    match type_info {
        TypeResolution::Resolved(pointer) => match types.pointee(pointer) {
            Some(target) => (variable, TypeResolution::Resolved(target), Some(pointer)),
            None => (
                variable,
                TypeResolution::Malformed(
                    "a variable Go moved to the heap is not described by a pointer".into(),
                ),
                None,
            ),
        },
        malformed @ TypeResolution::Malformed(_) => (variable, malformed, None),
    }
}

fn go_compilers(name: &str) -> bool {
    name.starts_with(['.', '#'])
}

#[expect(
    clippy::too_many_arguments,
    reason = "classifies compiler-generated/hidden status from language flags, scope, DIE, and declaration line"
)]
fn classify_variable_visibility(
    flags: UnitFlags,
    scope: &Scope,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    kind: VariableKind,
    name: Arc<str>,
    nameless: bool,
    rust_unnamed: bool,
    declared_line: Option<microscope_core::LineNumber>,
) -> (Arc<str>, bool, bool) {
    let compilers = (nameless && strict_flag(entry, gimli::DW_AT_artificial) == Ok(true))
        || (flags.go && go_compilers(&name))
        || (flags.fortran && !name.starts_with(|c: char| c.is_ascii_alphabetic()))
        || (flags.d && name.starts_with("__"))
        || (flags.nim && (name.ends_with('_') || name.contains("__")))
        || (flags.ada && name.contains(|c: char| c.is_ascii_uppercase()));
    let written = flags
        .nim
        .then(|| nim_name(&name, kind).map(Arc::<str>::from))
        .flatten()
        .filter(|_| !compilers);
    let name = written.unwrap_or(name);
    let hidden = compilers
        || (scope.rust.is_some()
            && (rust_temporary(&name, rust_unnamed)
                || (scope.rust == Some(RustScope::AsyncCaptures) && kind == VariableKind::Local)
                || (&*name == "result"
                    && declared_line.is_some()
                    && declared_line == scope.awaitee)));
    (name, compilers, hidden)
}

pub(super) fn walk_unit<'data>(
    cx: &WalkContext<'_, 'data>,
    unit_index: usize,
    walked: &mut Walked,
    types: &mut TypeArenaBuilder<'_, 'data>,
    files: &mut Files,
    declared_files: &mut die::DeclaredFiles,
) -> std::result::Result<(), DwarfError> {
    let units = &cx.catalog.units;
    let unit = unit_at(units, unit_index);

    walked.calls.begin_unit();
    let flags = UnitFlags::for_unit(cx, unit_index, unit, types)?;
    let fused_blocks = if flags.go {
        fused_block_ranges(cx.dwarf, unit, &cx.catalog.code)?
    } else {
        HashMap::new()
    };

    let mut state = UnitWalker {
        cx,
        unit_index,
        unit,
        flags,
        fused_blocks,
        walked,
        types,
        files,
        declared_files,
    };

    let mut walk = DieWalk::new(unit)?;
    let mut scopes = Vec::<Option<Scope>>::new();
    let mut concrete = Vec::<ConcreteRoutine>::new();

    while let Some(die) = walk.next()? {
        let depth = usize::try_from(die.depth).map_err(|_| DwarfError::InvalidEntryDepth)?;
        scopes.truncate(depth);
        while let Some(routine) = concrete.pop_if(|routine| routine.depth >= depth) {
            state.flush_abstract(&routine)?;
        }

        if !main_walk_reads(die.tag, depth) {
            let scope = if is_type_scope(die.tag) {
                None
            } else {
                scopes.last().and_then(Clone::clone)
            };
            scopes.push(scope);
            continue;
        }

        let entry = walk.decode()?;
        let parent = scopes.last().and_then(Clone::clone);

        if let Some(routine) = concrete.last_mut()
            && matches!(
                entry.tag(),
                gimli::DW_TAG_variable | gimli::DW_TAG_formal_parameter
            )
            && let Some(origin) = die_reference(
                entry.attr_value(gimli::DW_AT_abstract_origin),
                unit_index,
                units,
            )?
        {
            routine.covered.insert(origin);
        }

        let scope = state.enter_scope(entry, parent.as_ref())?;

        if matches!(
            entry.tag(),
            gimli::DW_TAG_subprogram
                | gimli::DW_TAG_inlined_subroutine
                | gimli::DW_TAG_lexical_block
        ) && let Some(routine) = scope.as_ref().filter(|scope| !scope.ranges.is_empty())
            && let Some(origin) = die_reference(
                entry.attr_value(gimli::DW_AT_abstract_origin),
                unit_index,
                units,
            )?
        {
            concrete.push(ConcreteRoutine {
                depth,
                origin,
                scope: routine.clone(),
                covered: std::collections::HashSet::new(),
            });
        }

        state.record_aux_entries(entry, parent.as_ref(), depth);
        state.record_go_closure_capture(entry, parent.as_ref());
        state.record_variable(entry, parent.as_ref(), &mut scopes)?;

        scopes.push(scope);
    }

    while let Some(routine) = concrete.pop() {
        state.flush_abstract(&routine)?;
    }

    Ok(())
}

pub(super) fn remap_catalog(
    remap: &dedup::Remap,
    objects: &mut Paged<DataObject>,
    functions: &mut [Function],
) {
    objects
        .pages_mut()
        .par_iter_mut()
        .flatten()
        .for_each(|object| {
            remap.resolution(&mut object.type_info);
            for ty in [&mut object.escaped, &mut object.coroutine]
                .into_iter()
                .flatten()
            {
                *ty = remap.id(*ty);
            }
        });

    for function in functions {
        if let Ok(captures) = &mut function.captures {
            for capture in captures {
                remap.resolution(&mut capture.type_info);
            }
        }

        if let Some(
            returns::ReturnConvention::SystemV(convention)
            | returns::ReturnConvention::Aapcs64(convention),
        ) = &mut function.returns
        {
            remap.resolution(&mut convention.ty);
        }
    }
}

struct ConcreteRoutine {
    depth: usize,
    origin: DieKey,
    scope: Scope,
    covered: std::collections::HashSet<DieKey>,
}

struct AbstractTargets<'a, 'data, 'units> {
    objects: &'a mut Paged<DataObject>,
    functions: &'a mut Vec<Function>,
    order: &'a mut u64,
    names: &'a mut Names,
    types: &'a mut TypeArenaBuilder<'units, 'data>,
    files: &'a mut Files,

    bodies: &'a mut Vec<(CodeInstanceId, TypeId)>,
    locals: Locals,
    go: bool,
}

fn add_abstract_only_variables<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    routine: &ConcreteRoutine,
    targets: &mut AbstractTargets<'_, 'data, '_>,
) -> std::result::Result<(), DwarfError> {
    let Some(unit) = units.get(routine.origin.unit) else {
        return Ok(());
    };

    let mut tree = unit.entries_tree(Some(gimli::UnitOffset(routine.origin.offset)))?;
    let mut children = tree.root()?.children();
    let mut awaitee = routine.scope.awaitee;

    while let Some(child) = children.next()? {
        let entry = child.entry();
        let key = DieKey {
            unit: routine.origin.unit,
            offset: entry.offset().0,
        };

        let kind = match entry.tag() {
            gimli::DW_TAG_variable => VariableKind::Local,
            gimli::DW_TAG_formal_parameter => VariableKind::Parameter,
            _ => continue,
        };

        if routine.covered.contains(&key) {
            continue;
        }

        let Some(name) = string_attribute_of(dwarf, unit, entry)? else {
            if kind == VariableKind::Parameter
                && routine.scope.rust.is_some()
                && let Some(instance) = routine.scope.code_instance
                && let TypeResolution::Resolved(ty) = targets
                    .types
                    .variable_type(routine.origin.unit, entry.attr_value(gimli::DW_AT_type))
            {
                targets.bodies.push((instance, ty));
            }

            continue;
        };

        if targets.locals == Locals::LeftOut {
            continue;
        }

        let declaration = declaration_with_origins(dwarf, units, unit, entry, &[], targets.files)
            .ok()
            .flatten();
        let declared_line = declaration.as_ref().map(|declared| declared.line);

        if &*name == "__awaitee" {
            awaitee = declared_line;
        }

        let type_info = targets
            .types
            .variable_type(routine.origin.unit, entry.attr_value(gimli::DW_AT_type));
        *targets.order = targets.order.checked_add(1).ok_or_else(|| {
            DwarfError::MalformedVariable("data-object DIE order overflows".into())
        })?;
        let hidden = (targets.go && go_compilers(&name))
            || (routine.scope.rust.is_some()
                && (rust_temporary(&name, false)
                    || (routine.scope.rust == Some(RustScope::AsyncCaptures)
                        && kind == VariableKind::Local)
                    || (&*name == "result"
                        && declared_line.is_some()
                        && declared_line == awaitee)));
        targets
            .types
            .budget
            .charge("data objects", size_of::<DataObject>())?;

        #[expect(
            clippy::indexing_slicing,
            reason = "a scope's function is the index the walk pushed it at"
        )]
        let owner = &mut targets.functions[routine.scope.function];
        owner.objects.push(row(targets.objects.len()));
        targets.objects.push(DataObject {
            debug_info_offset: None,
            kind,
            name: targets.names.intern(name),
            declaration,
            ranges: Arc::clone(&routine.scope.ranges),
            go_declaration: None,
            instance: routine.scope.instance,
            lexical_depth: routine.scope.lexical_depth,
            order: *targets.order,
            type_info,
            escaped: None,
            hidden,
            coroutine: None,
            value: Metadata::Absent(MetadataAbsence::NoLocation),
            frame_base: routine.scope.frame_base.clone(),
            malformed: routine.scope.malformed.clone(),
        });
    }

    Ok(())
}

fn origin_awaitee<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit_index: usize,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
) -> Option<microscope_core::LineNumber> {
    let origin = die_reference(
        entry.attr_value(gimli::DW_AT_abstract_origin),
        unit_index,
        units,
    )
    .ok()??;
    let unit = units.get(origin.unit)?;
    let mut tree = unit
        .entries_tree(Some(gimli::UnitOffset(origin.offset)))
        .ok()?;
    let mut children = tree.root().ok()?.children();

    while let Ok(Some(child)) = children.next() {
        let entry = child.entry();
        if entry.tag() == gimli::DW_TAG_variable
            && string_attribute_of(dwarf, unit, entry)
                .ok()
                .flatten()
                .is_some_and(|name| &*name == "__awaitee")
        {
            return entry
                .attr(gimli::DW_AT_decl_line)
                .and_then(gimli::Attribute::udata_value)
                .and_then(microscope_core::LineNumber::new);
        }
    }

    None
}

pub(super) fn async_fn_body<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
) -> bool {
    if let Ok(Some(name)) = super::super::str_attribute(dwarf, unit, entry, gimli::DW_AT_name) {
        return crate::debug_info::coroutines::is_async_fn_body(&name);
    }

    origin_chain(units, unit_index, entry)
        .ok()
        .and_then(|chain| {
            string_with_origins(dwarf, units, unit, entry, &chain, gimli::DW_AT_name)
                .ok()
                .flatten()
        })
        .is_some_and(|name| crate::debug_info::coroutines::is_async_fn_body(&name))
}

const fn main_walk_reads(tag: gimli::DwTag, depth: usize) -> bool {
    matches!(
        tag,
        gimli::DW_TAG_subprogram
            | gimli::DW_TAG_lexical_block
            | gimli::DW_TAG_inlined_subroutine
            | gimli::DW_TAG_call_site
            | gimli::DW_TAG_GNU_call_site
            | gimli::DW_TAG_call_site_parameter
            | gimli::DW_TAG_GNU_call_site_parameter
            | gimli::DW_TAG_dwarf_procedure
            | gimli::DW_TAG_variable
            | gimli::DW_TAG_formal_parameter
    ) || (depth == 1 && types::is_type_die_tag(tag))
}

fn nim_name(name: &str, kind: VariableKind) -> Option<&str> {
    let (base, number) = name.rsplit_once('_')?;
    let number = match kind {
        VariableKind::Parameter => number.strip_prefix('p')?,
        VariableKind::Local => number,
        _ => return None,
    };

    let plain = base.starts_with(|first: char| first.is_ascii_alphabetic())
        && !base.ends_with('_')
        && base
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !base.as_bytes().windows(2).any(
            |pair| matches!(pair, [b'_', second] if *second == b'_' || second.is_ascii_digit()),
        );
    (plain && !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(base)
}

fn rust_temporary(name: &str, unnamed_parameter: bool) -> bool {
    unnamed_parameter
        || name == "_task_context"
        || name == "__awaitee"
        || name
            .strip_prefix("__")
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

fn string_attribute_of<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
) -> std::result::Result<Option<Arc<str>>, DwarfError> {
    entry
        .attr_value(gimli::DW_AT_name)
        .map(|value| unit_dwarf(dwarf, unit).attr_string(unit, value))
        .transpose()
        .map_err(DwarfError::from)
        .map(|value| value.map(|value| Arc::<str>::from(value.to_string_lossy().as_ref())))
}

pub(super) fn rust_vtable<'data>(
    dwarf: &DwarfSet<'data>,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    types: &mut TypeArenaBuilder<'_, 'data>,
) -> Option<(u64, TypeId)> {
    let name = die::copy_name(dwarf, unit, entry).ok()??;
    if !name.ends_with("::{vtable}") {
        return None;
    }

    let gimli::AttributeValue::Exprloc(expression) = entry.attr_value(gimli::DW_AT_location)?
    else {
        return None;
    };

    let mut operations = expression.operations(unit.encoding());
    let address = match operations.next().ok()?? {
        gimli::Operation::Address { address } => address,
        gimli::Operation::AddressIndex { index } => {
            unit_dwarf(dwarf, unit).address(unit, index).ok()?
        }
        _ => return None,
    };

    if operations.next().ok()?.is_some() {
        return None;
    }

    let vtable_type = types.reference(unit_index, entry.attr_value(gimli::DW_AT_type))?;
    let vtable_entry = unit_at(types.units, vtable_type.unit)
        .entry(gimli::UnitOffset(vtable_type.offset))
        .ok()?;
    let concrete = types.reference(
        vtable_type.unit,
        vtable_entry.attr_value(gimli::DW_AT_containing_type),
    )?;

    Some((address, types.resolve(concrete)))
}
