//! Embedded expression scanning, type-expression parsing, and type-pattern syntax.

use microscope_expr::eval::syntax::Expression;

use super::parser::{Parsed, Parser, follows_word, is_word_continue, is_word_start};
use super::{
    ArgumentPattern, Expr, MAX_PATTERN_DEPTH, Pattern, STATEMENTS, STOP_WORDS, Segment, TypeExpr,
};

impl Parser<'_> {
    pub(super) fn type_expr(&mut self, depth: usize) -> Parsed<TypeExpr> {
        if depth > MAX_PATTERN_DEPTH {
            return Err(self.error("the type nests too deeply"));
        }

        self.skip_inline();
        let mut ty = self.type_operand(depth)?;

        while matches!(
            ty,
            TypeExpr::TypeOf(_) | TypeExpr::Arg { .. } | TypeExpr::Nested { .. }
        ) {
            let separator = if self.rest().starts_with("::") {
                2
            } else if self.rest().starts_with('.') {
                1
            } else {
                break;
            };

            self.position += separator;
            let Some(name) = self.word() else {
                return Err(self.unexpected("the name of a type declared inside it"));
            };

            ty = TypeExpr::Nested {
                of: Box::new(ty),
                name: name.to_owned(),
            };
        }

        Ok(ty)
    }

    fn type_operand(&mut self, depth: usize) -> Parsed<TypeExpr> {
        if self.eat_call("typeof")? {
            let expression = self.expression()?;
            self.close_call("typeof")?;
            return Ok(TypeExpr::TypeOf(expression));
        }

        if self.eat_call("arg")? {
            let of = self.type_expr(depth + 1)?;
            self.skip_blank();
            self.expect(",", "between `arg`'s type and position")?;
            self.skip_blank();
            let digits = self.rest().bytes().take_while(u8::is_ascii_digit).count();
            let index = self.rest()[..digits]
                .parse::<u32>()
                .map_err(|_| self.unexpected("an argument's position"))?;
            self.position += digits;
            self.close_call("arg")?;
            return Ok(TypeExpr::Arg {
                of: Box::new(of),
                index,
            });
        }

        let start = self.position;
        let end = self.scan_type_name();
        let text = self.text[start..end].trim();
        if text.is_empty() {
            return Err(self.unexpected("a type"));
        }

        self.position = end;
        let name =
            text.trim_end_matches(|character: char| character == '*' || character.is_whitespace());
        let pointers = text[name.len()..].matches('*').count();
        Ok(TypeExpr::Named {
            name: name.to_owned(),
            pointers: u8::try_from(pointers).unwrap_or(u8::MAX),
        })
    }

    fn scan_type_name(&self) -> usize {
        let bytes = self.text.as_bytes();
        let mut depth = 0_usize;
        let mut index = self.position;

        while let Some(&byte) = bytes.get(index) {
            match byte {
                b'`' => {
                    index += 1 + self.text[index + 1..].find('`').unwrap_or(self.text.len());
                }
                b'<' | b'(' | b'[' => depth += 1,
                b'>' | b']' => depth = depth.saturating_sub(1),
                b')' | b',' | b'\n' | b'#' if depth == 0 => return index,
                b')' => depth -= 1,
                byte if depth == 0
                    && is_word_start(byte)
                    && !follows_word(bytes, index)
                    && (self.text[index..].starts_with("or")
                        || self.text[index..].starts_with("of"))
                    && !bytes.get(index + 2).copied().is_some_and(is_word_continue) =>
                {
                    return index;
                }
                _ => {}
            }

            index += 1;
        }

        index.min(self.text.len())
    }

    pub(super) fn expression(&mut self) -> Parsed<Expr> {
        self.skip_inline();
        let start = self.position;
        let end = self.scan_expression_until(false);
        let expression = self.expression_text(start, end)?;
        self.position = end;
        Ok(expression)
    }

    pub(super) fn expression_text(&self, start: usize, end: usize) -> Parsed<Expr> {
        let raw = &self.text[start..end];
        if raw.trim().is_empty() {
            return Err(self.error_at(start, "expected an expression"));
        }

        let text = blank_comments(raw)
            .ok_or_else(|| self.error_at(start, "the text has no character here"))?;
        let line = self.location(start).0;

        Expression::parse_view(&text)
            .map(|expression| Expr { expression, line })
            .map_err(|error| {
                let at = start + (error.span.start as usize).min(raw.len());
                self.error_at(at, error.to_string())
            })
    }

    pub(super) fn scan_expression_until(&self, colon: bool) -> usize {
        let bytes = self.text.as_bytes();
        let mut depth = 0_usize;
        let mut conditionals = 0_usize;
        let mut index = self.position;
        let mut end = index;

        while let Some(&byte) = bytes.get(index) {
            match byte {
                b'?' if depth == 0 => conditionals += 1,
                b':' if depth == 0 && bytes.get(index + 1) == Some(&b':') => {
                    index += 2;
                    end = index;
                    continue;
                }
                b':' if depth == 0 && conditionals > 0 => conditionals -= 1,
                b':' if depth == 0 && colon => return end,
                b'"' | b'\'' => {
                    index = skip_literal(self.text, index, byte);
                    end = index;
                    continue;
                }
                b'`' => {
                    index = self.text[index + 1..]
                        .find('`')
                        .map_or(self.text.len(), |close| index + close + 2);
                    end = index;
                    continue;
                }
                b'#' => {
                    index = self.text[index..]
                        .find('\n')
                        .map_or(self.text.len(), |line_end| index + line_end);
                    continue;
                }
                b'(' | b'[' => depth += 1,
                b')' | b']' | b'{' | b'}' | b',' | b';' if depth == 0 => return end,
                b')' | b']' => depth -= 1,
                b'=' if depth == 0 && bytes.get(index + 1) == Some(&b'>') => return end,
                b'\n' if depth == 0 && self.statement_ends_before(index + 1) => return end,
                byte if is_word_start(byte) && !follows_word(bytes, index) => {
                    let length = bytes
                        .iter()
                        .skip(index)
                        .take_while(|byte| is_word_continue(**byte))
                        .count();
                    let word = &self.text[index..index + length];
                    if depth == 0 && STOP_WORDS.contains(&word) {
                        return end;
                    }

                    index += length;
                    end = index;
                    continue;
                }
                _ => {}
            }

            index += 1;
            if !matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                end = index;
            }
        }

        end
    }

    fn statement_ends_before(&self, offset: usize) -> bool {
        let mut rest = &self.text[offset.min(self.text.len())..];

        loop {
            let trimmed = rest.trim_start_matches([' ', '\t', '\r']);
            if let Some(after) = trimmed.strip_prefix('\n') {
                rest = after;
                continue;
            }

            if trimmed.starts_with('#') {
                match trimmed.find('\n') {
                    Some(line_end) => {
                        rest = &trimmed[line_end + 1..];
                        continue;
                    }
                    None => return true,
                }
            }

            if trimmed.is_empty() || trimmed.starts_with('}') {
                return true;
            }

            let length = trimmed
                .bytes()
                .take_while(|byte| is_word_continue(*byte))
                .count();

            if self.members && length > 0 {
                let after = trimmed[length..].trim_start_matches([' ', '\t']);
                if after.starts_with('=') && !after.starts_with("==") && !after.starts_with("=>") {
                    return true;
                }
            }

            return STATEMENTS.contains(&&trimmed[..length]);
        }
    }
}

fn skip_literal(text: &str, start: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            b'\n' => return index,
            byte if byte == quote => return index + 1,
            _ => index += 1,
        }
    }

    text.len()
}

fn blank_comments(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;

    while let Some(&byte) = bytes.get(index) {
        match byte {
            quote @ (b'"' | b'\'') => {
                let end = skip_literal(text, index, quote).min(text.len());
                out.push_str(&text[index..end]);
                index = end;
            }
            b'`' => {
                let end = text[index + 1..]
                    .find('`')
                    .map_or(text.len(), |close| index + close + 2);
                out.push_str(&text[index..end]);
                index = end;
            }
            b'#' => {
                let end = text[index..]
                    .find('\n')
                    .map_or(text.len(), |line_end| index + line_end);
                out.extend(std::iter::repeat_n(' ', end - index));
                index = end;
            }
            _ => {
                let character = text[index..].chars().next()?;
                out.push(character);
                index += character.len_utf8();
            }
        }
    }

    Some(out)
}

pub fn type_pattern(text: &str) -> Result<Pattern, String> {
    parse_pattern(text, 0)
}

pub(super) fn parse_pattern(text: &str, depth: usize) -> Result<Pattern, String> {
    if depth > MAX_PATTERN_DEPTH {
        return Err("the pattern nests too deeply".to_owned());
    }

    let text = text.trim();
    if text.is_empty() {
        return Err("expected a type pattern".to_owned());
    }

    let (qualified, arguments) = split_arguments(text)?;
    let mut segments = split_path(qualified.trim())?;
    let base = match segments.pop() {
        Some(Segment::Name(base)) => base,
        Some(Segment::AnyRun) => return Err("`**` cannot end a pattern".to_owned()),
        None => return Err("expected a type's name".to_owned()),
    };

    let arguments = arguments
        .map(|arguments| {
            arguments
                .into_iter()
                .map(|argument| parse_argument(argument, depth))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;

    Ok(Pattern {
        path: segments,
        base,
        arguments,
    })
}

fn parse_argument(text: &str, depth: usize) -> Result<ArgumentPattern, String> {
    let text = text.trim();
    if text == "_" {
        return Ok(ArgumentPattern::Wildcard);
    }

    if let Some(value) = microscope_core::type_identity::parse_integer(text) {
        return Ok(ArgumentPattern::Value(value));
    }

    let capture = text.starts_with(|character: char| character.is_ascii_uppercase())
        && text.bytes().all(is_word_continue);
    if capture {
        return Ok(ArgumentPattern::Capture(text.to_owned()));
    }

    parse_pattern(text, depth + 1).map(ArgumentPattern::Type)
}

fn split_arguments(text: &str) -> Result<(&str, Option<Vec<&str>>), String> {
    let Some((open, opening)) =
        outside_backticks(text).find(|(_, character)| matches!(character, '<' | '(' | '['))
    else {
        return Ok((text, None));
    };

    let close = match opening {
        '<' => '>',
        '(' => ')',
        _ => ']',
    };

    let inner = text[open + 1..]
        .strip_suffix(close)
        .ok_or_else(|| format!("the arguments must end the pattern with `{close}`"))?;
    let mut arguments = Vec::new();
    let mut expected = Vec::<char>::new();
    let mut start = 0;

    for (index, character) in outside_backticks(inner) {
        match character {
            '<' => expected.push('>'),
            '(' => expected.push(')'),
            '[' => expected.push(']'),
            '>' | ')' | ']' => {
                if expected.pop() != Some(character) {
                    return Err("the pattern's brackets do not balance".to_owned());
                }
            }
            ',' if expected.is_empty() => {
                arguments.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }

    if !expected.is_empty() {
        return Err("the pattern's brackets do not balance".to_owned());
    }

    if !inner.trim().is_empty() {
        arguments.push(&inner[start..]);
    }

    if arguments.iter().any(|argument| argument.trim().is_empty()) {
        return Err("an argument is empty".to_owned());
    }

    Ok((&text[..open], Some(arguments)))
}

pub(super) fn outside_backticks(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut quoted = false;
    text.char_indices().filter(move |(_, character)| {
        if *character == '`' {
            quoted = !quoted;
            return false;
        }
        !quoted
    })
}

fn split_path(text: &str) -> Result<Vec<Segment>, String> {
    let text = text.strip_prefix("::").unwrap_or(text);
    let mut parts = Vec::new();
    let mut start = 0;
    let mut skip = 0;

    for (index, character) in outside_backticks(text) {
        if index < skip {
            continue;
        }

        if text[index..].starts_with("::") {
            parts.push(&text[start..index]);
            start = index + 2;
            skip = start;
        } else if character == '.' && !text[index..].starts_with("**") {
            parts.push(&text[start..index]);
            start = index + 1;
        }
    }

    parts.push(&text[start..]);

    let mut segments = Vec::new();

    for part in parts {
        let part = part.trim();
        if part == "**" {
            if segments.last() == Some(&Segment::AnyRun) {
                return Err("`**` follows `**`".to_owned());
            }

            segments.push(Segment::AnyRun);
            continue;
        }

        let name = part
            .strip_prefix('`')
            .and_then(|quoted| quoted.strip_suffix('`'))
            .unwrap_or(part);
        let plain = part.starts_with('`')
            || name.bytes().next().is_some_and(is_word_start) && name.bytes().all(is_word_continue);
        if name.is_empty() || !plain {
            return Err(format!("`{part}` is not a name"));
        }

        segments.push(Segment::Name(name.to_owned()));
    }

    Ok(segments)
}

#[cfg(test)]
mod split_arguments_tests {
    use super::split_arguments;

    #[test]
    fn split_arguments_ignores_backticks_and_rejects_mismatched_brackets() {
        let (head, args) =
            split_arguments("Map<`foo,bar[1]`, Vec<int>>").expect("backticked comma/bracket");
        assert_eq!(head, "Map");
        assert_eq!(args, Some(vec!["`foo,bar[1]`", " Vec<int>"]));

        assert!(split_arguments("Map<Foo<int], int>").is_err());
        assert!(split_arguments("Map<Foo(int], int>").is_err());
    }
}
