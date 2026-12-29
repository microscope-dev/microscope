use microscope::{Evaluation, Expression, ScalarValue, VariableState, VariableValue};

use crate::support::Scenario;

pub async fn integer(scenario: &Scenario, text: &str) -> Option<i128> {
    let expression = Expression::parse(text).expect("an expression");
    let Evaluation::Value { value, .. } = scenario
        .operation(text, scenario.handle().evaluate(&expression))
        .await
    else {
        panic!("{text}: not a value");
    };

    match value.state {
        VariableState::Available {
            value: VariableValue::Scalar(ScalarValue::Signed(value)),
            ..
        } => Some(value),
        VariableState::Available {
            value: VariableValue::Scalar(ScalarValue::Unsigned(value)),
            ..
        } => Some(i128::try_from(value).expect("a small integer")),
        VariableState::Unavailable(_) => None,
        other => panic!("{text}: {other:?}"),
    }
}

pub async fn address(scenario: &Scenario, text: &str) -> Option<u64> {
    let expression = Expression::parse(text).expect("an expression");
    let Evaluation::Value { value, .. } = scenario
        .operation(text, scenario.handle().evaluate(&expression))
        .await
    else {
        panic!("{text}: not a value");
    };

    match value.state {
        VariableState::Available {
            value: VariableValue::Address(address),
            ..
        } => Some(address.address.get()),
        VariableState::Unavailable(_) => None,
        other => panic!("{text}: {other:?}"),
    }
}

pub async fn place(scenario: &Scenario) -> (String, u64) {
    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    (
        location
            .image
            .function
            .map(|function| function.name.to_string())
            .unwrap_or_default(),
        location.image.source.map_or(0, |source| source.line.get()),
    )
}

/// The 27 of the Go 1.27 that built a test program.
pub fn go_minor(fixture: &str) -> u32 {
    // The build information is a marker, padding up to 32 bytes, then the release.
    const MARKER: &[u8] = b"\xff Go buildinf:";
    let bytes = std::fs::read(Scenario::fixture(fixture)).expect("read the program");
    let information = bytes
        .windows(MARKER.len())
        .position(|window| window == MARKER)
        .expect("a Go program");
    let release = String::from_utf8_lossy(&bytes[information + 33..][..16]).into_owned();
    release
        .strip_prefix("go1.")
        .and_then(|minor| minor.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|minor| minor.parse().ok())
        .unwrap_or_else(|| panic!("{fixture}: built by {release:?}"))
}
