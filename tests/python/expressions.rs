use std::collections::BTreeMap;

use microscope::{
    Evaluation, Expression, ExpressionErrorKind, FloatValue, ScalarValue, StopContext, ValueChild,
    ValueChildRelationship, ValueChildren, Variable, VariableState, VariableValue,
};

use crate::locals::{Stop, presented, reported_locals};
use crate::session::{PythonSession, VERSIONS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Agrees,

    Refuses(ExpressionErrorKind),
}

#[derive(Debug, Clone, Copy)]
pub struct Case {
    pub python: &'static str,
    pub microscope: &'static str,
    expect: Expect,
}

pub const fn agrees(text: &'static str) -> Case {
    Case {
        python: text,
        microscope: text,
        expect: Expect::Agrees,
    }
}

pub const fn refuses(text: &'static str, kind: ExpressionErrorKind) -> Case {
    Case {
        python: text,
        microscope: text,
        expect: Expect::Refuses(kind),
    }
}

const fn spelled(python: &'static str, microscope: &'static str) -> Case {
    Case {
        python,
        microscope,
        expect: Expect::Agrees,
    }
}

const CASES: &[Case] = &[
    agrees("count"),
    agrees("LIMIT"),
    agrees("max"),
    agrees("None"),
    agrees("True"),
    agrees("count + negative"),
    agrees("count - LIMIT"),
    agrees("count * ratio"),
    agrees("-negative"),
    agrees("~count"),
    agrees("count & 3"),
    agrees("count | 8"),
    agrees("count ^ 1"),
    agrees("count << 2"),
    agrees("negative >> 1"),
    agrees("True + 1"),
    agrees("flag + flag"),
    agrees("count * 1.0 / 2"),
    agrees("count % 4"),
    agrees("big"),
    agrees("big - 1"),
    agrees("huge"),
    agrees("ratio / 0"),
    agrees("count / 2"),
    agrees("negative / 7"),
    agrees("flag / flag"),
    agrees("count / 0"),
    agrees("count % 0"),
    agrees("ratio % 0"),
    agrees("negative % 5"),
    agrees("count % -5"),
    agrees("ratio % 1"),
    agrees("-ratio % 2"),
    agrees("ratio % -2"),
    agrees("count << -1"),
    agrees("flag & flag"),
    agrees("flag ^ flag"),
    agrees("flag | 2"),
    agrees("count / 2 * 2"),
    agrees("count * 1e15"),
    agrees("count * 1e20"),
    agrees("ratio / 3e5"),
    agrees("ratio * 1e308 * 10"),
    agrees("-ratio * 1e308 * 10"),
    agrees("-ratio * 0"),
    refuses("huge + 1", ExpressionErrorKind::Arithmetic),
    agrees("count == 7"),
    agrees("count != 7"),
    agrees("count > 6.5"),
    agrees("ratio < 1"),
    agrees("count == name"),
    agrees("count != None"),
    agrees("None == None"),
    agrees("name == \"ann\""),
    agrees("name < \"bob\""),
    agrees("wide == \"日本語\""),
    agrees("astral == \"snake 🐍\""),
    agrees("wide > name"),
    agrees("data == \"ab\""),
    refuses("count < name", ExpressionErrorKind::Type),
    refuses("numbers == numbers", ExpressionErrorKind::Unsupported),
    spelled("not empty", "!empty"),
    spelled("not numbers", "!numbers"),
    spelled("not name", "!name"),
    spelled("not None", "!None"),
    refuses("point", ExpressionErrorKind::Unsupported).truth(),
    agrees("numbers[0]"),
    agrees("numbers[-1]"),
    agrees("numbers[-3]"),
    agrees("numbers[flag]"),
    agrees("numbers[3]"),
    agrees("numbers[-4]"),
    agrees("pair[1]"),
    agrees("numbers[0] + numbers[2] * 10"),
    agrees("nested[\"a\"][1][\"b\"][0]"),
    refuses("name[0]", ExpressionErrorKind::Unsupported),
    agrees("count[0]"),
    agrees("ages[\"bob\"]"),
    agrees("ages[name]"),
    agrees("ages[wide]"),
    agrees("ages[astral]"),
    agrees("ages[\"eve\"]"),
    agrees("squares[2]"),
    agrees("squares[2.0]"),
    agrees("squares[True]"),
    agrees("squares[-1]"),
    agrees("squares[1099511627776]"),
    agrees("squares[0.5]"),
    agrees("squares[4]"),
    agrees("labels[None]"),
    agrees("labels[1]"),
    agrees("labels[1.0]"),
    agrees("labels[0]"),
    agrees("doubtful[\"s\"]"),
    agrees("doubtful[1.5]"),
    agrees("many[\"k5\"]"),
    agrees("many[\"k299\"]"),
    agrees("many[\"k3\"]"),
    refuses("doubtful[7]", ExpressionErrorKind::Unsupported),
    agrees("grid[(1, 2)]"),
    agrees("grid[1, 2]"),
    agrees("grid[cell]"),
    agrees("grid[1.0, True + 1]"),
    agrees("grid[(1, (2, 3))]"),
    agrees("grid[1, (2, 3)]"),
    agrees("grid[\"ann\", 3]"),
    agrees("grid[name, count - 4]"),
    agrees("grid[()]"),
    agrees("grid[(1,)]"),
    agrees("grid[1,]"),
    agrees("grid[1.5, None]"),
    agrees("grid[(2, 1)]"),
    agrees("grid[(1, 2, 3)]"),
    agrees("grid[1, (2, 4)]"),
    agrees("grid[\"bob\", 3]"),
    agrees("grid[1]"),
    agrees("labels[1, 2]"),
    agrees("labels[pair]"),
    agrees("squares[1, 2]"),
    agrees("numbers[1, 2]"),
    agrees("pair[0, 1]"),
    agrees("by_nan[nan]"),
    agrees("by_nan_pair[nan_pair]"),
    agrees("by_nan_pair[1, nan]"),
    agrees("by_nan_pair[(1, (nan))]"),
    refuses("keyed[(seven, 2)]", ExpressionErrorKind::Unsupported),
    refuses("keyed[seven, 1]", ExpressionErrorKind::Unsupported),
    refuses("keyed[7, 1]", ExpressionErrorKind::Unsupported),
    refuses("grid[numbers, 1]", ExpressionErrorKind::Unsupported),
    agrees("len(name)"),
    agrees("len(wide)"),
    agrees("len(astral)"),
    agrees("len(data)"),
    agrees("len(numbers)"),
    agrees("len(empty)"),
    agrees("len(pair)"),
    agrees("len(ages)"),
    agrees("len(many)"),
    agrees("len(count)"),
    agrees("point.x"),
    agrees("point.y"),
    agrees("point.x + point.y * 10"),
    agrees("point.missing"),
    agrees("fresh.x"),
    agrees("fresh.y"),
    agrees("fresh.missing"),
    agrees("materialized.x"),
    agrees("slotted.a"),
    agrees("slotted.b"),
    agrees("slotted.unset"),
    agrees("both.c"),
    agrees("both.a"),
    agrees("attributes_many.a0"),
    agrees("attributes_many.a39"),
    agrees("deleted.b"),
    agrees("deleted.a"),
    agrees("failure.code"),
    agrees("described._x"),
    agrees("described.LIMIT"),
    agrees("Described.LIMIT"),
    agrees("fallback.real"),
    agrees("truth._DEPTH"),
    agrees("sys.maxsize"),
    agrees("os.sep"),
    agrees("os.missing_name"),
    agrees("captured[1]"),
    agrees("len(captured)"),
    agrees("len(digits)"),
    agrees("len(frozen)"),
    spelled("not digits", "!digits"),
    spelled("not no_digits", "!no_digits"),
    refuses("digits == digits", ExpressionErrorKind::Unsupported),
    agrees("digits[0]"),
    agrees("tagged.tag"),
    agrees("pair_nt[0]"),
    agrees("pair_nt[-1]"),
    agrees("len(pair_nt)"),
    agrees("items[1]"),
    agrees("items[5]"),
    agrees("len(items)"),
    agrees("items.label"),
    agrees("counts[\"a\"]"),
    agrees("plain_dict[\"b\"]"),
    agrees("plain_dict[\"q\"]"),
    agrees("ordered[\"a\"]"),
    agrees("len(text)"),
    agrees("color._value_"),
    agrees("derived.kept"),
    agrees("point[0]"),
    agrees("len(point)"),
    agrees("Point[0]"),
    agrees("len(Point)"),
    agrees("numbers[None]"),
    agrees("None + 1"),
    agrees("-name"),
    refuses("counts[\"zz\"]", ExpressionErrorKind::Unsupported),
    refuses("indexed[0]", ExpressionErrorKind::Unsupported),
    refuses("len(indexed)", ExpressionErrorKind::Unsupported),
    refuses("Color[\"RED\"]", ExpressionErrorKind::Unsupported),
    refuses("len(Color)", ExpressionErrorKind::Unsupported),
    refuses("list[0]", ExpressionErrorKind::Unsupported),
    refuses("text[0]", ExpressionErrorKind::Unsupported),
    refuses("pair_nt.left", ExpressionErrorKind::Unsupported),
    refuses("tagged + 1", ExpressionErrorKind::Unsupported),
    refuses("-point", ExpressionErrorKind::Unsupported),
    refuses("labels[data]", ExpressionErrorKind::Unsupported),
    agrees("reader"),
    agrees("length"),
    agrees("append"),
    agrees("code"),
    agrees("klass"),
    agrees("sys"),
    refuses("numbers + numbers", ExpressionErrorKind::Unsupported),
    refuses("name + name", ExpressionErrorKind::Unsupported),
    refuses("described.x", ExpressionErrorKind::Unsupported),
    refuses("described.method", ExpressionErrorKind::Unsupported),
    refuses("Described.method", ExpressionErrorKind::Unsupported),
    refuses("Described.__name__", ExpressionErrorKind::Unsupported),
    refuses("fallback.other", ExpressionErrorKind::Unsupported),
    refuses("custom.anything", ExpressionErrorKind::Unsupported),
    refuses("failure.args", ExpressionErrorKind::Unsupported),
    refuses("numbers.append", ExpressionErrorKind::Unsupported),
    refuses("count.real", ExpressionErrorKind::Unsupported),
];

impl Case {
    const fn truth(self) -> Self {
        Self {
            python: "not not point",
            microscope: "!!point",
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Value(String),

    Error(ExpressionErrorKind),

    Missing(String),
}

pub async fn outcome(stop: &Stop<'_>, at: StopContext, text: &str) -> Outcome {
    let expression = Expression::parse(text).unwrap_or_else(|error| panic!("{text}: {error:?}"));
    match stop.scenario.handle().at(at).evaluate(&expression).await {
        Ok(Evaluation::Value { value, .. }) => match &value.state {
            VariableState::Available {
                value: scalar,
                presentation,
                ..
            } => match (presentation, scalar) {
                (Some(presentation), _) => Outcome::Value(presentation.summary.to_string()),
                (None, VariableValue::Scalar(scalar)) => Outcome::Value(match scalar {
                    ScalarValue::Signed(value) => value.to_string(),
                    ScalarValue::Unsigned(value) => value.to_string(),
                    ScalarValue::Boolean(true) => "True".to_owned(),
                    ScalarValue::Boolean(false) => "False".to_owned(),
                    ScalarValue::Floating(FloatValue::Binary64(bits)) => {
                        format!("{:?}", f64::from_bits(*bits))
                    }
                    other => format!("{other:?}"),
                }),
                (None, other) => Outcome::Missing(format!("no text for {other:?}")),
            },
            state => Outcome::Missing(format!("{state:?}")),
        },
        Ok(other) => Outcome::Missing(format!("{other:?}")),
        Err(microscope::Error::Expression(error)) => Outcome::Error(error.kind),
        Err(error) => Outcome::Missing(error.to_string()),
    }
}

fn standing_for(exception: &str) -> Option<ExpressionErrorKind> {
    Some(match exception {
        "KeyError" | "AttributeError" => ExpressionErrorKind::MissingKey,
        "IndexError" => ExpressionErrorKind::Bounds,
        "TypeError" => ExpressionErrorKind::Type,
        "ZeroDivisionError" | "ValueError" => ExpressionErrorKind::Arithmetic,
        _ => return None,
    })
}

pub fn check(case: &Case, reported: &str, outcome: &Outcome) -> Result<(), String> {
    if case.expect == Expect::Refuses(ExpressionErrorKind::Type) && reported != "!TypeError" {
        return Err(format!(
            "`{}`: a type error, where CPython gave {reported}",
            case.microscope
        ));
    }

    let expected = match (case.expect, reported.strip_prefix('!')) {
        (Expect::Refuses(kind), _) => Outcome::Error(kind),
        (Expect::Agrees, Some(exception)) => Outcome::Error(
            standing_for(exception)
                .ok_or_else(|| format!("no error stands for CPython's {exception}"))?,
        ),
        (Expect::Agrees, None) => Outcome::Value(reported.to_owned()),
    };

    if *outcome == expected {
        Ok(())
    } else {
        Err(format!(
            "`{}`: CPython gave {reported}, microscope must give {expected:?}, and gave {outcome:?}",
            case.microscope
        ))
    }
}

pub fn reported_results(truth: &[Vec<String>]) -> std::collections::BTreeMap<&str, &str> {
    truth
        .iter()
        .filter(|fields| fields[0] == "evaluated")
        .map(|fields| (fields[1].as_str(), fields[2].as_str()))
        .collect()
}

fn reported_attributes(truth: &[Vec<String>]) -> BTreeMap<&str, Vec<(&str, &str)>> {
    let mut locals: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for fields in truth {
        match fields[0].as_str() {
            "instance" => {
                locals.entry(fields[1].as_str()).or_default();
            }
            "attribute" => locals
                .entry(fields[1].as_str())
                .or_default()
                .push((fields[2].as_str(), fields[3].as_str())),
            _ => {}
        }
    }

    locals
}

fn shown_attributes(children: &[ValueChild]) -> Vec<(String, String)> {
    children
        .iter()
        .filter_map(|child| {
            let ValueChildRelationship::Field { name } = &child.relationship else {
                return None;
            };
            let text = match &child.state {
                VariableState::Available {
                    presentation: Some(presentation),
                    ..
                } => presentation.summary.to_string(),
                state => format!("{state:?}"),
            };
            Some((name.to_string(), text))
        })
        .collect()
}

fn check_attributes(shown: &[(String, String)], reported: &[(&str, &str)]) -> Result<(), String> {
    let expected: Vec<(String, String)> = reported
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect();
    if shown == expected {
        Ok(())
    } else {
        Err(format!(
            "attributes {shown:?} where CPython reported {expected:?}"
        ))
    }
}

#[tokio::test]
async fn each_expression_gives_what_cpython_gave_in_the_frame() {
    let texts: Vec<&str> = CASES.iter().map(|case| case.python).collect();
    for interpreter in VERSIONS {
        let mut session = PythonSession::launch(interpreter, "expressions.py", &texts).await;
        let truth = session.stop_at("parked").await;
        let printer = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");
        let reported = reported_results(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };

        let at = stop.frame(printer, "values").await;
        let mut lies = Vec::new();
        for case in CASES {
            let reported = reported.get(case.python).unwrap_or_else(|| {
                panic!("{}: CPython gave nothing for {}", stop.context, case.python)
            });
            let outcome = outcome(&stop, at, case.microscope).await;
            if let Err(lie) = check(case, reported, &outcome) {
                lies.push(lie);
            }
        }

        let variables = stop.variables(printer, "values").await;
        let locals = reported_locals(&truth);
        let reported_values = locals
            .get(&(printer, "values".to_owned()))
            .filter(|reported| !reported.is_empty())
            .unwrap_or_else(|| panic!("{}: CPython reported no values frame", stop.context));
        for (name, text) in reported_values {
            let variable = local(&variables, name, &stop);
            let expected = match name.as_str() {
                "color" => "{name: 'RED', value: 1}",
                "ordered" => "OrderedDict({'a': 1})",
                _ => text.as_str(),
            };
            if presented(&variable.state) != Some(expected) {
                lies.push(format!(
                    "{name} is {:?} where CPython reported {expected}",
                    variable.state
                ));
            }
        }

        let attributes = reported_attributes(&truth);
        assert!(
            !attributes.is_empty(),
            "{}: CPython reported no attributes",
            stop.context
        );
        for (name, reported) in attributes {
            let variable = local(&variables, name, &stop);
            let mut children = all_children(&stop, &variable.state).await;

            if let Some(raw) = children
                .iter()
                .find(|child| matches!(child.relationship, ValueChildRelationship::Raw))
            {
                children = all_children(&stop, &raw.state.clone()).await;
            }

            if let Err(lie) = check_attributes(&shown_attributes(&children), &reported) {
                lies.push(format!("{name}: {lie}"));
            }
        }

        assert!(lies.is_empty(), "{}:\n{}", stop.context, lies.join("\n"));
        session.shutdown().await;
    }
}

pub async fn all_children(stop: &Stop<'_>, state: &VariableState) -> Vec<ValueChild> {
    match state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } => match &presentation.children {
            ValueChildren::Available(reference) => {
                let total =
                    u32::try_from(reference.total()).expect("a fixture's object has few children");
                stop.children(reference, 0, total).await
            }
            _ => Vec::new(),
        },
        state => panic!("{}: a value is not presented: {state:?}", stop.context),
    }
}

pub fn local<'v>(variables: &'v [Variable], name: &str, stop: &Stop<'_>) -> &'v Variable {
    variables
        .iter()
        .find(|variable| &*variable.name == name)
        .unwrap_or_else(|| panic!("{}: no local {name}", stop.context))
}

#[tokio::test]
#[expect(clippy::too_many_lines)]
async fn scopes_read_frame_locals_hidden_slots_and_refuse_native_fallback() {
    let find_thread = |truth: &[Vec<String>]| -> u64 {
        truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the main thread")
    };

    for interpreter in VERSIONS {
        let mut session = PythonSession::launch(interpreter, "scopes.py", &[]).await;

        // 1. Class body: f_locals shadows module-level timeout = 30.
        let truth = session.stop_at("class_body").await;
        let thread = find_thread(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let at = stop.frame(thread, "Config").await;
        assert_eq!(
            outcome(&stop, at, "timeout").await,
            Outcome::Value("5".into()),
            "{}: class body timeout should come from f_locals, not module globals",
            stop.context
        );
        assert_eq!(
            outcome(&stop, at, "retries").await,
            Outcome::Value("3".into()),
            "{}: class body retries",
            stop.context
        );
        let vars = stop.variables(thread, "Config").await;
        assert_eq!(
            presented(&local(&vars, "timeout", &stop).state),
            Some("5"),
            "{}: class body locals should include timeout",
            stop.context
        );

        // 2. exec() with separate locals dict: timeout = 99 shadows globals timeout = 1.
        session.go_on().await;
        let truth = session.stop_at("exec_body").await;
        let thread = find_thread(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let at = stop.frame(thread, "<module>").await;
        assert_eq!(
            outcome(&stop, at, "timeout").await,
            Outcome::Value("99".into()),
            "{}: exec timeout should come from f_locals, not exec globals",
            stop.context
        );
        assert_eq!(
            outcome(&stop, at, "result").await,
            Outcome::Value("100".into()),
            "{}: exec result",
            stop.context
        );
        let vars = stop.variables(thread, "<module>").await;
        assert_eq!(
            presented(&local(&vars, "timeout", &stop).state),
            Some("99"),
            "{}: exec locals should include timeout",
            stop.context
        );

        // 3. Module-level comprehension: populated hidden slot v = 0 shadows global v = 100.
        session.go_on().await;
        let truth = session.stop_at("mod_comp").await;
        let thread = find_thread(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let at = stop.frame(thread, "<module>").await;
        assert_eq!(
            outcome(&stop, at, "v").await,
            Outcome::Value("0".into()),
            "{}: module comprehension hidden slot v should shadow global v = 100",
            stop.context
        );
        let vars = stop.variables(thread, "<module>").await;
        assert_eq!(
            presented(&local(&vars, "v", &stop).state),
            Some("0"),
            "{}: module comprehension locals should show populated hidden slot v",
            stop.context
        );

        // 4. After comprehension finishes: cleared hidden slot falls back to global v = 100.
        session.go_on().await;
        let truth = session.stop_at("mod_after").await;
        let thread = find_thread(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let at = stop.frame(thread, "<module>").await;
        assert_eq!(
            outcome(&stop, at, "v").await,
            Outcome::Value("100".into()),
            "{}: after comprehension, cleared hidden slot should resolve to global v = 100",
            stop.context
        );
        let vars = stop.variables(thread, "<module>").await;
        assert!(
            !vars.iter().any(|var| &*var.name == "v"),
            "{}: cleared hidden slot v should not appear in locals",
            stop.context
        );

        // 5. Python frame never falls back to native C globals (neither read nor write),
        //    unless explicitly requested with `::name`.
        session.go_on().await;
        let truth = session.stop_at("func_body").await;
        let thread = find_thread(&truth);
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let at = stop.frame(thread, "unknown_name").await;
        assert_eq!(
            outcome(&stop, at, "greeting").await,
            Outcome::Value("'hi'".into()),
            "{}: Python local greeting",
            stop.context
        );
        for native_name in ["_PyRuntime", "data", "Py_Version"] {
            assert_eq!(
                outcome(&stop, at, native_name).await,
                Outcome::Error(ExpressionErrorKind::UnknownName),
                "{}: bare `{native_name}` in a Python frame must not fall back to C globals",
                stop.context
            );
            let assign = Expression::parse(&format!("{native_name} = 0x1234")).expect("parse");
            let err = session
                .scenario
                .handle()
                .at(at)
                .evaluate_with(
                    &assign,
                    microscope::EvaluationMode::Assign,
                    microscope::InspectionLimits::default(),
                )
                .await
                .expect_err("assigning an unknown Python name must fail");
            assert!(
                matches!(
                    err,
                    microscope::Error::Expression(ref expr)
                        if expr.kind == ExpressionErrorKind::UnknownName
                ),
                "{}: assigning `{native_name}` must fail with UnknownName, got {err:?}",
                stop.context
            );
        }
        // Explicit `::_PyRuntime` still resolves native C global when debuginfo is present.
        if crate::support::python::debug_directory(interpreter).is_some() {
            let explicit = outcome(&stop, at, "&::_PyRuntime").await;
            assert!(
                !matches!(explicit, Outcome::Error(ExpressionErrorKind::UnknownName)),
                "{}: explicit `::_PyRuntime` should resolve native global, got {explicit:?}",
                stop.context
            );
        }

        session.shutdown().await;
    }
}
