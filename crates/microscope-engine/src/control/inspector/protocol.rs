use std::fmt::Write as _;
use std::sync::Arc;

use crate::debug_info::js_source_map::{Column, Line, Position};
use crate::runtime_model::{ReportedLocal, ReportedValue};

pub(in crate::control) fn is_script_frame(frame: &crate::StackFrame) -> bool {
    frame.recorded.as_ref().is_some_and(|recorded| {
        recorded.place.is_some()
            && matches!(
                recorded.language,
                crate::SourceLanguage::JavaScript | crate::SourceLanguage::TypeScript
            )
    })
}

pub(super) fn location(script: &str, position: Position) -> serde_json::Value {
    serde_json::json!({
        "scriptId": script,
        "lineNumber": position.line.zero_based(),
        "columnNumber": position.column.zero_based(),
    })
}

pub(super) fn position(location: &serde_json::Value) -> Option<Position> {
    let line = u32::try_from(location["lineNumber"].as_u64()?).ok()?;
    let column = u32::try_from(location["columnNumber"].as_u64()?).ok()?;
    Some(Position::new(
        Line::from_zero_based(line),
        Column::from_zero_based(column),
    ))
}

pub(super) fn scope_locals(
    properties: &serde_json::Value,
) -> std::result::Result<Vec<ReportedLocal>, Arc<str>> {
    let listed = properties["result"]
        .as_array()
        .ok_or_else(|| Arc::<str>::from("V8 listed no properties for the scope"))?;
    listed
        .iter()
        .map(|property| {
            let name = property["name"]
                .as_str()
                .ok_or_else(|| Arc::<str>::from("V8 listed a variable with no name"))?;
            let value = if property.get("value").is_none() {
                ReportedValue::Unavailable
            } else {
                reported_value(&property["value"])
            };
            Ok(ReportedLocal {
                name: name.into(),
                value,
                block: false,
            })
        })
        .collect()
}

pub(super) fn reported_value(object: &serde_json::Value) -> ReportedValue {
    let text = |key: &str| object[key].as_str().map(Arc::<str>::from);
    match object["type"].as_str() {
        Some("undefined") => ReportedValue::Undefined,
        Some("boolean") => object["value"]
            .as_bool()
            .map_or(ReportedValue::Unknown, ReportedValue::Boolean),
        Some("number") => match (
            object["value"].as_f64(),
            object["unserializableValue"].as_str(),
        ) {
            (Some(value), _) => ReportedValue::Number(value),
            (None, Some("NaN")) => ReportedValue::Number(f64::NAN),
            (None, Some("Infinity")) => ReportedValue::Number(f64::INFINITY),
            (None, Some("-Infinity")) => ReportedValue::Number(f64::NEG_INFINITY),
            (None, Some("-0")) => ReportedValue::Number(-0.0),
            _ => ReportedValue::Unknown,
        },
        Some("string") => text("value").map_or(ReportedValue::Unknown, ReportedValue::String),
        Some("bigint") => object["unserializableValue"]
            .as_str()
            .and_then(|digits| digits.strip_suffix('n'))
            .map_or(ReportedValue::Unknown, |digits| {
                ReportedValue::BigInt(digits.into())
            }),
        Some("symbol") => ReportedValue::Symbol,
        Some("object") if object["subtype"] == "null" => ReportedValue::Null,
        Some("object" | "function") => {
            text("className").map_or(ReportedValue::Unknown, ReportedValue::Object)
        }
        _ => ReportedValue::Unknown,
    }
}

pub(super) fn url_pattern(path: &str) -> String {
    let mut pattern = String::from(if path.starts_with('/') {
        "^(?:file://)?"
    } else {
        "^(?:file://)?(?:.*/)?"
    });
    for character in path.chars() {
        if character.is_ascii_alphanumeric() || "-_~/".contains(character) {
            pattern.push(character);
            continue;
        }
        let literal = if "\\^$.|?*+()[]{}".contains(character) {
            format!("\\{character}")
        } else {
            character.to_string()
        };
        if character == '.' {
            pattern.push_str(&literal);
            continue;
        }
        let mut bytes = [0; 4];
        let encoded = character
            .encode_utf8(&mut bytes)
            .bytes()
            .map(|byte| {
                let hex = format!("{byte:02X}");
                hex.chars()
                    .map(|digit| {
                        if digit.is_ascii_digit() {
                            digit.to_string()
                        } else {
                            format!("[{digit}{}]", digit.to_ascii_lowercase())
                        }
                    })
                    .fold(String::from("%"), |encoded, digit| encoded + &digit)
            })
            .collect::<String>();
        let _ = write!(pattern, "(?:{literal}|{encoded})");
    }
    pattern.push('$');
    pattern
}
