use super::*;

#[derive(Debug, Clone)]
pub struct Binding {
    pub path: Arc<PathBuf>,
    pub debug_path: Option<Arc<PathBuf>>,
    pub id: ModuleImageId,
}

#[derive(Debug)]
pub struct ModuleImage {
    id: ModuleImageId,
    path: Arc<PathBuf>,
    target: TargetDescription,
    address_range: AddressRange<ImageAddress>,
    got_slots: Arc<[GotSlot]>,
    sections: Arc<[SectionInfo]>,

    types: Arc<crate::image::types::TypeTable>,
    source_files: Arc<[SourceFile]>,

    pub(super) tables: Arc<crate::image::Image>,

    coroutine_functions: std::sync::OnceLock<HashMap<u32, Vec<FunctionId>>>,

    panic_entries: std::sync::OnceLock<Arc<[ImageAddress]>>,

    call_sites: std::sync::OnceLock<Arc<[(SourceFileId, u64, ImageAddress)]>>,

    globals_by_selector: std::sync::OnceLock<BTreeMap<Arc<str>, Arc<[GlobalVariableId]>>>,

    resume_code: RangeIndex<CodeInstanceId>,

    debug_file: Option<microscope_core::DebugFile>,

    pub unkept: Option<crate::cache::Unkept>,
}

/// Exported/global code symbols sharing the exact same instruction range
/// (for example identical code folding or weak/strong symbol aliases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedCodeAlias {
    pub primary: String,
    pub aliases: Vec<String>,
    pub start: u64,
    pub end: u64,
}

impl ModuleImage {
    #[must_use]
    pub fn code_aliases_at(&self, address: ImageAddress) -> Option<SharedCodeAlias> {
        let (primary, extra) = self.symbol_view().code_aliases_at(address)?;
        if extra.is_empty() {
            return None;
        }
        let extent = primary.extent()?;
        let display = |sym: crate::image::symbols::Symbol<'_>| -> String {
            sym.demangled_name()
                .unwrap_or_else(|| sym.name().to_owned())
        };
        let primary_name = display(primary);
        let mut aliases: Vec<String> = extra
            .into_iter()
            .map(display)
            .filter(|name| name != &primary_name)
            .collect();
        aliases.sort_unstable();
        aliases.dedup();
        if aliases.is_empty() {
            return None;
        }
        Some(SharedCodeAlias {
            primary: primary_name,
            aliases,
            start: extent.range.start.get(),
            end: extent.range.end.get(),
        })
    }
}

impl ModuleImage {
    #[allow(
        clippy::expect_used,
        reason = "tests and the fuzz harness build images by hand"
    )]
    #[must_use]
    pub fn new(
        path: PathBuf,
        target: TargetDescription,
        address_range: AddressRange<ImageAddress>,
        metadata: ModuleMetadata,
    ) -> Self {
        let debug_path = metadata.debug_file.as_ref().map(|file| match file {
            microscope_core::DebugFile::Used(path)
            | microscope_core::DebugFile::Unusable { path, .. } => Arc::clone(path),
        });
        let tables = Arc::new(seal(target, address_range, metadata).expect("the metadata seals"));

        Self::bind(
            &Binding {
                path: Arc::new(path),
                debug_path,
                id: ModuleImageId::new(0),
            },
            tables,
        )
        .expect("an image binds to the files it was built from")
    }

    pub fn bind(
        binding: &Binding,
        tables: Arc<crate::image::Image>,
    ) -> std::result::Result<Self, crate::image::facts::Unbound> {
        let facts = crate::image::facts::FactsView::new(&tables);
        let debug_file = facts.debug_file(binding.debug_path.clone())?;

        Ok(Self {
            coroutine_functions: std::sync::OnceLock::new(),
            panic_entries: std::sync::OnceLock::new(),
            call_sites: std::sync::OnceLock::new(),
            globals_by_selector: std::sync::OnceLock::new(),
            id: binding.id,
            path: Arc::clone(&binding.path),
            target: tables.target(),
            address_range: facts.address_range(),
            got_slots: crate::image::symbols::got_slots(&tables).into(),
            sections: crate::image::symbols::sections(&tables).into(),
            types: Arc::new(crate::image::types::TypeTable::new(
                Arc::clone(&tables),
                binding.id,
            )),
            source_files: source_files(&tables),
            resume_code: RangeIndex::new(
                crate::image::resumes::ResumeView::new(&tables).resume_code(),
            ),
            debug_file,
            unkept: None,
            tables,
        })
    }

    #[must_use]
    pub const fn debug_file(&self) -> Option<&Arc<PathBuf>> {
        match &self.debug_file {
            Some(microscope_core::DebugFile::Used(path)) => Some(path),
            _ => None,
        }
    }

    #[must_use]
    pub const fn separate_debug_file(&self) -> Option<&microscope_core::DebugFile> {
        self.debug_file.as_ref()
    }

    #[must_use]
    pub const fn unkept_in_cache(&self) -> Option<&crate::cache::Unkept> {
        self.unkept.as_ref()
    }

    #[must_use]
    pub fn debug_information(&self) -> microscope_core::DebugInformation {
        self.facts().debug_information()
    }

    #[must_use]
    pub fn locals_left_out(&self) -> Option<Arc<str>> {
        self.facts().locals_left_out()
    }

    #[must_use]
    pub fn embedded_views(&self) -> &[u8] {
        self.tables.bytes(crate::image::TableKind::EmbeddedViews)
    }

    #[must_use]
    pub fn type_class(&self, reference: TypeReference) -> Option<u32> {
        if reference.image != self.id {
            return None;
        }

        self.types.view().class(reference.id)
    }

    pub const fn type_table(&self) -> &Arc<crate::image::types::TypeTable> {
        &self.types
    }

    #[must_use]
    pub const fn id(&self) -> ModuleImageId {
        self.id
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn path_arc(&self) -> Arc<PathBuf> {
        Arc::clone(&self.path)
    }

    #[must_use]
    pub const fn target(&self) -> TargetDescription {
        self.target
    }

    #[must_use]
    pub fn contains_address(&self, address: ImageAddress) -> bool {
        self.address_range.contains(address)
    }

    #[must_use]
    pub const fn address_range(&self) -> AddressRange<ImageAddress> {
        self.address_range
    }

    pub fn functions(&self) -> impl ExactSizeIterator<Item = Function<'_>> + DoubleEndedIterator {
        self.function_view().functions()
    }

    #[must_use]
    pub fn function(&self, id: FunctionId) -> Option<Function<'_>> {
        self.function_view().function(id)
    }

    pub fn code_instances(
        &self,
    ) -> impl ExactSizeIterator<Item = CodeInstance<'_>> + DoubleEndedIterator {
        self.function_view().instances()
    }

    fn function_view(&self) -> FunctionView<'_> {
        FunctionView::new(&self.tables)
    }

    fn symbol_view(&self) -> SymbolView<'_> {
        SymbolView::new(&self.tables)
    }

    pub fn symbols(&self) -> impl ExactSizeIterator<Item = Symbol<'_>> + DoubleEndedIterator {
        self.symbol_view().all()
    }

    #[must_use]
    pub fn symbol(&self, id: SymbolId) -> Option<Symbol<'_>> {
        self.symbol_view().get(id)
    }

    #[must_use]
    pub fn sections(&self) -> &[SectionInfo] {
        &self.sections
    }

    #[must_use]
    pub fn section(&self, id: SectionId) -> Option<&SectionInfo> {
        self.sections.get(id.index())
    }

    #[must_use]
    pub fn has_thread_local_storage(&self) -> bool {
        self.facts().thread_local_storage()
    }

    fn facts(&self) -> crate::image::facts::FactsView<'_> {
        crate::image::facts::FactsView::new(&self.tables)
    }

    fn section_containing(&self, address: ImageAddress) -> Option<&SectionInfo> {
        crate::image::index::containing(
            self.tables.shared(crate::image::TableKind::SectionRanges),
            address,
        )
        .filter_map(|id| self.section(SectionId::new(id)))
        .min_by_key(|section| {
            (
                std::cmp::Reverse(section.range.start),
                section.range.end,
                section.id,
            )
        })
    }

    #[must_use]
    pub fn symbol_sources(&self) -> SymbolTableSources {
        self.facts().symbol_sources()
    }

    #[must_use]
    pub fn symbolize(&self, address: ImageAddress) -> Option<SymbolLocation> {
        let symbol = self.symbol_view().code_at(address)?;
        let extent = symbol.extent();
        debug_assert!(
            extent.is_some(),
            "validation checked indexed symbols have extents"
        );
        let extent = extent?;

        Some(SymbolLocation {
            symbol: symbol.id(),
            name: symbol.name().into(),
            kind: symbol.kind(),
            offset: address.get() - symbol.address().get(),
            provenance: extent.provenance,
        })
    }

    fn symbolize_data(&self, address: ImageAddress) -> Option<SymbolLocation> {
        let symbol = self.symbol_view().data_at(address)?;
        let storage = symbol.storage();
        debug_assert!(
            storage.is_some(),
            "validation checked indexed symbols have storage"
        );
        let storage = storage?;

        Some(SymbolLocation {
            symbol: symbol.id(),
            name: symbol.name().into(),
            kind: symbol.kind(),
            offset: address.get() - symbol.address().get(),
            provenance: if storage.start < storage.end {
                SymbolExtentProvenance::Declared
            } else {
                SymbolExtentProvenance::Inferred
            },
        })
    }

    pub fn instruction_starts(
        &self,
        range: AddressRange<ImageAddress>,
    ) -> impl Iterator<Item = (ImageAddress, crate::BoundaryEvidence)> + '_ {
        self.function_view().instruction_starts(range)
    }

    #[must_use]
    pub fn source_location(&self, address: ImageAddress) -> Option<SourceLocation> {
        self.line_entry_containing(address)
            .map(|entry| entry.location)
    }

    #[must_use]
    pub fn describe(&self, address: ImageAddress) -> ImageAddressDescription {
        ImageAddressDescription {
            address,
            section: self
                .section_containing(address)
                .map(|section| SectionLocation {
                    section: section.id,
                    name: Arc::clone(&section.name),
                    offset: address.get() - section.range.start.get(),
                    executable: section.executable,
                }),
            symbol: self
                .symbolize(address)
                .or_else(|| self.symbolize_data(address)),
        }
    }

    #[must_use]
    pub fn thread_local(&self, name: &str) -> Option<std::result::Result<ThreadLocal, Arc<str>>> {
        self.facts().thread_local(name)
    }

    #[must_use]
    pub fn thread_local_within(
        &self,
        scope: &str,
        name: &str,
    ) -> Option<std::result::Result<ThreadLocal, Arc<str>>> {
        let mut found = self.facts().thread_locals().filter(|(symbol, _)| {
            symbol.contains(name)
                && microscope_core::demangle::demangle(symbol).is_some_and(|demangled| {
                    demangled
                        .strip_prefix(scope)
                        .is_some_and(|rest| rest.starts_with("::"))
                        && demangled
                            .strip_suffix(name)
                            .is_some_and(|rest| rest.ends_with("::"))
                })
        });
        let (_, place) = found.next()?;

        Some(if found.next().is_some() {
            Err(format!("several thread-local variables are named {name} within {scope}").into())
        } else {
            place
        })
    }

    pub fn globals(&self) -> impl Iterator<Item = GlobalVariableInfo> + '_ {
        let view = crate::image::variables::VariableView::new(&self.tables);
        (0..view.global_count()).filter_map(move |index| {
            let global = self.decode_global(view, index);
            debug_assert!(global.is_some(), "global {index} in range is in the table");
            global
        })
    }

    #[must_use]
    pub fn global(&self, id: GlobalVariableId) -> Option<GlobalVariableInfo> {
        self.decode_global(
            crate::image::variables::VariableView::new(&self.tables),
            id.index(),
        )
    }

    fn decode_global(
        &self,
        view: crate::image::variables::VariableView<'_>,
        index: usize,
    ) -> Option<GlobalVariableInfo> {
        use crate::image::variables::TypeResolution;

        let entry = view.global_entry(index)?;
        let malformed = |description| {
            microscope_core::GlobalVariableType::Malformed(
                microscope_core::VariableMalformedReason {
                    kind: microscope_core::VariableMalformedKind::InvalidTypeGraph,
                    description,
                },
            )
        };

        Some(GlobalVariableInfo {
            id: GlobalVariableId::new(u32::try_from(index).ok()?),
            name: entry.object.name().into(),
            qualified_name: entry.qualified_name.into(),
            linkage_name: entry.linkage_name.map(Arc::from),
            declaration: entry.object.declaration(),
            type_info: match entry.object.type_info() {
                TypeResolution::Resolved(ty) => match self.types.node(ty) {
                    Some(TypeNode::Resolved(info)) => {
                        microscope_core::GlobalVariableType::Resolved(info.clone())
                    }
                    Some(TypeNode::Malformed { description, .. }) => {
                        malformed(Arc::clone(description))
                    }
                    None => malformed("type graph did not finish building".into()),
                },
                TypeResolution::Malformed(description) => malformed(description),
            },
            visibility: if entry.external {
                microscope_core::GlobalVariableVisibility::External
            } else {
                microscope_core::GlobalVariableVisibility::CompilationUnit
            },
        })
    }

    pub fn types(&self) -> impl ExactSizeIterator<Item = &TypeNode> + '_ {
        self.types.nodes()
    }

    #[must_use]
    pub fn type_count(&self) -> usize {
        self.types.len()
    }

    #[must_use]
    pub fn type_node(&self, reference: TypeReference) -> Option<&TypeNode> {
        if reference.image != self.id {
            return None;
        }

        self.types.node(reference.id)
    }

    #[must_use]
    pub fn type_info(&self, reference: TypeReference) -> Option<&TypeInfo> {
        self.types.info(reference)
    }

    pub fn enumerators_named(
        &self,
        name: &str,
    ) -> Vec<(String, microscope_core::IntegerValue, TypeReference)> {
        let view = self.types.view();

        let mut candidates = view.with_enumerator(name).collect::<Vec<_>>();
        for (separator, _) in name.match_indices("::") {
            candidates.extend(view.with_enumerator(&name[separator + 2..]));
        }

        candidates.sort_unstable();
        candidates.dedup();
        let mut found = Vec::new();

        for id in candidates {
            let Some(info) = self.type_info(TypeReference { image: self.id, id }) else {
                continue;
            };

            let microscope_core::TypeKind::Enumeration { enumerators, .. } = &info.kind else {
                continue;
            };

            for enumerator in enumerators.iter() {
                let qualified = format!("{}::{}", info.name, enumerator.name);
                if enumerator.name.as_ref() == name || qualified == name {
                    found.push((qualified, enumerator.value, info.reference));
                }
            }
        }

        found
    }

    pub fn types_named_exactly<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a TypeInfo> + 'a {
        self.types
            .view()
            .named(name)
            .filter_map(|id| self.type_info(TypeReference { image: self.id, id }))
    }

    fn type_names(&self) -> TypeNames<'_> {
        TypeNames(&self.types)
    }

    #[must_use]
    pub fn type_instances(
        &self,
        language: SourceLanguage,
        path: &[&str],
        base: &str,
    ) -> Vec<TypeReference> {
        self.type_names()
            .instances(language, path, base, &*self.types)
    }

    #[must_use]
    pub fn constant(&self, name: &str) -> Option<microscope_core::IntegerValue> {
        self.declarations().constant(name)
    }

    fn declarations(&self) -> crate::image::declarations::DeclarationView<'_> {
        crate::image::declarations::DeclarationView::new(&self.tables)
    }

    #[must_use]
    pub fn extension(&self, tag: crate::extension::ExtensionTag) -> Option<&[u8]> {
        crate::image::extensions::get(&self.tables, tag)
    }

    pub fn producers(&self) -> impl ExactSizeIterator<Item = &str> {
        self.declarations().producers()
    }

    #[must_use]
    pub fn coroutine(
        &self,
        ty: TypeId,
    ) -> Option<std::result::Result<&microscope_core::CoroutineInfo, &Arc<str>>> {
        self.types.coroutine(ty)
    }

    #[must_use]
    pub fn coroutine_functions(&self, ty: TypeId) -> Vec<Function<'_>> {
        let class = |id| self.type_class(TypeReference { image: self.id, id });
        let index = self.coroutine_functions.get_or_init(|| {
            let mut index = HashMap::<u32, Vec<FunctionId>>::new();
            for function in self.functions() {
                if let Some(class) = function.coroutine().and_then(class) {
                    index.entry(class).or_default().push(function.id());
                }
            }

            index
        });

        class(ty)
            .and_then(|class| index.get(&class))
            .into_iter()
            .flatten()
            .filter_map(|id| self.function(*id))
            .collect()
    }

    #[must_use]
    pub fn resume_points(
        &self,
        instance: CodeInstanceId,
    ) -> Option<std::result::Result<microscope_core::ResumePoints, Arc<str>>> {
        crate::image::resumes::ResumeView::new(&self.tables).resume_points(instance)
    }

    #[must_use]
    pub fn is_resume_code(&self, address: ImageAddress) -> bool {
        self.resume_code.containing(address).next().is_some()
    }

    /// Where the table of a Rust trait object has its first method, after how to
    /// drop the value, its size, and its alignment.
    pub const FIRST_METHOD: u64 = 24;

    /// The type behind a Rust trait object, by the address of its table. On
    /// macOS, where the linked program has no name for the table, by the
    /// address of its first method.
    #[must_use]
    pub fn trait_object_type(&self, address: ImageAddress) -> Option<TypeReference> {
        let id = self.declarations().vtable(address)?;
        Some(TypeReference { image: self.id, id })
    }

    #[must_use]
    pub fn vtable_class(&self, address: ImageAddress) -> Option<(String, ImageAddress)> {
        let location = self.symbolize_data(address)?;
        let symbol = self.symbol(location.symbol)?;
        let name = microscope_core::demangle::demangle(symbol.name())?;
        let class = name
            .strip_prefix("vtable for ")
            .or_else(|| name.strip_prefix("{vtable(")?.strip_suffix(")}"))?;

        Some((class.to_owned(), symbol.address()))
    }

    #[must_use]
    pub fn go_runtime_type(&self, offset: u64) -> Option<TypeReference> {
        let id = self.types.view().go_runtime_type(offset)?;
        self.type_info(TypeReference { image: self.id, id })
            .map(|info| info.reference)
    }

    #[must_use]
    pub fn types_with_base(&self, base: &str) -> Vec<TypeReference> {
        self.type_names().with_base(base)
    }

    #[must_use]
    pub fn types_named(&self, name: &str) -> Vec<TypeReference> {
        self.type_names().named(name, false, &*self.types)
    }

    #[must_use]
    pub fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left == right
            || left.image == self.id
                && right.image == self.id
                && self
                    .types
                    .view()
                    .class(left.id)
                    .zip(self.types.view().class(right.id))
                    .is_some_and(|(left, right)| left == right)
    }

    pub fn global_named(&self, selector: &str) -> Result<GlobalVariableInfo> {
        let matches = self
            .globals_by_selector
            .get_or_init(|| grouped_index(global_selectors(self)))
            .get(selector)
            .ok_or_else(|| Error::VariableNotFound(selector.to_owned()))?;
        let [id] = matches.as_ref() else {
            return Err(Error::AmbiguousGlobalVariable {
                selector: selector.to_owned(),
                candidates: matches
                    .iter()
                    .filter_map(|id| self.global(*id))
                    .map(|global| microscope_core::GlobalVariableCandidate {
                        id: global.id,
                        qualified_name: Arc::clone(&global.qualified_name),
                        declaration_path: global
                            .declaration
                            .as_ref()
                            .and_then(|declaration| self.source_file(declaration.file))
                            .map(|source| Arc::clone(&source.path)),
                        declaration: global.declaration.clone(),
                    })
                    .collect(),
            });
        };

        self.global(*id)
            .ok_or_else(|| Error::internal("the global index names no catalog entry"))
    }

    #[must_use]
    pub fn global_selector(&self, global: &GlobalVariableInfo) -> Arc<str> {
        let source = global
            .declaration
            .as_ref()
            .and_then(|declaration| self.source_file(declaration.file));
        let qualified = &global.qualified_name;
        let by_file = source.and_then(|source| {
            source
                .path
                .file_name()
                .map(|file| format!("{}::{qualified}", file.to_string_lossy()))
        });
        let by_path =
            source.map(|source| format!("{}::{qualified}", source.path.to_string_lossy()));

        [Some(qualified.to_string()), by_file, by_path]
            .into_iter()
            .flatten()
            .find(|selector| {
                self.global_named(selector)
                    .is_ok_and(|found| found.id == global.id)
            })
            .map_or_else(|| Arc::clone(qualified), Arc::from)
    }

    #[must_use]
    pub fn source_files(&self) -> &[SourceFile] {
        &self.source_files
    }

    pub fn source_file_matching(&self, path: &Path) -> Result<&SourceFile> {
        let mut matches = self
            .source_files
            .iter()
            .filter(|source| path_matches(source.path.as_path(), path))
            .collect::<Vec<_>>();

        // `lib.rs` is the user's own file before it is a dependency's.
        if matches.len() > 1
            && let Ok(here) = std::env::current_dir()
            && matches.iter().any(|source| source.path.starts_with(&here))
        {
            matches.retain(|source| source.path.starts_with(&here));
        }

        match matches.as_slice() {
            [source] => Ok(source),
            [] => Err(Error::SourceFileNotFound(path.to_path_buf())),
            _ => Err(Error::AmbiguousSourceFile {
                path: path.to_path_buf(),
                matches: matches
                    .iter()
                    .map(|source| source.path.as_ref().clone())
                    .collect(),
            }),
        }
    }

    pub const fn tables(&self) -> &Arc<crate::image::Image> {
        &self.tables
    }

    #[cfg(test)]
    pub fn image_bytes(&self) -> &[u8] {
        self.tables.as_bytes()
    }

    fn lines(&self) -> LineView<'_> {
        LineView::new(&self.tables)
    }

    pub fn statement_rows(&self) -> impl Iterator<Item = StatementRow> + '_ {
        self.lines().statement_rows()
    }

    pub fn control_boundaries_at(
        &self,
        address: ImageAddress,
    ) -> impl Iterator<Item = StatementRow> + '_ {
        self.lines().control_boundaries_at(address)
    }

    pub fn recommended_entries_for_instance(
        &self,
        instance: CodeInstanceId,
    ) -> impl Iterator<Item = BreakpointEntry> + '_ {
        self.code_instance(instance)
            .into_iter()
            .flat_map(CodeInstance::recommended_entries)
    }

    pub fn line_entries(&self) -> impl Iterator<Item = LineEntry> + '_ {
        self.lines().line_entries()
    }

    pub fn line_entries_in(
        &self,
        instance: CodeInstance<'_>,
    ) -> impl Iterator<Item = LineEntry> + '_ {
        self.lines().line_entries_starting_in(instance.ranges())
    }

    pub fn line_entry_containing(&self, address: ImageAddress) -> Option<LineEntry> {
        self.lines().line_entry_containing(address)
    }

    #[must_use]
    pub fn code_instance(&self, id: CodeInstanceId) -> Option<CodeInstance<'_>> {
        self.function_view().instance(id)
    }

    pub fn instances_for_function(
        &self,
        function: FunctionId,
    ) -> impl Iterator<Item = CodeInstance<'_>> {
        self.function(function)
            .into_iter()
            .flat_map(Function::instances)
    }

    pub fn instances_containing(
        &self,
        address: ImageAddress,
    ) -> impl Iterator<Item = CodeInstance<'_>> {
        self.function_view().instances_containing(address)
    }

    fn physical_instance(&self, address: ImageAddress) -> Option<CodeInstance<'_>> {
        self.instances_containing(address)
            .filter(|instance| instance.is_out_of_line())
            .min_by_key(|instance| instance.id())
    }

    pub fn statement_addresses(
        &self,
        file: SourceFileId,
        line: LineNumber,
    ) -> impl Iterator<Item = ImageAddress> + use<> {
        let lines = self.lines();
        let mut addresses = lines
            .statements(file, line.get()..=line.get())
            .iter()
            .map(|key| lines.address(key.row.get()))
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            addresses.extend(
                self.call_sites(file, line.get()..=line.get())
                    .iter()
                    .map(|&(.., entry)| entry),
            );
        }

        addresses.sort_unstable();
        addresses.dedup();
        addresses.into_iter()
    }

    pub fn breakpoint_lines(
        &self,
        file: SourceFileId,
        lines: std::ops::RangeInclusive<LineNumber>,
    ) -> impl Iterator<Item = LineNumber> + use<> {
        let range = lines.start().get()..=lines.end().get();
        let mut breakable = self
            .lines()
            .statements(file, range.clone())
            .iter()
            .map(|key| key.line.get())
            .chain(
                self.call_sites(file, range)
                    .iter()
                    .map(|&(_, line, _)| line),
            )
            .collect::<Vec<_>>();
        breakable.sort_unstable();
        breakable.dedup();
        breakable.into_iter().filter_map(LineNumber::new)
    }

    pub fn next_statement_line(&self, file: SourceFileId, line: LineNumber) -> Option<LineNumber> {
        let range = line.get()..=u64::MAX;
        let statement = self
            .lines()
            .statements(file, range.clone())
            .first()
            .map(|key| key.line.get());
        let call = self
            .call_sites(file, range)
            .first()
            .map(|&(_, line, _)| line);
        LineNumber::new(statement.into_iter().chain(call).min()?)
    }

    pub fn previous_statement_line(&self, file: SourceFileId, line: u64) -> Option<LineNumber> {
        let statement = self
            .lines()
            .statements(file, 1..=line)
            .last()
            .map(|key| key.line.get());
        let call = self
            .call_sites(file, 1..=line)
            .last()
            .map(|&(_, line, _)| line);
        LineNumber::new(statement.into_iter().chain(call).max()?)
    }

    fn call_sites(
        &self,
        file: SourceFileId,
        lines: std::ops::RangeInclusive<u64>,
    ) -> &[(SourceFileId, u64, ImageAddress)] {
        let sites = self.call_sites.get_or_init(|| {
            let mut sites = self
                .function_view()
                .instances()
                .filter_map(|instance| {
                    let CodeInstanceKind::Inline {
                        call_site: Some(site),
                    } = instance.kind()
                    else {
                        return None;
                    };

                    Some((
                        site.file,
                        site.line.get(),
                        instance.breakpoint_entry()?.address,
                    ))
                })
                .collect::<Vec<_>>();
            sites.sort_unstable();
            sites.dedup();
            sites.into()
        });

        let start = sites.partition_point(|&(at, line, _)| (at, line) < (file, *lines.start()));
        let end = sites.partition_point(|&(at, line, _)| (at, line) <= (file, *lines.end()));
        sites.get(start..end).unwrap_or_default()
    }

    #[must_use]
    pub fn breakpoint_line(&self, file: SourceFileId, line: LineNumber) -> Option<LineNumber> {
        let next = self.next_statement_line(file, line)?;
        if next == line {
            return Some(
                self.enclosing_try_statement_line(file, line)
                    .unwrap_or(line),
            );
        }

        if self.keeps_line_breakpoints(file) {
            return None;
        }

        let lines = self.lines();
        let before = lines.statements(file, 1..=line.get());
        let encloses_request = |instance: CodeInstance<'_>| {
            before
                .iter()
                .any(|key| instance.contains(lines.address(key.row.get())))
        };

        let enclosed = self
            .statement_addresses(file, next)
            .flat_map(|address| self.instances_containing(address))
            .filter(|instance| instance.is_out_of_line())
            .any(encloses_request);
        if !enclosed {
            return None;
        }

        Some(
            self.enclosing_try_statement_line(file, next)
                .unwrap_or(next),
        )
    }

    /// Detects when `candidate` in a Rust function maps exclusively to a cold
    /// `?` residual-extraction block (which `rustc` sandwiches between two rows
    /// of the enclosing statement's start line, or emits inside an inlined
    /// `FromResidual::from_residual` scope) and returns that enclosing line so
    /// breakpoints fire on `Ok` runs too.
    fn enclosing_try_statement_line(
        &self,
        file: SourceFileId,
        candidate: LineNumber,
    ) -> Option<LineNumber> {
        let mut instances: Vec<CodeInstance<'_>> = self
            .statement_addresses(file, candidate)
            .flat_map(|address| self.instances_containing(address))
            .filter(|instance| {
                instance.is_out_of_line()
                    && self
                        .function(instance.function())
                        .is_some_and(|f| f.language() == SourceLanguage::Rust)
            })
            .collect();
        instances.sort_unstable_by_key(|instance| instance.id());
        instances.dedup_by_key(|instance| instance.id());
        if instances.is_empty() {
            return None;
        }

        let lines = self.lines();
        let mut enclosing: Option<LineNumber> = None;

        for instance in instances {
            let mut rows: Vec<(ImageAddress, LineNumber)> = Vec::new();
            for entry in lines.line_entries_starting_in(instance.ranges()) {
                if !entry.statement || entry.location.file != file {
                    continue;
                }
                if rows
                    .last()
                    .is_some_and(|&(_, prev)| prev == entry.location.line)
                {
                    continue;
                }
                rows.push((entry.range.start, entry.location.line));
            }

            let mut matched_any = false;
            for (index, &(address, row_line)) in rows.iter().enumerate() {
                if row_line != candidate {
                    continue;
                }
                matched_any = true;

                let prev_line = index
                    .checked_sub(1)
                    .and_then(|prev| rows.get(prev))
                    .map(|&(_, line)| line);
                let next_line = rows.get(index + 1).map(|&(_, line)| line);

                let start_line = prev_line.filter(|&prev| prev < candidate)?;

                let sandwiched = next_line == Some(start_line);
                let in_from_residual = self
                    .locate(address)
                    .function
                    .is_some_and(|f| f.name.contains("from_residual"));

                if !(sandwiched || in_from_residual) {
                    return None;
                }

                match enclosing {
                    None => enclosing = Some(start_line),
                    Some(prev) if prev == start_line => {}
                    Some(_) => return None,
                }
            }

            if !matched_any {
                return None;
            }
        }

        enclosing
    }

    pub fn function_named(&self, name: &str) -> Result<Function<'_>> {
        let named = self.functions_named(name).collect::<Vec<_>>();
        let defined = named
            .iter()
            .copied()
            .filter(|function| function.instances().next().is_some())
            .collect::<Vec<_>>();

        match (defined.as_slice(), named.as_slice()) {
            ([function], _) | ([], [function]) => Ok(*function),
            (_, []) => Err(Error::FunctionNotFound(name.to_owned())),
            _ => Err(Error::DuplicateFunction(name.to_owned())),
        }
    }

    pub fn functions_named<'a>(&'a self, name: &str) -> impl Iterator<Item = Function<'a>> + 'a {
        self.function_view().named(name)
    }

    pub fn functions_called<'a>(&'a self, name: &str) -> impl Iterator<Item = Function<'a>> + 'a {
        self.function_view().called(name)
    }

    pub fn panic_entries(&self) -> &[ImageAddress] {
        self.panic_entries.get_or_init(|| {
            self.functions()
                .filter(|function| function.role() == CodeRole::Panic)
                .flat_map(|function| self.instances_for_function(function.id()))
                .filter(|instance| matches!(instance.kind(), CodeInstanceKind::OutOfLine))
                .filter_map(|instance| instance.ranges().next())
                .map(|range| range.start)
                .collect()
        })
    }

    pub fn symbols_named<'a>(&'a self, name: &str) -> impl Iterator<Item = Symbol<'a>> + 'a {
        self.symbol_view().named(name)
    }

    pub fn symbols_answering<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Symbol<'a>> {
        let clue = microscope_core::demangle::Clue::of(name);
        self.symbols()
            .filter(move |symbol| clue.is_in(symbol.name()))
            .filter(move |symbol| symbol.answers_to(name))
    }

    #[must_use]
    pub fn got_slots(&self) -> &[GotSlot] {
        &self.got_slots
    }

    #[must_use]
    pub fn imports_function(&self, name: &str) -> bool {
        self.got_slots.iter().any(
            |slot| matches!(&slot.target, microscope_core::GotTarget::Import(import) if &**import == name || microscope_core::demangle::spells(import, name)),
        )
    }

    pub fn symbol_named(&self, name: &str) -> Result<Symbol<'_>> {
        let mut matches = self.symbols_named(name);
        let symbol = matches
            .next()
            .ok_or_else(|| Error::SymbolNotFound(name.to_owned()))?;
        if matches.next().is_some() {
            return Err(Error::DuplicateSymbol(name.to_owned()));
        }

        Ok(symbol)
    }

    #[must_use]
    pub fn code_role(&self, address: ImageAddress) -> CodeRole {
        let physical = self.physical_instance(address);
        if let Some(function) = physical.and_then(|instance| self.function(instance.function())) {
            return function.role();
        }

        self.symbolize(address)
            .and_then(|location| self.symbol(location.symbol))
            .map_or(CodeRole::Ordinary, Symbol::role)
    }

    #[must_use]
    pub fn locate(&self, address: ImageAddress) -> ImageLocation {
        let physical = self.physical_instance(address);
        let inline_frames = self.inline_frames(address, physical.map(CodeInstance::id));
        let logical_instance = match &inline_frames {
            InlineFrameLookup::Unique(chain) => chain.instances.last().copied(),
            InlineFrameLookup::None | InlineFrameLookup::Ambiguous(_) => None,
        };

        let function_id = logical_instance
            .and_then(|instance| self.code_instance(instance))
            .or(physical)
            .map(CodeInstance::function);
        let function = function_id
            .and_then(|function_id| self.function(function_id))
            .map(Function::info);
        let source = self.source_in(address, function.as_ref());

        ImageLocation {
            address,
            function,
            physical_instance: physical.map(CodeInstance::id),
            inline_frames,
            source,
            symbol: self.symbolize(address),
        }
    }

    /// Where rows at one address name several lines, the line table shows the
    /// last statement. That can be the line of a call GCC inlined to no code
    /// at all, in another file than the function that runs there; a later
    /// row back in the function's own file then says where it stands.
    fn source_in(
        &self,
        address: ImageAddress,
        function: Option<&FunctionInfo>,
    ) -> Option<SourceLocation> {
        let shown = self.line_entry_containing(address)?.location;
        let Some(home) = function.and_then(|function| function.declaration.as_ref()) else {
            return Some(shown);
        };

        if shown.file == home.file {
            return Some(shown);
        }

        let later = self
            .lines()
            .later_locations_at(address)
            .filter(|location| location.file == home.file)
            .last();
        Some(later.unwrap_or(shown))
    }

    fn inline_frames(
        &self,
        address: ImageAddress,
        physical: Option<CodeInstanceId>,
    ) -> InlineFrameLookup {
        let mut chains = Vec::new();

        for instance in self.instances_containing(address).filter(|instance| {
            matches!(
                instance.kind(),
                CodeInstanceKind::Inline { call_site: Some(_) }
            )
        }) {
            if let Some(chain) = self.inline_chain(instance.id(), address, physical)
                && !chains.contains(&chain)
            {
                chains.push(chain);
            }
        }

        let chains: Vec<_> = chains
            .iter()
            .filter(|candidate| {
                !chains.iter().any(|other| {
                    candidate.len() < other.len() && other.starts_with(candidate.as_slice())
                })
            })
            .cloned()
            .map(|instances| InlineChain {
                instances: instances.into(),
            })
            .collect();

        match <[InlineChain; 1]>::try_from(chains) {
            Ok([chain]) => InlineFrameLookup::Unique(chain),
            Err(chains) if chains.is_empty() => InlineFrameLookup::None,
            Err(chains) => InlineFrameLookup::Ambiguous(chains.into()),
        }
    }

    fn inline_chain(
        &self,
        mut instance: CodeInstanceId,
        address: ImageAddress,
        physical: Option<CodeInstanceId>,
    ) -> Option<Vec<CodeInstanceId>> {
        let mut chain = Vec::new();

        loop {
            let current = self.code_instance(instance)?;

            if !current.contains(address) {
                return None;
            }

            match current.kind() {
                CodeInstanceKind::Inline { call_site: Some(_) } => chain.push(current.id()),
                CodeInstanceKind::Inline { call_site: None } => return None,
                CodeInstanceKind::OutOfLine => {
                    if Some(current.id()) != physical {
                        return None;
                    }

                    break;
                }
            }

            instance = current.parent()?;
        }

        chain.reverse();
        Some(chain)
    }

    #[must_use]
    pub fn source_file(&self, id: SourceFileId) -> Option<&SourceFile> {
        self.source_files.get(id.index())
    }

    pub fn constants_for_dump(
        &self,
    ) -> impl Iterator<Item = (&str, microscope_core::IntegerValue)> {
        self.declarations().constants()
    }

    pub fn thread_locals_for_dump(
        &self,
    ) -> impl Iterator<Item = (&str, std::result::Result<ThreadLocal, Arc<str>>)> {
        self.facts().thread_locals()
    }

    pub fn vtables_for_dump(&self) -> impl Iterator<Item = (ImageAddress, TypeReference)> {
        let image = self.id;
        self.declarations()
            .vtables()
            .map(move |(address, id)| (address, TypeReference { image, id }))
    }

    pub fn go_runtime_type_offsets_for_dump(&self) -> Vec<u64> {
        self.types
            .view()
            .go_runtime_types()
            .map(|(offset, _)| offset)
            .collect()
    }
}

pub(super) fn instruction_starts(
    metadata: &ModuleMetadata,
    code_instances: &[CodeInstanceInfo],
) -> Vec<(ImageAddress, crate::BoundaryEvidence)> {
    let functions = code_instances
        .iter()
        .filter(|instance| matches!(instance.kind, CodeInstanceKind::OutOfLine))
        .flat_map(|instance| instance.ranges.iter())
        .map(|range| (range.start, crate::BoundaryEvidence::FunctionRange));
    let symbols = metadata
        .symbols
        .iter()
        .filter_map(|symbol| symbol.extent)
        .map(|extent| (extent.range.start, crate::BoundaryEvidence::CodeSymbol));
    let sections = metadata
        .sections
        .iter()
        .filter(|section| section.executable)
        .map(|section| (section.range.start, crate::BoundaryEvidence::SectionStart));

    let mut starts = functions.chain(symbols).chain(sections).collect::<Vec<_>>();
    starts.par_sort_unstable();
    starts.dedup_by_key(|(address, _)| *address);
    starts
}

pub(super) fn path_matches(candidate: &Path, requested: &Path) -> bool {
    fn significant(path: &Path) -> impl Iterator<Item = std::path::Component<'_>> {
        path.components()
            .rev()
            .filter(|component| *component != std::path::Component::CurDir)
    }

    if requested.is_absolute() {
        return candidate == requested;
    }

    let mut candidate = significant(candidate);
    let mut requested = significant(requested).peekable();

    requested.peek().is_some() && requested.all(|component| candidate.next() == Some(component))
}
