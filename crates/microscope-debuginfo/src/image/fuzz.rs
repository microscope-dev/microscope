use super::calls::{self, CallView, SiteTarget};
use super::declarations::DeclarationView;
use super::facts::FactsView;
use super::functions::FunctionView;
use super::lines::{self, FileRecord, LineExtra, LineRange, LineRow, LineSequence, RowAddress};
use super::locations::{self, ExpressionId, LocationListId, LocationTables};
use super::packages::{self, PackageView};
use super::resumes::ResumeView;
use super::symbols::{self, SymbolView};
use super::type_facts::{self, TypeFactsView};
use super::types::TypeView;
use super::unwind::UnwindView;
use super::variables::{self, Metadata, TypeResolution, VariableFunctionId, VariableView};
use super::{Image, Limits, PathId, Paths, TableKind};
use microscope_core::{CodeInstanceId, FunctionId, ImageAddress, TypeId};

pub(super) fn read_everything(image: &Image) -> u64 {
    let addresses = image.table::<RowAddress>();
    let rows = image.table::<LineRow>();
    let extras = image.table::<LineExtra>();
    let mut read = 0_u64;
    for index in 0..rows.len() {
        read = read.wrapping_add(lines::decode_row(addresses, rows, extras, index).line);
    }

    read += lines::statement_rows(addresses, rows, extras, image.table::<LineSequence>()).count()
        as u64;
    for range in image.table::<LineRange>() {
        #[expect(
            clippy::expect_used,
            reason = "fuzz invariant: validated LineRange must resolve to a line entry"
        )]
        let entry =
            lines::line_entry(addresses, rows, extras, range).expect("every range has a location");
        read = read.wrapping_add(entry.location.line.get());
    }

    let paths = Paths(image.bytes(TableKind::Paths));
    for file in image.table::<FileRecord>() {
        read += paths.get(PathId(file.path.get())).as_os_str().len() as u64;
    }

    let view = SymbolView::new(image);
    for symbol in view.all() {
        let info = symbol.info();
        read += view.named(&info.name).count() as u64;
        for address in [info.address.get(), symbol.range_end().get()] {
            let address = ImageAddress::new(address);
            read += u64::from(view.code_at(address).is_some());
            read += u64::from(view.data_at(address).is_some());
        }

        read += u64::from(symbol.answers_to("main"));
    }

    read += symbols::sections(image).len() as u64;
    read += symbols::got_slots(image).len() as u64;
    let view = FunctionView::new(image);
    for function in view.functions() {
        let info = function.info();
        read += view.named(&info.name).count() as u64;
        read += function
            .instances()
            .map(|instance| instance.info().ranges.len() as u64)
            .sum::<u64>();
    }

    for instance in view.instances() {
        let info = instance.info();
        read += instance.recommended_entries().count() as u64;
        for range in info.ranges.iter() {
            read += view.instances_containing(range.start).count() as u64;
            read += view.instruction_starts(*range).count() as u64;
        }
    }

    let view = UnwindView::new(image);
    for lookup in [view.eh_frame_index(), view.debug_frame_index()] {
        for interval in lookup.entries {
            for address in [interval.start.get(), interval.end.get() - 1] {
                read += u64::from(lookup.lookup(address).is_ok());
            }
        }
    }

    read += (view.eh_frame().len() + view.debug_frame().len()) as u64;
    read += u64::from(view.is_go_code(ImageAddress::new(0x3000)));
    read += u64::from(view.stub_pushes(ImageAddress::new(0x340b)).unwrap_or(0));
    read += view.frame_saves().flatten().count() as u64;
    if let Some((bytes, _)) = view.go() {
        read += bytes.len() as u64;
    }

    let view = TypeView::new(image);
    for index in 0..u32::try_from(view.len()).unwrap_or(u32::MAX) {
        let id = TypeId::new(index);
        if let Some(microscope_core::TypeNode::Resolved(info)) =
            view.node(microscope_core::ModuleImageId::new(0), id)
        {
            read += view.named(&info.name).count() as u64;
            read += u64::from(view.class(id).is_some());
            if let Some(identity) = &info.identity {
                read += view.with_base(&identity.base).count() as u64;
            }

            if let microscope_core::TypeKind::Enumeration { enumerators, .. } = &info.kind {
                for enumerator in enumerators.iter() {
                    read += view.with_enumerator(&enumerator.name).count() as u64;
                }
            }
        }
    }

    read += u64::from(view.go_runtime_type(0x100).is_some());

    let view = PackageView::new(image);
    for index in
        0..u32::try_from(image.table::<packages::PackagedRecord>().len()).unwrap_or(u32::MAX)
    {
        let function = FunctionId::new(index);
        if let Some((package, local)) = view.packaged_name(function) {
            read += view.with_local_name(local).count() as u64;
            read += u64::from(view.package_name(package).is_some());
        }
    }

    read + read_families(image)
}

fn read_families(image: &Image) -> u64 {
    read_locations(
        LocationTables::new(image),
        image.table::<locations::ExpressionRecord>().len(),
        image.table::<locations::LocationListRecord>().len(),
    ) + read_variables(image)
        + read_calls(image)
        + read_type_facts(image)
        + read_resumes(image)
        + read_declarations(image)
}

pub fn fuzz(data: &[u8]) {
    let mut bytes = data.to_vec();
    if bytes.len() >= size_of::<super::format::Trailer>() {
        super::container::reseal(&mut bytes);
    }

    let Some(mut aligned) = super::AlignedBytes::zeroed(bytes.len()) else {
        return;
    };

    aligned.as_mut_bytes().copy_from_slice(&bytes);
    if let Ok(image) = Image::from_bytes(aligned, Limits::default()) {
        read_everything(&image);
        let view = lines::LineView::new(&image);
        for row in view.statement_rows() {
            let _ = view.control_boundaries_at(row.address).count();
            let _ = view.line_entry_containing(row.address);
            if let Some(location) = row.location {
                let _ = view.statements(location.file, 0..=location.line.get());
            }
        }
    }
}

pub(super) fn read_locations(tables: LocationTables<'_>, expressions: usize, lists: usize) -> u64 {
    let mut read = 0_u64;
    let summarize = |expression: locations::Expression<'_>| {
        let mut read = expression.bytes().len() as u64;
        read += u64::from(expression.unit());
        read += expression.unit_offset().unwrap_or(7);
        read += u64::from(expression.encoding().version);
        for (index, address) in expression.addresses() {
            read = read.wrapping_add(index ^ address);
            read += u64::from(expression.indexed_address(index) == Some(address));
        }

        for (offset, list) in expression.procedures() {
            read = read.wrapping_add(offset + list.map_or(9, |list| u64::from(list.0)));
            read += expression
                .procedure(offset)
                .and_then(locations::Procedure::locations)
                .map_or(0, |list| list.entries().count() as u64);
        }

        read + u64::from(expression.base_type(0x30).is_some())
    };

    for id in (0..).map(ExpressionId).take(expressions) {
        read = read.wrapping_add(summarize(tables.expression(id)));
    }

    for id in (0..).map(LocationListId).take(lists) {
        for (range, expression) in tables.list(id).entries() {
            read = read.wrapping_add(range.map_or(5, |range| range.start.get() ^ range.end.get()));
            read = read.wrapping_add(u64::from(expression.id().0));
        }
    }

    read
}

pub(super) fn read_variables(image: &Image) -> u64 {
    let view = VariableView::new(image);
    let mut read = 0_u64;
    let objects = u32::try_from(image.table::<variables::ObjectRecord>().len()).unwrap_or(u32::MAX);
    for index in 0..objects {
        let object = view.object(variables::ObjectId(index));
        read += object.name().len() as u64;
        read += object.ranges().count() as u64;
        read += u64::from(object.in_scope(ImageAddress::new(0x1008)));
        read += u64::from(object.go_declaration().is_some());
        read += u64::from(object.instance().is_some()) + u64::from(object.lexical_depth());
        read += u64::from(matches!(object.type_info(), TypeResolution::Resolved(_)));
        read += u64::from(object.escaped().is_some() || object.coroutine().is_some());
        read += u64::from(object.hidden()) + u64::from(object.malformed().is_some());
        read += u64::from(matches!(object.value(), Metadata::Value(_)));
        read += u64::from(matches!(object.frame_base(), Metadata::Value(_)));
        read += object.debug_info_offset().unwrap_or(1);
        read += u64::from(object.declaration().is_some()) + object.kind() as u64;
    }

    let functions =
        u32::try_from(image.table::<variables::VariableFunctionRecord>().len()).unwrap_or(u32::MAX);
    for index in 0..functions {
        let function = view.function(VariableFunctionId(index));
        read += function.objects().count() as u64;
        read += function.name().map_or(0, |name| name.len() as u64);
        read += function
            .captures()
            .map_or(1, |captures| captures.len() as u64);
        read += u64::from(function.returns().is_some());
    }

    for start in image.table::<variables::FunctionStartRecord>() {
        for address in [start.start.get(), start.end.get() - 1, start.end.get()] {
            let address = ImageAddress::new(address);
            read += view
                .function_at(address)
                .map_or(0, |found| u64::from(found.id().0));
            read += u64::from(view.go_function(address).is_some());
        }
    }

    read += view.globals().count() as u64;
    for offset in [0x30, 0x40, 0x70, 0x80] {
        read += u64::from(view.object_at_offset(offset).is_some());
        read += u64::from(view.procedure(offset).is_some());
    }

    read
}

pub(super) fn read_calls(image: &Image) -> u64 {
    let view = CallView::new(image);
    let mut read = 0_u64;
    for index in
        0..u32::try_from(image.table::<calls::CallingFunctionRecord>().len()).unwrap_or(u32::MAX)
    {
        let function = view.function(index);
        read += function.name().map_or(0, |name| name.len() as u64);
        read += u64::from(matches!(function.frame_base(), Metadata::Value(_)));
        read += u64::from(function.tail_calls_described());
        read += function
            .tail_calls()
            .map(|site| u64::from(site.0))
            .sum::<u64>();
    }

    for index in 0..u32::try_from(image.table::<calls::CallSiteRecord>().len()).unwrap_or(u32::MAX)
    {
        #[expect(
            clippy::expect_used,
            reason = "fuzz invariant: validated CallSiteRecord index must resolve"
        )]
        let site = view
            .site(calls::SiteId(index))
            .expect("site index in bounds");
        read += u64::from(site.function());
        if let Some(address) = site.return_address() {
            read += view.returning_to(address).count() as u64;
        }

        read += u64::from(matches!(site.target(), SiteTarget::Computed(_)));
        read += u64::from(site.enters().is_some()) + u64::from(site.jump().is_some());
        read += site.parameters().count() as u64;
        read += u64::from(site.malformed().is_some());
    }

    read
}

pub(super) fn read_declarations(image: &Image) -> u64 {
    let view = DeclarationView::new(image);
    let mut read = view.producers().map(|producer| producer.len() as u64).sum();
    for (name, _) in view.constants() {
        read += u64::from(view.constant(name).is_some());
    }

    read += u64::from(view.constant("").is_some());
    for (address, _) in view.vtables() {
        read += u64::from(view.vtable(address).is_some());
        read += u64::from(view.vtable(ImageAddress::new(address.get() + 1)).is_some());
    }

    read
}

pub(super) fn read_resumes(image: &Image) -> u64 {
    let view = ResumeView::new(image);
    let mut read = view.resume_code().count() as u64;
    for index in 0..8 {
        read += match view.resume_points(CodeInstanceId::new(index)) {
            Some(Ok(points)) => points
                .points
                .iter()
                .map(|point| point.resumption.len() as u64)
                .sum::<u64>(),
            Some(Err(why)) => why.len() as u64,
            None => 0,
        };

        for state in 0..8 {
            read += view
                .held(u64::from(index) * 0x20, state)
                .map_or(0, |held| held.count() as u64);
        }
    }

    read
}

pub(super) fn read_type_facts(image: &Image) -> u64 {
    let mut read = 0_u64;
    let view = FactsView::new(image);
    read += u64::from(view.thread_local_storage());
    read += u64::from(view.symbol_sources().static_table);
    for (name, _) in view.thread_locals() {
        read += u64::from(view.thread_local(name).is_some());
    }

    let view = TypeFactsView::new(image);
    for index in 0..8 {
        let ty = TypeId::new(index);
        read += view.dictionary_index(ty).unwrap_or(1);
        read += u64::from(view.passed_by_value(ty).is_some());
        read += u64::from(view.complex_part("float", u64::from(index)).is_some());
        read += u64::from(
            view.dynamic_layout(ty, type_facts::LayoutChild::Discriminant)
                .is_some(),
        );
    }

    read
}
