use std::process::Stdio;

use microscope::{Evaluation, Expression, FloatValue, IntegerValue, StackFrameId, VariableValue};

use super::*;
use crate::support::{ScratchDir, evaluate_value};

struct Expectation {
    expression: String,
    kind: String,
    value: String,
}

fn expectations(output: &str) -> Vec<Expectation> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.strip_prefix("EXPECT\t")?.split('\t');
            Some(Expectation {
                expression: fields.next()?.to_owned(),
                kind: fields.next()?.to_owned(),
                value: fields.next()?.to_owned(),
            })
        })
        .collect()
}

fn rendered(kind: &str, value: &VariableValue) -> Option<String> {
    let integer = |value: &IntegerValue| match value {
        IntegerValue::Signed(value) => value.to_string(),
        IntegerValue::Unsigned(value) => value.to_string(),
    };

    Some(match (kind, value) {
        ("int", VariableValue::Scalar(ScalarValue::Signed(value))) => value.to_string(),
        ("int", VariableValue::Scalar(ScalarValue::Unsigned(value))) => value.to_string(),
        ("int", VariableValue::Enumeration { value, .. }) => integer(value),
        ("int", VariableValue::Scalar(ScalarValue::Wide { signed, bytes })) => {
            microscope::wide_decimal(*signed, bytes)
        }
        ("bool", VariableValue::Scalar(ScalarValue::Boolean(value))) => value.to_string(),
        ("address", VariableValue::Address(address)) => format!("{:#x}", address.address.get()),
        ("f32", VariableValue::Scalar(ScalarValue::Floating(FloatValue::Binary32(bits)))) => {
            format!("{bits:#x}")
        }
        ("f64", VariableValue::Scalar(ScalarValue::Floating(FloatValue::Binary64(bits)))) => {
            format!("{bits:#x}")
        }

        (
            "f80",
            VariableValue::Scalar(ScalarValue::Floating(FloatValue::X87Extended {
                significand,
                sign_exponent,
            })),
        ) => format!("{sign_exponent:#x}:{significand:#x}"),
        _ => return None,
    })
}

async fn check_fixture(fixture: &str, barrier: &str, optimized: bool) {
    let scratch = ScratchDir::new("expressions");
    let output_path = scratch.path().join("stdout");
    let output = std::fs::File::create(&output_path).expect("create the fixture's output");
    let errors = output.try_clone().expect("share the fixture's output");
    let mut scenario = Scenario::launch(fixture);
    scenario.add_breakpoint(barrier).await;
    let reason = scenario
        .run_with_to_stop(LaunchOptions {
            stdout: Some(Stdio::from(output)),
            stderr: Some(Stdio::from(errors)),
            ..LaunchOptions::default()
        })
        .await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{fixture}: {reason:?}"
    );

    let printed = std::fs::read_to_string(&output_path).expect("read the fixture's output");
    let expectations = expectations(&printed);
    assert!(
        expectations.len() >= 10,
        "{fixture} printed its expectations: {printed}"
    );

    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let caller: StackFrameId = trace.frames[1].id;

    // A Zig function breakpoint stops in the body, where the arguments are stored.
    let stop = &trace.frames[0];
    let header = stop.function.as_ref().and_then(|f| f.declaration.as_ref());
    assert!(
        optimized
            || !fixture.contains("-zig-")
            || header
                .is_none_or(|header| Some(header.line) != stop.source.as_ref().map(|s| s.line)),
        "{fixture} stopped on its function's header: {stop:?}"
    );

    scenario
        .operation("select caller", scenario.handle().select_frame(caller))
        .await;

    let mut failures = Vec::new();
    let mut exact = 0;

    for expectation in &expectations {
        let expression = match Expression::parse(&expectation.expression) {
            Ok(expression) => expression,
            Err(error) => {
                failures.push(format!("`{}`: {error}", expectation.expression));
                continue;
            }
        };

        let result = scenario.handle().evaluate(&expression).await;
        let shown = match &result {
            Ok(Evaluation::Value { value, .. }) => {
                matches!(value.state, VariableState::Available { .. })
            }
            Ok(_) => true,
            Err(_) => expectation.kind == "error",
        };
        if let Some(message) = disagreement(expectation, result, optimized) {
            failures.push(format!("`{}`: {message}", expectation.expression));
        } else {
            exact += usize::from(shown);
        }
    }

    assert!(failures.is_empty(), "{fixture}:\n{}", failures.join("\n"));
    assert!(
        exact * 4 >= expectations.len() * 3,
        "{fixture} shows only {exact} of {} exactly",
        expectations.len()
    );
    scenario.shutdown().await;
}

fn disagreement(
    expectation: &Expectation,
    result: Result<Evaluation, Error>,
    optimized: bool,
) -> Option<String> {
    let message = match (expectation.kind.as_str(), result) {
        ("error", Err(Error::Expression(error))) if error.kind.name() == expectation.value => {
            return None;
        }
        ("range", Ok(Evaluation::Range(page))) => {
            let elements = page
                .children
                .iter()
                .map(|child| match &child.state {
                    VariableState::Available { value, .. } => {
                        rendered("int", value).unwrap_or_else(|| format!("{value:?}"))
                    }
                    state => format!("{state:?}"),
                })
                .collect::<Vec<_>>()
                .join(",");
            if elements == expectation.value {
                return None;
            }

            format!("{elements} instead of {}", expectation.value)
        }
        ("text", Ok(Evaluation::Value { value, cause })) => match &value.state {
            VariableState::Available {
                text: Some(text), ..
            } if text.completion == microscope::TextCompletion::Complete
                && text.bytes.as_ref() == expectation.value.as_bytes() =>
            {
                return None;
            }
            VariableState::Unavailable(_) if optimized && cause.is_some() => return None,
            state => format!("{state:?} instead of {:?}", expectation.value),
        },
        (_, result) => match result {
            Ok(Evaluation::Value { value, cause }) => match &value.state {
                VariableState::Available { value: decoded, .. } => {
                    match rendered(&expectation.kind, decoded) {
                        Some(actual) if actual == expectation.value => return None,
                        actual => format!(
                            "{} ({}) instead of {}",
                            actual.unwrap_or_else(|| format!("{decoded:?}")),
                            value
                                .type_info
                                .map(|info| info.name)
                                .as_deref()
                                .unwrap_or("?"),
                            expectation.value
                        ),
                    }
                }
                VariableState::Unavailable(_) if optimized && cause.is_some() => return None,
                state => format!("{state:?} at {cause:?}"),
            },
            Err(Error::Expression(error))
                if optimized && error.kind == microscope::ExpressionErrorKind::NotAnLvalue =>
            {
                return None;
            }
            other => format!("{other:?}"),
        },
    };

    Some(message)
}

#[tokio::test]
async fn c_expressions_agree_with_the_program_across_the_compiler_matrix() {
    for (compiler, optimization, linking) in [
        ("gcc", "o0", "pie"),
        ("gcc", "o2", "nopie"),
        ("clang", "o0", "nopie"),
        ("clang", "o2", "pie"),
    ] {
        let fixture = format!("expressions-c-{compiler}-{optimization}-{linking}");
        check_fixture(&fixture, "barrier", optimization == "o2").await;
    }
}

#[tokio::test]
async fn cpp_rust_go_and_zig_expressions_agree_with_their_programs() {
    for (fixture, barrier, optimized) in [
        ("expressions-cpp-gcc-o0", "barrier", false),
        ("expressions-cpp-clang-o2", "barrier", true),
        ("expressions-rust-o0", "barrier", false),
        ("expressions-rust-o2", "barrier", true),
        ("expressions-go-o0", "main.barrier", false),
        ("expressions-go-o2", "main.barrier", true),
        ("expressions-zig-o0", "barrier", false),
        ("expressions-zig-o2", "barrier", true),
    ] {
        check_fixture(fixture, barrier, optimized).await;
    }
}

#[tokio::test]
async fn tuple_keys_find_what_each_programs_maps_find() {
    for (fixture, optimized) in [
        ("keys-rust-o0", false),
        ("keys-rust-o2", true),
        ("keys-cpp-gcc-o0", false),
        ("keys-cpp-clang-o2", true),
        ("keys-cpp-libcxx-o0", false),
        ("keys-zig-o0", false),
        ("keys-zig-o2", true),
    ] {
        check_fixture(fixture, "barrier", optimized).await;
    }
}

#[tokio::test]
async fn fields_and_elements_are_found_through_rusts_smart_pointers() {
    const SOURCE: &str = "tests/fixtures/rust/pointers.rs";
    let mut scenario = Scenario::launch("pointers-rust");
    let line = source_line(SOURCE, "// STOP: pointers");
    scenario.add_source_breakpoint(SOURCE, line).await;
    scenario.run_to_stop().await;

    for (short, long) in [
        ("shared.number", "(*shared).number"),
        ("counted.number", "(*counted).number"),
        ("owned.number", "(*owned).number"),
        ("by_reference.number", "(**by_reference).number"),
        ("nested.number", "(**nested).number"),
        ("shared.pair.1", "(*shared).pair.1"),
        ("row[2]", "(*row)[2]"),
    ] {
        let found = evaluate_value(&scenario, short).await.signed();
        assert_eq!(
            found,
            evaluate_value(&scenario, long).await.signed(),
            "{short}"
        );
    }

    // The pointer's own field wins.
    let own = evaluate_value(&scenario, "shared.ptr.pointer").await;
    assert_ne!(own.address(), 0);

    // A name that is in neither gets the error about what was written.
    let missing = Expression::parse("shared.nothing").expect("an expression");
    let error = scenario
        .handle()
        .evaluate(&missing)
        .await
        .expect_err("no such field")
        .to_string();
    assert!(
        error.contains("Arc<") && error.contains("nothing"),
        "{error}"
    );
    scenario.shutdown().await;
}
