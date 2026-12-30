use super::*;

#[test]
#[expect(clippy::too_many_lines, reason = "one check for each field and query")]
fn locations_read_back_as_they_were_pooled() {
    use super::locations::{ExpressionId, LocationListId, LocationTables};

    let mut pool = sample_locations();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let read = LocationTables::new(&image);
    let (expressions, lists) = (
        image.table::<ExpressionRecord>().len(),
        image.table::<LocationListRecord>().len(),
    );
    assert_eq!((expressions, lists), (3, 3));
    assert_eq!(
        read_locations(read, expressions, lists),
        read_locations(pool.tables(), expressions, lists)
    );

    let caller = read.expression(ExpressionId(2));
    assert_eq!(caller.bytes(), [0x98, 0x20, 0, 0x9f]);
    assert_eq!(caller.unit_offset(), Some(0x100));
    assert_eq!(read.unit_language(caller.unit()), Some(gimli::DW_LANG_C11));
    assert_eq!(caller.encoding().format, gimli::Format::Dwarf64);
    assert_eq!(caller.encoding().address_size, 4);
    assert_eq!(caller.base_type(0x10), Some(gimli::ValueType::I64));
    assert_eq!(caller.base_type(0x30), Some(gimli::ValueType::U32));
    assert_eq!(caller.base_type(0x20), None);
    assert_eq!(
        caller.addresses().collect::<Vec<_>>(),
        [(1, 0x1800), (3, 0x2000)]
    );
    assert_eq!(caller.indexed_address(3), Some(0x2000));
    assert_eq!(caller.indexed_address(2), None);
    assert_eq!(
        caller.procedures().collect::<Vec<_>>(),
        [(0x120, None), (0x140, Some(LocationListId(0)))]
    );
    assert!(matches!(
        caller.procedure(0x120),
        Some(super::locations::Procedure::Unlocated)
    ));
    assert_eq!(
        caller
            .procedure(0x140)
            .and_then(super::locations::Procedure::locations)
            .map(|list| list
                .entries()
                .map(|(range, expression)| (range, expression.id()))
                .collect::<Vec<_>>()),
        Some(vec![
            (None, ExpressionId(0)),
            (Some(super::sample::range(0x1000, 0x1010)), ExpressionId(1))
        ])
    );
    assert!(caller.procedure(0x130).is_none());
    let second = read.expression(ExpressionId(1));
    assert_eq!((second.unit_offset(), read.unit_language(1)), (None, None));
    assert!(read.list(LocationListId(2)).is_empty());

    let unit = caller.unit();
    let encoding = caller.encoding();

    let again = pool
        .expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        )
        .unwrap();
    assert_eq!(again, ExpressionId(2));
    let differing = [
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            ENCODING,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            1,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
    ];
    assert_eq!(
        differing.map(Result::unwrap),
        [3, 4, 5, 6].map(ExpressionId)
    );
    assert_eq!(
        pool.list(&[
            (Some(super::sample::range(0x1000, 0x1004)), ExpressionId(2)),
            (None, ExpressionId(0))
        ]),
        Ok(LocationListId(1))
    );
    assert_eq!(
        pool.list(&[
            (None, ExpressionId(0)),
            (Some(super::sample::range(0x1000, 0x1004)), ExpressionId(2))
        ]),
        Ok(LocationListId(3))
    );
}

/// A list as a test writes it: each entry's range, if any, and the row of the
/// expression it names.
type ListSketch = Vec<(Option<(u64, u64)>, usize)>;

fn list_sketch() -> impl proptest::strategy::Strategy<Value = ListSketch> {
    proptest::collection::vec(
        (proptest::option::of((0_u64..4, 1_u64..3)), 0_usize..8),
        0..3,
    )
}

/// Adds `lists` to `pool`, naming the expressions in `ids`.
fn pool_lists(
    pool: &mut super::locations::LocationsBuilder,
    ids: &[super::locations::ExpressionId],
    lists: &[ListSketch],
) -> Vec<super::locations::LocationListId> {
    lists
        .iter()
        .map(|list| {
            let entries = list
                .iter()
                .map(|(range, row)| {
                    let range = range
                        .map(|(start, length)| super::sample::range(start * 4, start * 4 + length));
                    (range, ids[row % ids.len()])
                })
                .collect::<Vec<_>>();
            pool.list(&entries).unwrap()
        })
        .collect()
}

proptest::proptest! {
    /// Absorbing units pools what adding their expressions and lists to one
    /// builder pools, under the same IDs, and later lookups still find it.
    #[test]
    fn absorbing_pools_as_adding_each_does(
        units in proptest::collection::vec(
            (
                proptest::collection::vec(0_u8..6, 1..6),
                proptest::collection::vec(list_sketch(), 0..6),
            ),
            0..6,
        ),
        lookups in proptest::collection::vec(list_sketch(), 0..40),
    ) {
        use super::locations::{ExpressionId, LocationsBuilder};

        let expression = |pool: &mut LocationsBuilder, byte: u8| {
            pool.expression(&[0x30 + byte], 0, ENCODING, &[], &[]).unwrap()
        };
        let mut merged = LocationsBuilder::default();
        let mut each = LocationsBuilder::default();

        for (bytes, lists) in &units {
            let mut unit = LocationsBuilder::default();
            let unit_ids = bytes.iter().map(|byte| expression(&mut unit, *byte)).collect::<Vec<_>>();
            let unit_lists = pool_lists(&mut unit, &unit_ids, lists);
            let (expressions, absorbed) = merged.absorb(&unit).unwrap();

            let ids = bytes.iter().map(|byte| expression(&mut each, *byte)).collect::<Vec<_>>();
            let added = pool_lists(&mut each, &ids, lists);
            proptest::prop_assert_eq!(
                unit_ids.iter().map(|id| expressions[id.0 as usize]).collect::<Vec<_>>(),
                ids
            );
            proptest::prop_assert_eq!(
                unit_lists.iter().map(|id| absorbed[id.0 as usize]).collect::<Vec<_>>(),
                added
            );
        }

        let ids = (0..merged.counts().0)
            .map(|row| ExpressionId(u32::try_from(row).unwrap()))
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            proptest::prop_assert_eq!(
                pool_lists(&mut merged, &ids, &lookups),
                pool_lists(&mut each, &ids, &lookups)
            );
        }

        proptest::prop_assert_eq!(merged.counts(), each.counts());
        let (expressions, lists) = merged.counts();
        proptest::prop_assert_eq!(
            read_locations(merged.tables(), expressions, lists),
            read_locations(each.tables(), expressions, lists)
        );
    }
}

#[test]
fn validation_rejects_locations_that_disagree() {
    assert_malformed(&[
        (
            "an unknown unit flag",
            tampered(
                TableKind::EvaluationUnits,
                |u: &mut [EvaluationUnitRecord]| {
                    u[0].flags |= 0x80;
                },
            ),
            "evaluation unit",
        ),
        (
            "base types out of order",
            tampered(TableKind::BaseTypes, |b: &mut [BaseTypeRecord]| {
                b.swap(0, 1);
            }),
            "evaluation unit",
        ),
        (
            "an empty range",
            tampered(
                TableKind::LocationEntries,
                |e: &mut [LocationEntryRecord]| {
                    e[1].end = e[1].start;
                },
            ),
            "location list",
        ),
        (
            "bytes past the pool",
            tampered(TableKind::Expressions, |x: &mut [ExpressionRecord]| {
                x[2].length = 5.into();
            }),
            "expression",
        ),
    ]);
}

#[test]
fn variables_read_back_as_they_were_encoded() {
    use super::variables::{
        ConstantValue, Metadata, MetadataAbsence, Object, ObjectId, ReturnConvention,
        TypeResolution, ValueDescription, VariableFunctionId, VariableView,
    };

    let input = super::sample::sample_variables();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = VariableView::new(&image);

    assert_eq!(image.table::<ScopeRecord>().len(), 4);
    assert_eq!(image.table::<CodeRange>().len(), 5);

    for (index, expected) in input.objects.iter().enumerate() {
        let object = view.object(ObjectId(u32::try_from(index).unwrap()));
        assert_eq!(object.name(), &*expected.name);
        assert_eq!(object.kind(), expected.kind);
        assert_eq!(object.declaration(), expected.declaration);
        assert!(object.ranges().eq(expected.ranges.iter().copied()));
        let go_declaration = object.go_declaration();
        assert_eq!(go_declaration.as_ref(), expected.go_declaration.as_deref());
        assert_eq!(object.instance(), expected.instance);
        assert_eq!(object.lexical_depth(), expected.lexical_depth);
        assert_eq!(object.type_info(), expected.type_info);
        assert_eq!(object.escaped(), expected.escaped);
        assert_eq!(object.hidden(), expected.hidden);
        assert_eq!(object.coroutine(), expected.coroutine);
        assert_eq!(object.value(), expected.value);
        assert_eq!(object.frame_base(), expected.frame_base);
        assert_eq!(object.malformed(), expected.malformed);
        assert_eq!(object.debug_info_offset(), expected.debug_info_offset);
    }

    let x = view.object(ObjectId(0));
    assert!(x.in_scope(ImageAddress::new(0x100f)) && !x.in_scope(ImageAddress::new(0x1010)));
    assert_eq!(x.location(), Some(super::locations::LocationListId(0)));
    assert_eq!(view.object(ObjectId(4)).location(), None);
    assert_eq!(
        view.object(ObjectId(4)).value(),
        Metadata::Value(ValueDescription::Constant(Box::new(
            ConstantValue::Unsigned(u128::MAX - 1)
        )))
    );

    for (index, expected) in input.functions.iter().enumerate() {
        let function = view.function(VariableFunctionId(u32::try_from(index).unwrap()));
        assert!(
            function
                .objects()
                .map(|object| object.id().0)
                .eq(expected.objects.iter().copied())
        );
        assert_eq!(function.name(), expected.name.as_deref());
        assert_eq!(function.captures(), expected.captures);
        assert_eq!(function.returns(), expected.returns);
    }

    assert_eq!(
        view.function(VariableFunctionId(0)).returns(),
        Some(ReturnConvention::GoRegisters)
    );
    let found = |address| {
        view.function_at(ImageAddress::new(address))
            .map(|f| f.id().0)
    };

    assert_eq!(
        [
            0xfff, 0x1000, 0x1006, 0x100c, 0x100f, 0x1010, 0x2007, 0x2008, 0x3000
        ]
        .map(found),
        [
            None,
            Some(0),
            Some(1),
            Some(0),
            Some(0),
            None,
            Some(0),
            None,
            Some(3)
        ]
    );
    let go = |address| {
        view.go_function(ImageAddress::new(address))
            .map(|f| f.id().0)
    };

    assert_eq!([0x1000, 0x1004, 0x1008].map(go), [Some(1), Some(1), None]);
    assert!(view.globals().map(Object::name).eq(["g"]));
    assert_eq!(view.global(0).map(Object::id), Some(ObjectId(2)));
    assert!(view.global(1).is_none());
    let at = |offset| view.object_at_offset(offset).map(|object| object.id().0);
    assert_eq!(
        [0x30, 0x40, 0x50, 0x41].map(at),
        [Some(5), Some(0), Some(3), None]
    );
    assert_eq!(
        view.procedure(0x80),
        Some(Metadata::Absent(MetadataAbsence::NoLocation))
    );
    assert_eq!(view.procedure(0x70), Some(Metadata::Malformed("m".into())));
    assert_eq!(view.procedure(0x60), None);
    assert!(matches!(
        view.object(ObjectId(1)).type_info(),
        TypeResolution::Malformed(why) if &*why == "no type"
    ));
    assert_eq!(view.object(ObjectId(1)).type_id(), None);
}

fn functions_are_found_where_their_code_holds_the_address(
    functions: Vec<Vec<(u64, u64)>>,
    addresses: Vec<u64>,
) -> Result<(), proptest::test_runner::TestCaseError> {
    use super::variables::{Function, VariableView, Variables, add_to};

    let functions = functions
        .into_iter()
        .map(|ranges| Function {
            ranges: ranges
                .into_iter()
                .map(|(start, length)| super::sample::range(start, start + length))
                .collect(),
            objects: Vec::new(),
            name: None,
            captures: Ok(Vec::new()),
            returns: None,
        })
        .collect::<Vec<_>>();
    let mut starts = std::collections::BTreeMap::<u64, Vec<usize>>::new();

    for (index, function) in functions.iter().enumerate() {
        for range in function.ranges.iter() {
            starts.entry(range.start.get()).or_default().push(index);
        }
    }

    let input = Variables {
        functions: functions.clone(),
        ..Variables::default()
    };
    let index = input.function_index().unwrap();
    let mut builder = Builder::new(TARGET);
    let mut strings = StringsBuilder::default();
    add_to(
        &mut builder,
        &mut strings,
        Variables {
            functions: functions.clone(),
            ..Variables::default()
        },
    )
    .unwrap();
    builder.bytes(TableKind::Strings, strings.into_bytes());

    let empty = functions
        .iter()
        .any(|function| function.ranges.iter().any(|range| range.start >= range.end));
    let sealed = builder.seal(Limits::default());
    if empty {
        proptest::prop_assert!(
            matches!(&sealed, Err(ImageError::Malformed(why)) if why.contains("empty")),
            "{:?}",
            sealed.err()
        );
    }
    let image = sealed.ok();
    let view = image.as_ref().map(VariableView::new);

    for address in addresses {
        let expected = starts
            .range(..=address)
            .rev()
            .flat_map(|(_, functions)| functions.iter().copied())
            .find(|index| {
                functions[*index]
                    .ranges
                    .iter()
                    .any(|range| range.contains(ImageAddress::new(address)))
            });
        if let Some(view) = view {
            let found = view
                .function_at(ImageAddress::new(address))
                .map(|function| function.id().0 as usize);
            proptest::prop_assert_eq!(found, expected, "at {:#x}", address);
        }

        let before = index.function_at(ImageAddress::new(address));
        proptest::prop_assert!(
            match (before, expected) {
                (Some(before), Some(found)) =>
                    std::ptr::eq(before, std::ptr::from_ref(&input.functions[found])),
                (before, found) => before.is_none() && found.is_none(),
            },
            "before sealing, at {:#x}",
            address
        );
    }
    Ok(())
}

#[test]
fn a_later_start_that_ends_first_leaves_the_earlier_function_found() {
    functions_are_found_where_their_code_holds_the_address(
        vec![vec![(22, 18)], vec![(18, 22), (23, 1)]],
        vec![24],
    )
    .unwrap();
}

use proptest::strategy::{Just, Strategy as _};

const REGIONS: [u64; 2] = [0, u64::MAX - 86];

proptest::proptest! {
    #[test]
    fn a_function_is_found_where_its_code_holds_the_address(
        (functions, addresses) in proptest::sample::select(REGIONS.to_vec()).prop_flat_map(|region| (
            proptest::collection::vec(
                proptest::collection::vec(
                    (0_u64..64, proptest::prop_oneof![1 => Just(0), 15 => 1_u64..24])
                        .prop_map(move |(offset, length)| (region + offset, length)),
                    0..3,
                ),
                0..8,
            ),
            proptest::collection::vec(
                (0_u64..96).prop_map(move |offset| region.saturating_add(offset)),
                1..16,
            ),
        )),
    ) {
        functions_are_found_where_their_code_holds_the_address(functions, addresses)?;
    }
}

#[test]
fn globals_read_back_with_their_names() {
    use super::variables::{ObjectId, VariableView};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = VariableView::new(&image);
    assert_eq!(view.global_count(), 1);
    let global = view.global_entry(0).unwrap();
    assert_eq!(global.object.id(), ObjectId(2));
    assert_eq!(
        (global.qualified_name, global.linkage_name, global.external),
        ("ns::g", Some("_ZN2ns1gE"), true)
    );
    assert!(view.global_entry(1).is_none());
}

#[test]
fn validation_rejects_variables_that_disagree() {
    assert_malformed(&[
        (
            "empty code",
            tampered(TableKind::ScopeRanges, |r: &mut [CodeRange]| {
                r[0].end = r[0].start;
            }),
            "code is empty",
        ),
        (
            "code past the table",
            tampered(TableKind::Scopes, |s: &mut [ScopeRecord]| {
                s[0].ranges.count = 9.into();
            }),
            "scope",
        ),
        (
            "an unknown kind",
            tampered(TableKind::DataObjects, |o: &mut [ObjectRecord]| {
                o[0].kind = 5;
            }),
            "data object",
        ),
        (
            "a wrong prefix",
            tampered(
                TableKind::FunctionStarts,
                |s: &mut [FunctionStartRecord]| {
                    s[1].prefix_max_end = 0x100c.into();
                },
            ),
            "function starts",
        ),
    ]);
}

#[test]
fn calls_read_back_as_they_were_encoded() {
    use super::calls::{CallView, SiteId};

    let input = super::sample::sample_calls();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = CallView::new(&image);

    for (index, expected) in (0_u32..).zip(&input.functions) {
        let function = view.function(index);
        assert_eq!(function.name(), expected.name);
        assert_eq!(function.frame_base(), expected.frame_base);
        assert_eq!(
            function.tail_calls_described(),
            expected.tail_calls_described
        );
        assert!(
            function
                .tail_calls()
                .map(|site| site.0)
                .eq(expected.tail_calls.iter().copied())
        );
    }

    for (index, expected) in (0_u32..).zip(&input.sites) {
        let site = view.site(SiteId(index)).unwrap();
        assert_eq!(site.function(), expected.function);
        assert_eq!(site.return_address(), expected.return_address);
        assert_eq!(site.target(), expected.target);
        assert_eq!(site.enters(), expected.enters);
        assert_eq!(site.jump(), expected.jump);
        assert!(site.parameters().eq(expected.parameters.iter().copied()));
        assert_eq!(site.malformed(), expected.malformed);
    }

    assert!(view.site(SiteId(5)).is_none());
    let returning = |address| {
        view.returning_to(ImageAddress::new(address))
            .map(|site| site.0)
            .collect::<Vec<_>>()
    };

    assert_eq!(returning(0x1008), [0, 3]);
    assert_eq!(returning(0x1004), [4]);
    assert_eq!(returning(0x1005), [0; 0]);
    assert_eq!(returning(0x2000), [0; 0]);
}

#[test]
fn a_calling_function_the_image_lacks_describes_no_tail_calls() {
    use super::calls::CallView;

    let image = Builder::new(TARGET).seal(Limits::default()).unwrap();
    let function = CallView::new(&image).function(0);
    assert!(!function.tail_calls_described());
    assert_eq!(function.tail_calls().len(), 0);
    assert_eq!(function.name(), None);
}

#[test]
fn validation_rejects_calls_that_disagree() {
    assert_malformed(&[
        (
            "an unknown flag",
            tampered(
                TableKind::CallingFunctions,
                |f: &mut [CallingFunctionRecord]| {
                    f[0].flags = 2;
                },
            ),
            "calling",
        ),
        (
            "a value of no expression",
            tampered(
                TableKind::SiteParameters,
                |p: &mut [SiteParameterRecord]| {
                    p[0].value = 3.into();
                },
            ),
            "parameter",
        ),
        (
            "an unknown target",
            tampered(TableKind::CallSites, |s: &mut [CallSiteRecord]| {
                s[0].target_kind = 5;
            }),
            "call site is",
        ),
        (
            "returns out of order",
            tampered(TableKind::CallReturns, |r: &mut [Keyed]| r.swap(0, 1)),
            "where calls return",
        ),
    ]);
}

#[test]
fn type_facts_read_back_by_their_keys() {
    use super::locations::ExpressionId;
    use super::type_facts::{LayoutChild, TypeFactsView};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = TypeFactsView::new(&image);
    let ty = microscope_core::TypeId::new;
    assert_eq!(
        [0, 2, 3, 5].map(|id| view.dictionary_index(ty(id))),
        [None, Some(1), None, Some(0)]
    );
    assert_eq!(
        [1, 2, 4].map(|id| view.passed_by_value(ty(id))),
        [Some(true), None, Some(false)]
    );
    assert_eq!(view.complex_part("float", 4), Some(ty(1)));
    assert_eq!(view.complex_part("double", 8), Some(ty(2)));
    assert_eq!(view.complex_part("float", 8), Some(ty(3)));
    assert_eq!(view.complex_part("float", 16), None);
    assert_eq!(view.complex_part("long double", 8), None);
    let layout = |aggregate, child| view.dynamic_layout(ty(aggregate), child);
    assert_eq!(layout(4, LayoutChild::Discriminant), Some(ExpressionId(0)));
    assert_eq!(layout(4, LayoutChild::Member(1)), Some(ExpressionId(2)));
    assert_eq!(layout(4, LayoutChild::Base(1)), None);
    assert_eq!(
        layout(
            1,
            LayoutChild::VariantMember {
                variant: 1,
                member: 0
            }
        ),
        Some(ExpressionId(1))
    );
    assert_eq!(
        layout(
            1,
            LayoutChild::VariantMember {
                variant: 0,
                member: 1
            }
        ),
        None
    );
}

#[test]
fn validation_rejects_type_facts_that_disagree() {
    assert_malformed(&[
        (
            "indices out of order",
            tampered(
                TableKind::DictionaryIndices,
                |f: &mut [TypeFactRecord]| {
                    f.swap(0, 1);
                },
            ),
            "type fact",
        ),
        (
            "a part of no type",
            tampered(TableKind::ComplexParts, |p: &mut [ComplexPartRecord]| {
                p[0].ty = 999.into();
            }),
            "complex",
        ),
        (
            "an unknown child",
            tampered(
                TableKind::DynamicLayouts,
                |l: &mut [DynamicLayoutRecord]| {
                    l[2].kind = 8;
                },
            ),
            "run-time layout",
        ),
    ]);
}

#[test]
fn declarations_read_back_by_name_and_address() {
    use super::declarations::DeclarationView;
    use microscope_core::IntegerValue::{Signed, Unsigned};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = DeclarationView::new(&image);
    assert_eq!(view.constant("runtime._Grunning"), Some(Signed(-1)));
    assert_eq!(view.constant("max"), Some(Unsigned(u128::MAX)));
    assert_eq!(view.constant("min"), Some(Signed(i128::MIN)));
    assert_eq!(view.constant("runtime"), None);
    assert!(
        view.constants()
            .map(|(name, _)| name)
            .eq(["max", "min", "runtime._Grunning"])
    );
    let vtable = |address| {
        view.vtable(ImageAddress::new(address))
            .map(microscope_core::TypeId::get)
    };

    assert_eq!(
        [0x5000, 0x6000, 0x5001].map(vtable),
        [Some(1), Some(0), None]
    );
    assert_eq!(view.vtables().len(), 2);
    assert!(view.producers().eq(["rustc", "clang"]));
}

#[test]
fn validation_rejects_declarations_that_disagree() {
    use super::declarations::DeclarationsBlob;

    let decl = |change: fn(&mut DeclarationsBlob)| tampered_rkyv(TableKind::Declarations, change);
    assert_malformed(&[
        (
            "constants out of order",
            decl(|d| d.constants.swap(0, 1)),
            "named constant",
        ),
        (
            "a constant name past the pool",
            decl(|d| d.constants[0].name = 9999),
            "named constant",
        ),
        (
            "a vtable of no type",
            decl(|d| d.vtables[0].1 = 999),
            "vtable",
        ),
        (
            "duplicate producers",
            decl(|d| d.producers.push(d.producers[0])),
            "producer",
        ),
    ]);
}

#[test]
fn resumes_read_back_by_instance_and_state() {
    use super::resumes::ResumeView;
    use super::sample::sample_resumes;

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = ResumeView::new(&image);
    let given = sample_resumes();
    let instance = CodeInstanceId::new;
    assert_eq!(
        view.resume_points(instance(0)),
        Some(given.points[1].1.clone())
    );
    assert_eq!(
        view.resume_points(instance(3)),
        Some(Err("an indirect dispatch".into()))
    );
    assert_eq!(view.resume_points(instance(1)), None);
    assert_eq!(view.resume_points(instance(9)), None);
    assert_eq!(
        view.resume_code()
            .map(|(code, instance)| (code.start.get(), code.end.get(), instance.get()))
            .collect::<Vec<_>>(),
        [
            (0x1000, 0x1002, 0),
            (0x1002, 0x1004, 0),
            (0x1008, 0x100c, 0),
            (0x2000, 0x2004, 0)
        ],
        "empty code is left out, and an undecodable instance has none"
    );
    let held = |offset, state| {
        view.held(offset, state).map(|held| {
            held.map(|code| (code.start.get(), code.end.get()))
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(held(0x40, 3), Some(vec![(0x100c, 0x1010)]));
    assert_eq!(
        held(0x40, 4),
        Some(vec![(0x100c, 0x1010), (0x2000, 0x2008)])
    );
    assert_eq!(held(0x20, 3), Some(vec![]));
    assert_eq!(held(0x20, 4), None);
    assert_eq!(held(0x40, 0), None);
}

#[test]
fn validation_rejects_resumes_that_disagree() {
    let resume = |change: fn(&mut [ResumeRecord])| tampered(TableKind::Resumes, change);
    assert_malformed(&[
        (
            "instances out of order",
            resume(|r| r.swap(0, 1)),
            "resume points",
        ),
        (
            "points past the table",
            resume(|r| r[0].points.count = 4.into()),
            "resume points",
        ),
        (
            "held out of order",
            tampered(TableKind::Held, |h: &mut [HeldRecord]| h.swap(0, 1)),
            "held range",
        ),
    ]);

    tampered(TableKind::ResumeRanges, |r: &mut [CodeRange]| {
        r[0].end = 0.into();
    })
    .unwrap();
}

#[test]
fn a_type_table_finds_the_coroutines_the_graph_holds() {
    use std::sync::Arc;

    use microscope_core::{
        ModuleImageId, RecordKind, TypeId, TypeInfo, TypeKind, TypeNode, TypeReference,
    };

    let image = ModuleImageId::new(0);
    let reference = |id| TypeReference {
        image,
        id: TypeId::new(id),
    };

    let node = |id, name: &str, kind| {
        TypeNode::Resolved(TypeInfo {
            reference: reference(id),
            name: name.into(),
            byte_size: Some(8),
            kind,
            identity: None,
        })
    };

    let record = TypeKind::Record {
        kind: RecordKind::Struct,
        members: [].into(),
        bases: [].into(),
        incomplete: false,
    };

    let nodes = vec![
        node(0, "{async_fn_env#0}", record.clone()),
        node(
            1,
            "{async_block_env#1}",
            TypeKind::Pointer {
                target: Some(reference(0)),
                address_class: 0,
            },
        ),
        TypeNode::Malformed {
            reference: reference(2),
            description: "{async_fn_env#2}".into(),
        },
        node(3, "plain", record.clone()),
        node(4, "{async_closure_env#0}", record),
    ];
    let mut builder = Builder::new(TARGET);
    let mut strings = StringsBuilder::default();

    super::types::add_to(
        &mut builder,
        &mut strings,
        &super::types::Types {
            nodes: &nodes,
            classes: &[0, 1, 2, 3, 4],
        },
    )
    .unwrap();
    builder.bytes(TableKind::Strings, strings.into_bytes());
    let table = TypeTable::new(Arc::new(builder.seal(Limits::default()).unwrap()), image);
    let expected = crate::debug_info::coroutines::normalize(&nodes);
    assert_eq!(
        expected.keys().copied().collect::<Vec<_>>(),
        [TypeId::new(0), TypeId::new(4)]
    );

    for id in 0..5 {
        let id = TypeId::new(id);
        assert_eq!(
            table
                .coroutine(id)
                .map(|found| found.cloned().map_err(Arc::clone)),
            expected.get(&id).cloned(),
            "{id:?}"
        );
    }
}

#[test]
fn header_round_trips_target_os() {
    for target in [
        microscope_core::TargetDescription::X86_64,
        microscope_core::TargetDescription::AARCH64_LINUX,
        microscope_core::TargetDescription::AARCH64_MACOS,
    ] {
        let image = Builder::new(target).seal(Limits::default()).unwrap();
        let reopened = reopen(image.as_bytes()).unwrap();
        assert_eq!(reopened.target(), target);
    }
}
