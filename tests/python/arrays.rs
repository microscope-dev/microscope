use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use microscope::{
    ExpressionErrorKind, NumberKind, ValueChildRelationship, ValueChildren, ValueChildrenReference,
    VariableState,
};

use crate::expressions::{
    Case, agrees, all_children, check, local, outcome, refuses, reported_results,
};
use crate::locals::{Stop, presented, reported_locals};
use crate::session::PythonSession;
use crate::support::python;

const NUMPY: [&str; 3] = ["3.12", "3.13", "3.14"];

const CASES: &[Case] = &[
    agrees("len(floats)"),
    agrees("len(grid)"),
    agrees("len(empty)"),
    agrees("len(tagged)"),
    agrees("len(scalar)"),
    agrees("len(complex_numbers)"),
    agrees("floats"),
    agrees("grid"),
    agrees("floats[0]"),
    agrees("floats[-1]"),
    agrees("grid[1]"),
    agrees("grid[1, 2]"),
    agrees("grid[1][2]"),
    agrees("floats.shape"),
    agrees("grid.shape"),
    agrees("grid.ndim"),
    agrees("grid.size"),
    agrees("floats[0] + 1"),
    agrees("grid[1, 2] > 5"),
    refuses("floats == floats", ExpressionErrorKind::Unsupported),
];

fn numpy_directory(interpreter: &str) -> PathBuf {
    let site = python::interpreter(interpreter).with_file_name("site");
    assert!(
        site.join("numpy").is_dir(),
        "{interpreter}: the flake gives no numpy at {}",
        site.display()
    );
    site
}

fn reported_children(truth: &[Vec<String>]) -> BTreeMap<&str, Vec<&str>> {
    let mut locals: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for fields in truth.iter().filter(|fields| fields[0] == "child") {
        locals
            .entry(fields[1].as_str())
            .or_default()
            .push(fields[2].as_str());
    }

    locals
}

fn children_of(state: &VariableState) -> Arc<ValueChildrenReference> {
    match state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } => match &presentation.children {
            ValueChildren::Available(children) => Arc::clone(children),
            children => panic!("no children: {children:?}"),
        },
        state => panic!("not presented: {state:?}"),
    }
}

async fn numbers(
    stop: &Stop<'_>,
    reference: Arc<ValueChildrenReference>,
) -> Option<microscope::Numbers> {
    stop.scenario
        .operation(
            "numbers",
            stop.scenario
                .handle()
                .numbers(reference, microscope::MAX_DRAWING_BYTES),
        )
        .await
}

#[tokio::test]
async fn each_array_shows_its_elements_and_reads_its_numbers_at_once() {
    for interpreter in NUMPY {
        let site = numpy_directory(interpreter);
        let mut arguments = vec![site.to_str().expect("a UTF-8 path")];
        arguments.extend(CASES.iter().map(|case| case.python));
        let mut session = PythonSession::launch(interpreter, "arrays.py", &arguments).await;
        let truth = session.stop_at("parked").await;
        let printer = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let mut lies = Vec::new();

        let variables = stop.variables(printer, "values").await;
        let locals = reported_locals(&truth);
        let reported = locals
            .get(&(printer, "values".to_owned()))
            .filter(|reported| !reported.is_empty())
            .unwrap_or_else(|| panic!("{}: CPython reported no values frame", stop.context));

        for (name, text) in reported {
            let variable = local(&variables, name, &stop);
            if presented(&variable.state) != Some(text.as_str()) {
                lies.push(format!(
                    "{name} is {:?} where CPython reported {text}",
                    variable.state
                ));
            }
        }

        let children = reported_children(&truth);
        assert!(
            !children.is_empty(),
            "{}: CPython reported no children",
            stop.context
        );

        for (name, reported) in children {
            let variable = local(&variables, name, &stop);
            let shown: Vec<String> = all_children(&stop, &variable.state)
                .await
                .iter()
                .filter(|child| {
                    matches!(child.relationship, ValueChildRelationship::Element { .. })
                })
                .map(|child| {
                    presented(&child.state)
                        .map_or_else(|| format!("{:?}", child.state), str::to_owned)
                })
                .collect();
            if shown != reported {
                lies.push(format!(
                    "{name}: children {shown:?} where CPython reported {reported:?}"
                ));
            }
        }

        bulk(&stop, &variables, &mut lies).await;

        let results = reported_results(&truth);
        let at = stop.frame(printer, "values").await;

        for case in CASES {
            let reported = results.get(case.python).unwrap_or_else(|| {
                panic!("{}: CPython gave nothing for {}", stop.context, case.python)
            });
            let outcome = outcome(&stop, at, case.microscope).await;
            if let Err(lie) = check(case, reported, &outcome) {
                lies.push(lie);
            }
        }

        drawn(&stop, printer, &mut lies).await;
        assert!(lies.is_empty(), "{}:\n{}", stop.context, lies.join("\n"));
        session.shutdown().await;
    }
}

async fn bulk(stop: &Stop<'_>, variables: &[microscope::Variable], lies: &mut Vec<String>) {
    let state = |name: &str| local(variables, name, stop).state.clone();
    let floats = numbers(stop, children_of(&state("floats"))).await;
    let expected: Vec<u8> = [1.5_f64, -2.0, 0.1, 1e16]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();

    match floats {
        Some(read) if read.kind == NumberKind::F64 && read.count == 4 => {
            if *read.bytes != *expected {
                lies.push(format!("floats read {:?}", read.bytes));
            }
        }
        other => lies.push(format!("floats read at once as {other:?}")),
    }

    let singles = numbers(stop, children_of(&state("singles"))).await;
    if !singles.is_some_and(|read| read.kind == NumberKind::F32 && read.count == 3) {
        lies.push("singles are not read at once as float32s".to_owned());
    }

    let long = numbers(stop, children_of(&state("long"))).await;
    if long.is_none_or(|read| read.count != 100) {
        lies.push("long's 100 numbers are not read at once".to_owned());
    }

    for name in [
        "strided",
        "backwards",
        "grid",
        "transposed",
        "flags",
        "listed",
    ] {
        let read = numbers(stop, children_of(&state(name))).await;
        if read.is_some() {
            lies.push(format!(
                "{name}'s numbers do not lie next to each other: {read:?}"
            ));
        }
    }

    let row = |name: &'static str| {
        let state = state(name);
        async move {
            let rows = all_children(stop, &state).await;
            let row = rows
                .get(1)
                .unwrap_or_else(|| panic!("{name} has no second row"));
            numbers(stop, children_of(&row.state)).await
        }
    };

    match row("grid").await {
        Some(read) if read.kind == NumberKind::I32 && read.count == 4 => {
            let expected: Vec<u8> = (4_i32..8).flat_map(i32::to_le_bytes).collect();
            if *read.bytes != *expected {
                lies.push(format!("grid[1] read {:?}", read.bytes));
            }
        }
        other => lies.push(format!("grid[1] read at once as {other:?}")),
    }

    if let Some(read) = row("transposed").await {
        lies.push(format!("transposed[1] is read at once: {read:?}"));
    }
}

async fn drawn(stop: &Stop<'_>, printer: u64, lies: &mut Vec<String>) {
    let handle = stop.scenario.handle();
    let errors = stop
        .scenario
        .operation(
            "load views",
            handle.load_views(
                &[(
                    "arrays.views",
                    "microscope-views 1\nview python numpy::ndarray {\n    visualize \"line-plot\" { values = self }\n}\n",
                )],
                &[],
                &[],
            ),
        )
        .await;
    assert!(errors.is_empty(), "the view loads: {errors:?}");

    let variables = stop.variables(printer, "values").await;
    let floats = local(&variables, "floats", stop);
    let VariableState::Available {
        presentation: Some(presentation),
        ..
    } = &floats.state
    else {
        lies.push(format!("floats is not presented: {:?}", floats.state));
        return;
    };

    if presentation.summary.as_ref() != "array([1.5, -2.0, 0.1, 1e+16], dtype=float64)" {
        lies.push(format!(
            "a view without show changes floats: {}",
            presentation.summary
        ));
    }

    let [drawing] = &*presentation.visualizers else {
        lies.push(format!("floats offers {:?}", presentation.visualizers));
        return;
    };

    let inputs = stop
        .scenario
        .operation(
            "visualizer inputs",
            handle.visualizer_inputs(
                Arc::clone(&drawing.inputs),
                microscope::InspectionLimits::default(),
            ),
        )
        .await;
    let [input] = &*inputs.inputs else {
        lies.push(format!("the drawing's inputs are {:?}", inputs.inputs));
        return;
    };

    let microscope::VisualizerValue::Value(value) = &input.value else {
        lies.push(format!("`values` is {:?}", input.value));
        return;
    };

    let read = numbers(stop, children_of(&value.state)).await;
    if !read.is_some_and(|read| read.kind == NumberKind::F64 && read.count == 4) {
        lies.push("the drawing's values are not read at once".to_owned());
    }
}

const C_SUBCLASSES_SOURCE: &str = r#"
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <datetime.h>
#include <stdint.h>

typedef struct {
    PyDateTime_DateTime base;
    int64_t extra_ns;
} CDateTimeObject;

typedef struct {
    PyDateTime_Delta base;
    int64_t extra_ns;
} CTimeDeltaObject;

static PyType_Slot empty_slots[] = { {0, NULL} };

static PyType_Spec cdatetime_spec = {
    .name = "c_subclasses.CDateTime",
    .basicsize = (int)sizeof(CDateTimeObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = empty_slots,
};

static PyType_Spec ctimedelta_spec = {
    .name = "c_subclasses.CTimeDelta",
    .basicsize = (int)sizeof(CTimeDeltaObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = empty_slots,
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "c_subclasses",
    .m_size = -1,
};

PyMODINIT_FUNC PyInit_c_subclasses(void) {
    PyDateTime_IMPORT;
    if (!PyDateTimeAPI) return NULL;
    PyObject *m = PyModule_Create(&module_def);
    if (!m) return NULL;
    PyObject *dt_bases = PyTuple_Pack(1, (PyObject *)PyDateTimeAPI->DateTimeType);
    PyObject *dt_type = PyType_FromSpecWithBases(&cdatetime_spec, dt_bases);
    Py_DECREF(dt_bases);
    if (!dt_type) { Py_DECREF(m); return NULL; }
    PyObject *td_bases = PyTuple_Pack(1, (PyObject *)PyDateTimeAPI->DeltaType);
    PyObject *td_type = PyType_FromSpecWithBases(&ctimedelta_spec, td_bases);
    Py_DECREF(td_bases);
    if (!td_type) { Py_DECREF(dt_type); Py_DECREF(m); return NULL; }
    if (PyModule_AddObject(m, "CDateTime", dt_type) < 0
        || PyModule_AddObject(m, "CTimeDelta", td_type) < 0) {
        Py_DECREF(dt_type);
        Py_DECREF(td_type);
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
"#;

fn compile_c_subclasses(interpreter: &str, dir: &std::path::Path) {
    let source = dir.join("c_subclasses.c");
    std::fs::write(&source, C_SUBCLASSES_SOURCE).expect("write c_subclasses.c");
    let info = python::command(interpreter)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_path('include'))",
        ])
        .output()
        .expect("query python include path");
    assert!(info.status.success(), "query sysconfig failed");
    let text = String::from_utf8(info.stdout).expect("utf-8 sysconfig");
    let include = text.trim();
    let output = dir.join("c_subclasses.so");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-O2", "-I", include])
        .arg(&source)
        .arg("-o")
        .arg(&output)
        .status()
        .expect("run cc");
    assert!(
        status.success(),
        "{interpreter}: compiling c_subclasses failed"
    );
}

#[tokio::test]
async fn masked_arrays_and_c_field_subclasses_never_print_wrong_values() {
    for interpreter in NUMPY {
        let site = numpy_directory(interpreter);
        let scratch = crate::support::ScratchDir::new("py-subclasses");
        compile_c_subclasses(interpreter, scratch.path());
        let args = [
            site.to_str().expect("utf-8 site"),
            scratch.path().to_str().expect("utf-8 scratch"),
        ];
        let mut session =
            PythonSession::launch(interpreter, "masked_and_subclasses.py", &args).await;
        let truth = session.stop_at("parked").await;
        let printer = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let variables = stop.variables(printer, "values").await;

        // Masked arrays indicate masked items with `--` instead of leaking unmasked numbers.
        assert_eq!(
            presented(&local(&variables, "ma", &stop).state),
            Some("masked_array([1, --, 3], dtype=int64)"),
            "{}: 1D masked_array summary",
            stop.context
        );
        let ma_children: Vec<String> = all_children(&stop, &local(&variables, "ma", &stop).state)
            .await
            .iter()
            .filter(|child| matches!(child.relationship, ValueChildRelationship::Element { .. }))
            .map(|child| {
                presented(&child.state).map_or_else(|| format!("{:?}", child.state), str::to_owned)
            })
            .collect();
        assert_eq!(
            ma_children,
            vec!["1", "--", "3"],
            "{}: 1D masked_array children",
            stop.context
        );
        assert!(
            numbers(&stop, children_of(&local(&variables, "ma", &stop).state))
                .await
                .is_none(),
            "{}: masked array must not expose raw unmasked bulk numbers",
            stop.context
        );
        assert_eq!(
            presented(&local(&variables, "ma2", &stop).state),
            Some("masked_array([[1, --], [--, 4]], dtype=int64)"),
            "{}: 2D masked_array summary",
            stop.context
        );
        assert_eq!(
            presented(&local(&variables, "ma_all", &stop).state),
            Some("masked_array([--, --, --], dtype=int64)"),
            "{}: all-masked masked_array summary",
            stop.context
        );
        assert_eq!(
            presented(&local(&variables, "ma_none", &stop).state),
            Some("masked_array([1, 2, 3], dtype=int64)"),
            "{}: nomask masked_array summary",
            stop.context
        );

        // Heap types adding C fields (like Cython/pandas NaTType/Timestamp/Timedelta)
        // print their type & address rather than bogus base-class values.
        for (name, type_prefix) in [
            ("c_dt", "<c_subclasses.CDateTime object at 0x"),
            ("c_dt_sub", "<__main__.PySubCDateTime object at 0x"),
            ("c_td", "<c_subclasses.CTimeDelta object at 0x"),
        ] {
            let shown = presented(&local(&variables, name, &stop).state)
                .unwrap_or_else(|| panic!("{}: {name} not presented", stop.context));
            assert!(
                shown.starts_with(type_prefix) && shown.ends_with('>'),
                "{}: {name} should print type & address starting with `{type_prefix}`, got `{shown}`",
                stop.context
            );
        }

        // Pure-Python subclasses (with or without __slots__) still decode their base cleanly.
        for (name, expected) in [
            ("py_dt", "PyDate(2024, 1, 2, 3, 4, 5)"),
            ("py_dt_slots", "PyDateSlots(2024, 1, 2, 3, 4, 5)"),
        ] {
            assert_eq!(
                presented(&local(&variables, name, &stop).state),
                Some(expected),
                "{}: pure-Python subclass {name} should still format as datetime",
                stop.context
            );
        }

        session.shutdown().await;
    }
}

#[tokio::test]
async fn numpy_scalars_extended_dtypes_and_array_expressions_work() {
    for interpreter in NUMPY {
        let site = numpy_directory(interpreter);
        let args = [site.to_str().expect("utf-8 site")];
        let mut session = PythonSession::launch(interpreter, "numpy_exprs.py", &args).await;
        let truth = session.stop_at("parked").await;
        let printer = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let variables = stop.variables(printer, "inspect_numpy").await;
        let at = stop.frame(printer, "inspect_numpy").await;

        // NumPy scalars decode cleanly by type (never `<numpy.float64 object at 0x...>`).
        for (name, expected) in [
            ("s_bool", "True"),
            ("s_i8", "-7"),
            ("s_u64", "99"),
            ("s_f16", "1.5"),
            ("s_f32", "2.5"),
            ("s_f64", "3.5"),
            ("s_c64", "(1+2j)"),
            ("s_c128", "(1.5-2.5j)"),
            ("s_str", "'hello'"),
            ("s_bytes", "b'abc'"),
            ("s_dt", "2025-01-15"),
            ("s_td", "5 days"),
            ("s_nat", "NaT"),
        ] {
            assert_eq!(
                presented(&local(&variables, name, &stop).state),
                Some(expected),
                "{}: scalar {name}",
                stop.context
            );
        }

        // Extended array dtypes decode their elements cleanly.
        for (name, expected) in [
            ("f16_arr", "array([1.5, -2.0], dtype=float16)"),
            ("c64_arr", "array([(1+2j), (-0-3j)], dtype=complex64)"),
            ("c128_arr", "array([(1.5-2.5j), (4+0j)], dtype=complex128)"),
            ("str_arr", "array(['alpha', 'beta'], dtype=<U5)"),
            ("bytes_arr", "array([b'hi', b'xyz'], dtype=|S3)"),
            ("dt_arr", "array([2025-01-15, NaT], dtype=datetime64[D])"),
            (
                "td_arr",
                "array([5 milliseconds, -2 milliseconds], dtype=timedelta64[ms])",
            ),
            ("obj_arr", "array(['item', 42, None], dtype=object)"),
        ] {
            assert_eq!(
                presented(&local(&variables, name, &stop).state),
                Some(expected),
                "{}: extended dtype array {name}",
                stop.context
            );
        }

        // Expressions: indexing, attributes, len(), and scalar comparisons.
        let eval_summary = |expr: &'static str| {
            let stop = &stop;
            async move {
                let parsed = microscope::Expression::parse(expr).expect("parse expr");
                let eval = stop
                    .scenario
                    .operation(expr, stop.scenario.handle().at(at).evaluate(&parsed))
                    .await;
                let microscope::Evaluation::Value { value, .. } = eval else {
                    panic!("{expr}: expected value");
                };
                presented(&value.state).map(str::to_owned)
            }
        };

        for (expr, expected) in [
            ("m[1, 2]", "6"),
            ("m[-1, -1]", "11"),
            ("m[1][2]", "6"),
            ("m.shape", "(3, 4)"),
            ("m.shape[0]", "3"),
            ("m.ndim", "2"),
            ("m.size", "12"),
            ("m.dtype", "dtype('int64')"),
            ("m.dtype.name", "'int64'"),
            ("len(m)", "3"),
            ("len(str_arr)", "2"),
            ("str_arr[0]", "'alpha'"),
            ("bytes_arr[1]", "b'xyz'"),
            ("dt_arr[0]", "2025-01-15"),
            ("obj_arr[1]", "42"),
            ("loss > 0", "True"),
            ("s_i8 + 10", "3"),
            ("m[1, 2] * 2", "12"),
        ] {
            assert_eq!(
                eval_summary(expr).await.as_deref(),
                Some(expected),
                "{}: expression `{expr}`",
                stop.context
            );
        }

        session.shutdown().await;
    }
}
