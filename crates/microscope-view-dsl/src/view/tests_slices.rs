use super::ViewSet;
use super::tests::{bound, ints, place};
use microscope_core::{BaseTypeEncoding as E, SourceLanguage};
use microscope_expr::eval::fake::World;

#[test]
fn visualize_inputs_accept_array_slices_and_report_bounds_errors() {
    let mut world = World::new();
    let i32_ty = world.base("int", E::Signed, 4);
    let arr_ty = world.array(i32_ty, &[5]);
    let box_ty = world.record(
        "Buf",
        28,
        &[
            ("items", arr_ty, 0),
            ("count", i32_ty, 20),
            ("start", i32_ty, 24),
        ],
    );
    world.identify(box_ty, SourceLanguage::Cpp, &[], "Buf", Vec::new());

    let make = |count: i32, start: i32| {
        let mut raw = ints([10, 20, 30, 40, 50]);
        raw.extend_from_slice(&count.to_le_bytes());
        raw.extend_from_slice(&start.to_le_bytes());
        raw
    };
    world.variable("normal", box_ty, &make(3, 1));
    world.variable("empty", box_ty, &make(0, 0));
    world.variable("over", box_ty, &make(9, 0));
    world.variable("neg", box_ty, &make(-2, 0));

    let src = "\
microscope-views 1
extend c++ Buf {
    visualize \"line-plot\" {
        dotdot = items[0..count]
        prefix = items[:count]
        suffix = items[start:]
        mid = items[start..count]
    }
}
";
    let views = ViewSet::new([("buf.views", src)]);
    assert!(views.errors().is_empty(), "{:?}", views.errors());

    let eval = |world: &mut World, var: &str| {
        let bound = bound(world, &views, var);
        let this = place(world, var);
        super::run::inputs(&bound, 0, world, this).expect("inputs")
    };

    let normal = eval(&mut world, "normal");
    assert_eq!(normal.len(), 4);
    for (idx, (want_name, want_start, want_count, want_path)) in [
        ("dotdot", 0_u64, 3_u64, Some("items")),
        ("prefix", 0, 3, Some("items")),
        ("suffix", 1, 4, Some("items")),
        ("mid", 1, 2, Some("items")),
    ]
    .into_iter()
    .enumerate()
    {
        let (name, input, path) = &normal[idx];
        assert_eq!(name.as_ref(), want_name);
        assert_eq!(path.as_deref(), want_path);
        match input {
            super::run::Input::Range { start, count, .. } => {
                assert_eq!((*start, *count), (want_start, want_count), "{want_name}");
            }
            other => panic!("{want_name}: expected Range, got {other:?}"),
        }
    }

    let empty = eval(&mut world, "empty");
    match &empty[0].1 {
        super::run::Input::Range { start, count, .. } => assert_eq!((*start, *count), (0, 0)),
        other => panic!("empty: expected Range, got {other:?}"),
    }

    let over = eval(&mut world, "over");
    match &over[0].1 {
        super::run::Input::Problem(msg) => {
            assert!(
                msg.contains('9') && msg.contains('5'),
                "bounds error should name both numbers: {msg}"
            );
        }
        other => panic!("over: expected Problem, got {other:?}"),
    }

    let neg = eval(&mut world, "neg");
    match &neg[0].1 {
        super::run::Input::Problem(msg) => {
            assert!(
                msg.contains("-2") && msg.contains('5'),
                "negative bounds error should name both numbers: {msg}"
            );
        }
        other => panic!("neg: expected Problem, got {other:?}"),
    }
}
