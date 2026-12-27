use std::fmt;
use std::sync::Arc;

use crate::eval::syntax::Expression;
use microscope_core::{Error, Result};

const MAX_TEXT_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    text: Arc<str>,
    expression: Option<Expression>,
}

/// Parses an expression and rejects assignments so conditions cannot mutate
/// inferior state at stop time.
fn read_only(text: &str, invalid: fn(String) -> Error) -> Result<Expression> {
    let expression = Expression::parse(text).map_err(|error| invalid(error.to_string()))?;
    if expression.contains_assignment() {
        return Err(invalid(
            "conditions and log messages cannot assign; compare with `==`".to_owned(),
        ));
    }

    Ok(expression)
}

impl Condition {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::InvalidCondition(
                "a condition must not be empty".into(),
            ));
        }

        let expression = read_only(text, Error::InvalidCondition)?;
        Ok(Self {
            text: Arc::from(expression.text()),
            expression: Some(expression),
        })
    }

    /// Parses a breakpoint condition for a managed runtime (e.g. Python) whose
    /// native expression syntax extends beyond the C/Rust/Go parser.
    pub fn parse_runtime(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::InvalidCondition(
                "a condition must not be empty".into(),
            ));
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(Error::InvalidCondition("the condition is too long".into()));
        }

        let expression = read_only(text, Error::InvalidCondition).ok();
        Ok(Self {
            text: Arc::from(text),
            expression,
        })
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn expression(&self) -> Option<&Expression> {
        self.expression.as_ref()
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogMessage {
    text: Arc<str>,
    segments: Arc<[LogSegment]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSegment {
    Text(Arc<str>),

    Value(Expression),

    Raw(Arc<str>),
}

impl LogMessage {
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_inner(text, false)
    }

    /// Parses a log message for a managed runtime (e.g. Python), preserving
    /// placeholders that use runtime-specific syntax as `LogSegment::Raw`.
    pub fn parse_runtime(text: &str) -> Result<Self> {
        Self::parse_inner(text, true)
    }

    fn parse_inner(text: &str, allow_runtime: bool) -> Result<Self> {
        let invalid = |description: &str| Error::InvalidLogMessage(description.to_owned());
        if text.len() > MAX_TEXT_BYTES {
            return Err(invalid("the message is too long"));
        }

        let mut segments = Vec::new();
        let mut literal = String::new();
        let mut rest = text;

        while let Some(index) = rest.find(['{', '}']) {
            literal.push_str(&rest[..index]);
            let brace = &rest[index..];
            if brace.starts_with("{{") || brace.starts_with("}}") {
                literal.push_str(&brace[..1]);
                rest = &brace[2..];
                continue;
            }

            if brace.starts_with('}') {
                return Err(invalid("a '}' has no '{'; write '}}' for a brace"));
            }

            let Some(end) = find_placeholder_end(brace) else {
                return Err(invalid("a '{' has no '}'; write '{{' for a brace"));
            };

            let raw = brace[1..end].trim();
            let segment = match read_only(raw, Error::InvalidLogMessage) {
                Ok(expression) => LogSegment::Value(expression),
                Err(_) if allow_runtime && !raw.is_empty() => LogSegment::Raw(Arc::from(raw)),
                Err(error) => return Err(error),
            };

            if !literal.is_empty() {
                segments.push(LogSegment::Text(std::mem::take(&mut literal).into()));
            }

            segments.push(segment);
            rest = &brace[end + 1..];
        }

        literal.push_str(rest);
        if !literal.is_empty() {
            segments.push(LogSegment::Text(literal.into()));
        }

        Ok(Self {
            text: text.into(),
            segments: segments.into(),
        })
    }

    #[must_use]
    pub fn raw_text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn segments(&self) -> &[LogSegment] {
        &self.segments
    }
}

impl fmt::Display for LogMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

fn find_placeholder_end(brace: &str) -> Option<usize> {
    let mut chars = brace.char_indices();
    let _ = chars.next(); // leading '{'
    let mut depth = 0_usize;
    let mut quote: Option<char> = None;

    while let Some((index, ch)) = chars.next() {
        if let Some(delim) = quote {
            if delim != '`' && ch == '\\' {
                let _ = chars.next();
            } else if ch == delim {
                quote = None;
            }
            continue;
        }

        match ch {
            '"' | '\'' | '`' => quote = Some(ch),
            '{' => depth += 1,
            '}' => {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            }
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_and_messages_hold_expressions_that_do_not_assign() {
        assert_eq!(
            Condition::parse(" a + 1 > b ")
                .expect("a condition")
                .to_string(),
            "a + 1 > b"
        );
        for text in ["", "a = 1", "a += 1", "a +", "a == (b = 1)", "(a = 1) && b"] {
            assert!(Condition::parse(text).is_err(), "`{text}`");
        }

        let message = LogMessage::parse("sum {a + b}, {{literal}} {p->x}").expect("a message");
        let parts: Vec<String> = message
            .segments()
            .iter()
            .map(|segment| match segment {
                LogSegment::Text(text) => format!("text {text}"),
                LogSegment::Value(expression) => format!("value {}", expression.text()),
                LogSegment::Raw(raw) => format!("raw {raw}"),
            })
            .collect();
        assert_eq!(
            parts,
            [
                "text sum ",
                "value a + b",
                "text , {literal} ",
                "value p->x"
            ]
        );
        for text in ["{a = 1}", "{", "}", "{a +}", "{a + (b -= 1)}"] {
            assert!(LogMessage::parse(text).is_err(), "`{text}`");
        }

        let quoted = LogMessage::parse("hit {c == '}'} and {s == \"a}b\\\"}\"}").expect("quoted }");
        let quoted_parts: Vec<String> = quoted
            .segments()
            .iter()
            .map(|segment| match segment {
                LogSegment::Text(text) => format!("text {text}"),
                LogSegment::Value(expression) => format!("value {}", expression.text()),
                LogSegment::Raw(raw) => format!("raw {raw}"),
            })
            .collect();
        assert_eq!(
            quoted_parts,
            [
                "text hit ",
                "value c == '}'",
                "text  and ",
                "value s == \"a}b\\\"}\""
            ]
        );
    }
}
