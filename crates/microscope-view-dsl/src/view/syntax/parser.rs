//! Top-down parser for `.views` files, statements, formats, and shapes.

use std::sync::Arc;

use microscope_expr::eval::syntax::Expression;

use super::pattern::{outside_backticks, parse_pattern};
use super::{
    Clause, Count, DynamicType, Error, Expr, Format, Generator, Input, InputValue, Item,
    KERNEL_NAME, Language, Link, MAX_ARMS, MAX_CLAUSES, MAX_INPUTS, MAX_RECORD_MEMBERS,
    MAX_SHAPE_DEPTH, MAX_STATEMENTS, Piece, RENDERER_NAME, Shape, Statement, TimeUnit, VERSION,
    View, Visualize, is_kernel_name, is_renderer_name,
};

pub(super) struct Parser<'a> {
    pub(super) source: &'a Arc<str>,
    pub(super) text: &'a str,
    pub(super) position: usize,

    pub(super) lines: Vec<usize>,

    pub(super) members: bool,
}

pub(super) type Parsed<T> = Result<T, Error>;

pub(super) const fn is_word_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

pub(super) const fn is_word_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(super) fn follows_word(bytes: &[u8], index: usize) -> bool {
    index
        .checked_sub(1)
        .and_then(|before| bytes.get(before))
        .copied()
        .is_some_and(is_word_continue)
}

impl<'a> Parser<'a> {
    pub(super) fn new(source: &'a Arc<str>, text: &'a str) -> Self {
        let lines = std::iter::once(0)
            .chain(
                text.bytes()
                    .enumerate()
                    .filter(|(_, byte)| *byte == b'\n')
                    .map(|(index, _)| index + 1),
            )
            .collect();

        Self {
            source,
            text,
            position: 0,
            lines,
            members: false,
        }
    }

    pub(super) fn location(&self, offset: usize) -> (u32, u32) {
        let line = self.lines.partition_point(|&start| start <= offset);

        let start = line
            .checked_sub(1)
            .and_then(|index| self.lines.get(index))
            .copied()
            .unwrap_or(0);
        let column = self
            .text
            .get(start..offset)
            .map_or(1, |prefix| prefix.chars().count() + 1);
        (
            u32::try_from(line).unwrap_or(u32::MAX),
            u32::try_from(column).unwrap_or(u32::MAX),
        )
    }

    pub(super) fn error_at(&self, offset: usize, message: impl Into<String>) -> Error {
        let (line, column) = self.location(offset);
        Error {
            source: Arc::clone(self.source),
            line,
            column,
            message: message.into(),
        }
    }

    pub(super) fn error(&self, message: impl Into<String>) -> Error {
        self.error_at(self.position, message)
    }

    pub(super) fn rest(&self) -> &'a str {
        &self.text[self.position..]
    }

    pub(super) const fn at_end(&self) -> bool {
        self.position >= self.text.len()
    }

    pub(super) fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.position).copied()
    }

    pub(super) fn skip_inline(&mut self) {
        while let Some(byte) = self.peek() {
            match byte {
                b' ' | b'\t' | b'\r' => self.position += 1,
                b'#' => self.skip_comment(),
                _ => break,
            }
        }
    }

    pub(super) fn skip_blank(&mut self) {
        while let Some(byte) = self.peek() {
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' => self.position += 1,
                b'#' => self.skip_comment(),
                _ => break,
            }
        }
    }

    pub(super) fn skip_comment(&mut self) {
        self.position = self
            .rest()
            .find('\n')
            .map_or(self.text.len(), |end| self.position + end);
    }

    pub(super) fn peek_word(&self) -> Option<&'a str> {
        let rest = self.rest();
        let bytes = rest.as_bytes();
        if !bytes.first().copied().is_some_and(is_word_start) {
            return None;
        }

        let length = bytes
            .iter()
            .take_while(|byte| is_word_continue(**byte))
            .count();
        Some(&rest[..length])
    }

    pub(super) fn word(&mut self) -> Option<&'a str> {
        let word = self.peek_word()?;
        self.position += word.len();
        Some(word)
    }

    pub(super) fn eat_word(&mut self, expected: &str) -> bool {
        if self.peek_word() == Some(expected) {
            self.position += expected.len();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_word(&mut self, expected: &str, context: &str) -> Parsed<()> {
        if self.eat_word(expected) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("`{expected}` {context}")))
        }
    }

    pub(super) fn eat(&mut self, expected: &str) -> bool {
        if self.rest().starts_with(expected) {
            self.position += expected.len();
            true
        } else {
            false
        }
    }

    pub(super) fn expect(&mut self, expected: &str, context: &str) -> Parsed<()> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("`{expected}` {context}")))
        }
    }

    pub(super) fn unexpected(&self, expected: &str) -> Error {
        let found = match self.rest().chars().next() {
            None => "the end of the file".to_owned(),
            Some('\n') => "the end of the line".to_owned(),
            Some(_) => format!(
                "`{}`",
                self.peek_word()
                    .map_or_else(|| self.rest().chars().take(1).collect(), str::to_owned)
            ),
        };

        self.error(format!("expected {expected}, found {found}"))
    }

    pub(super) fn name(&mut self, what: &str) -> Parsed<String> {
        self.skip_inline();
        let word = self.word();
        word.map(str::to_owned).ok_or_else(|| self.unexpected(what))
    }

    pub(super) fn header(&mut self) -> Parsed<()> {
        self.skip_blank();
        let start = self.position;
        if !self.eat("microscope-views") {
            return Err(self.error_at(
                start,
                format!("a view file begins with `microscope-views {VERSION}`"),
            ));
        }

        self.skip_inline();
        let digits = self.rest().bytes().take_while(u8::is_ascii_digit).count();
        let version = self.rest()[..digits].parse::<u32>().ok();
        self.position += digits;
        if version != Some(VERSION) {
            return Err(self.error_at(
                start,
                format!("this microscope reads views of version {VERSION}"),
            ));
        }

        self.end_of_statement()
    }

    pub(super) fn skip_to_next_view(&mut self) -> bool {
        self.position += self.rest().chars().next().map_or(1, char::len_utf8);
        while !self.at_end() {
            let line_start = self
                .position
                .checked_sub(1)
                .and_then(|before| self.text.as_bytes().get(before))
                .is_none_or(|&byte| byte == b'\n');
            if line_start && matches!(self.peek_word(), Some("view" | "extend")) {
                return true;
            }

            self.position += self.rest().chars().next().map_or(1, char::len_utf8);
        }

        false
    }

    fn end_of_statement(&mut self) -> Parsed<()> {
        self.skip_inline();
        match self.peek() {
            None | Some(b'\n' | b'}') => Ok(()),
            Some(b';') => {
                self.position += 1;
                Ok(())
            }
            Some(_) => Err(self.unexpected("the end of the statement")),
        }
    }

    pub(super) fn view(&mut self) -> Parsed<View> {
        let start = self.position;
        let line = self.location(start).0;
        let extend = match self.peek_word() {
            Some("view") => false,
            Some("extend") => true,
            _ => return Err(self.unexpected("`view` or `extend`")),
        };

        self.position += if extend { "extend".len() } else { "view".len() };
        self.skip_inline();
        let language_start = self.position;
        let language_word = self
            .rest()
            .split(|character: char| character.is_whitespace())
            .next()
            .unwrap_or_default();
        let language = Language::parse(language_word).ok_or_else(|| {
            self.error(
                "expected a language: `c`, `c++`, `rust`, `go`, `zig`, `odin`, `d`, `nim`, `ada`, \
                 `python`, `javascript`, or `any`",
            )
        })?;
        self.position += language_word.len();
        self.skip_inline();
        let pattern_start = self.position;

        let pattern_end = outside_backticks(self.rest())
            .find(|(_, character)| *character == '{')
            .map(|(end, _)| self.position + end);
        let Some(pattern_end) =
            pattern_end.filter(|end| !self.text[pattern_start..*end].contains('\n'))
        else {
            return Err(self.unexpected("a type pattern, then `{`"));
        };

        let pattern_text = self.text[pattern_start..pattern_end].trim();
        let pattern = parse_pattern(pattern_text, 0).map_err(|message| {
            self.error_at(pattern_start, format!("in the pattern: {message}"))
        })?;
        let header = format!(
            "{} {pattern_text}",
            &self.text[language_start..language_start + language_word.len()]
        );

        self.position = pattern_end + 1;
        let mut statements = Vec::new();
        let mut shown = false;

        loop {
            self.skip_blank();
            if self.eat("}") {
                break;
            }

            if self.at_end() {
                return Err(self.error_at(start, "the view is not closed with `}`"));
            }

            if statements.len() == MAX_STATEMENTS {
                return Err(self.error(format!(
                    "a view may hold at most {MAX_STATEMENTS} statements"
                )));
            }

            let statement_start = self.position;
            let statement = self.statement()?;
            match statement {
                Statement::Show(_) if extend => {
                    return Err(self.error_at(
                        statement_start,
                        "an `extend` adds to the view that shows the value; it does not `show`",
                    ));
                }
                Statement::Summary(_) | Statement::Check(_) if extend => {
                    return Err(self.error_at(
                        statement_start,
                        "an `extend` adds fields, `hide`s, and `format`s, not checks or summaries",
                    ));
                }
                Statement::Show(_) if shown => {
                    return Err(self.error_at(statement_start, "a view shows its value once"));
                }
                Statement::Show(_) => shown = true,
                _ => {}
            }

            statements.push(statement);
            self.end_of_statement()?;
        }

        self.end_of_statement()?;
        Ok(View {
            source: Arc::clone(self.source),
            line,
            language,
            pattern,
            header: header.into(),
            extend,
            statements,
        })
    }

    fn statement(&mut self) -> Parsed<Statement> {
        let start = self.position;
        let line = self.location(start).0;
        let Some(keyword) = self.peek_word() else {
            return Err(self.unexpected("a statement"));
        };

        match keyword {
            "let" => {
                self.position += keyword.len();
                let name = self.name("a name")?;
                self.skip_inline();
                self.expect("=", "after the name")?;
                let mut alternatives = vec![self.expression()?];
                while self.eat_word_after_blank("or") {
                    alternatives.push(self.expression()?);
                }

                Ok(Statement::Let {
                    name,
                    alternatives,
                    line,
                })
            }
            "type" => {
                self.position += keyword.len();
                let name = self.name("a name")?;
                self.skip_inline();
                self.expect("=", "after the name")?;
                let mut alternatives = vec![self.type_expr(0)?];
                while self.eat_word_after_blank("or") {
                    alternatives.push(self.type_expr(0)?);
                }

                Ok(Statement::Type {
                    name,
                    alternatives,
                    line,
                })
            }
            "check" => {
                self.position += keyword.len();
                Ok(Statement::Check(self.expression()?))
            }
            "summary" => {
                self.position += keyword.len();
                self.skip_inline();
                Ok(Statement::Summary(self.template()?))
            }
            "field" => {
                self.position += keyword.len();
                let name = self.name("a field's name")?;
                self.skip_inline();
                self.expect("=", "after the field's name")?;
                let value = self.expression()?;
                Ok(Statement::Field { name, value })
            }
            "show" => {
                self.position += keyword.len();
                Ok(Statement::Show(self.shape(0)?))
            }


            "if" | "match" => Ok(Statement::Show(self.shape(0)?)),
            "hide" => {
                self.position += keyword.len();
                Ok(Statement::Hide {
                    names: self.names("a member's or field's name")?,
                    line,
                })
            }
            "visualize" => {
                self.position += keyword.len();
                Ok(Statement::Visualize(self.visualize(line)?))
            }
            "format" => {
                self.position += keyword.len();
                let names = self.names("a member's or field's name")?;
                self.skip_inline();
                self.expect_word("as", "after the names `format` writes")?;
                self.skip_inline();
                Ok(Statement::Format {
                    names,
                    format: self.format()?,
                    line,
                })
            }
            _ => Err(self.unexpected(
                "a statement: `let`, `type`, `check`, `summary`, `field`, `show`, `hide`, `format`, or `visualize`",
            )),
        }
    }

    fn visualize(&mut self, line: u32) -> Parsed<Visualize> {
        self.skip_inline();
        let start = self.position;
        let name = self.string()?;
        if !is_renderer_name(&name) {
            return Err(self.error_at(start, RENDERER_NAME.to_owned()));
        }

        self.skip_inline();
        if !self.eat("{") {
            return Ok(Visualize {
                name,
                line,
                inputs: vec![Input {
                    name: "values".to_owned(),
                    line,
                    value: InputValue::Value(vec![self.synthetic_self(start)?]),
                }],
            });
        }

        let mut inputs: Vec<Input> = Vec::new();

        loop {
            self.skip_blank();
            if self.eat("}") {
                return Ok(Visualize { name, line, inputs });
            }

            if inputs.len() == MAX_INPUTS {
                return Err(self.error(format!(
                    "a `visualize` may name at most {MAX_INPUTS} inputs"
                )));
            }

            let start = self.position;
            let input = self.name("an input's name")?;
            if inputs.iter().any(|existing| existing.name == input) {
                return Err(self.error_at(start, format!("the drawing has two inputs `{input}`")));
            }

            self.skip_inline();
            self.expect("=", "after the input's name")?;
            self.skip_inline();
            let input_line = self.location(start).0;
            let value = if self.peek() == Some(b'"') {
                InputValue::Text(self.string()?)
            } else if self.eat_call("bytes")? {
                self.skip_blank();
                let pointer = self.member_expression()?;
                self.skip_blank();
                self.expect(",", "between the pointer and the length")?;
                self.skip_blank();
                let length = self.member_expression()?;
                self.close_call("bytes")?;
                InputValue::Bytes { pointer, length }
            } else {
                let mut alternatives = vec![self.member_expression()?];
                while self.eat_word_after_blank("or") {
                    alternatives.push(self.member_expression()?);
                }

                InputValue::Value(alternatives)
            };

            inputs.push(Input {
                name: input,
                line: input_line,
                value,
            });
            self.skip_inline();
            self.eat(",");
        }
    }

    fn synthetic_self(&self, at: usize) -> Parsed<Expr> {
        Expression::parse_view("self")
            .map(|expression| Expr {
                expression,
                line: self.location(at).0,
            })
            .map_err(|error| self.error_at(at, error.to_string()))
    }

    fn member_expression(&mut self) -> Parsed<Expr> {
        let members = std::mem::replace(&mut self.members, true);
        let expression = self.expression();
        self.members = members;
        expression
    }

    fn names(&mut self, what: &str) -> Parsed<Vec<String>> {
        let mut names = vec![self.name(what)?];
        loop {
            self.skip_inline();
            if !self.eat(",") {
                return Ok(names);
            }

            names.push(self.name(what)?);
        }
    }

    fn hole_format(&mut self, start: usize, end: usize) -> (usize, Option<Format>) {
        let hole = &self.text[start..end];
        let Some(at) = hole.rfind(" as ") else {
            return (end, None);
        };

        let saved = self.position;
        self.position = start + at + " as ".len();
        let format = self.format().ok().filter(|_| {
            self.skip_inline();
            self.position == end
        });
        self.position = saved;
        format.map_or((end, None), |format| (start + at, Some(format)))
    }

    fn format(&mut self) -> Parsed<Format> {
        let Some(word) = self.word().map(str::to_owned) else {
            return Err(self.unexpected("a format"));
        };

        Ok(match word.as_str() {
            "hex" => Format::Hex,
            "char" => Format::Char,
            "bytes" => Format::Bytes,
            "utf8" => Format::Utf8,
            "utf16" => Format::Utf16,
            "flags" | "enum" => {
                self.open_call(&word)?;
                let ty = self.type_expr(0)?;
                self.close_call(&word)?;
                if word == "flags" {
                    Format::Flags(ty)
                } else {
                    Format::Enum(ty)
                }
            }
            "duration" | "time" => {
                self.open_call(&word)?;
                self.skip_blank();
                let unit = self
                    .word()
                    .and_then(TimeUnit::parse)
                    .ok_or_else(|| self.unexpected("a unit of time: `ns`, `us`, `ms`, or `s`"))?;
                self.close_call(&word)?;
                if word == "duration" {
                    Format::Duration(unit)
                } else {
                    Format::Time(unit)
                }
            }
            _ => {
                return Err(self.error(format!(
                    "`{word}` is not a format: write `hex`, `char`, `bytes`, `utf8`, `utf16`, `flags(TYPE)`, `enum(TYPE)`, `duration(UNIT)`, or `time(UNIT)`"
                )));
            }
        })
    }

    fn eat_word_after_blank(&mut self, word: &str) -> bool {
        let start = self.position;
        self.skip_blank();
        if self.eat_word(word) {
            return true;
        }

        self.position = start;
        false
    }

    #[expect(clippy::too_many_lines, reason = "one arm per shape")]
    fn shape(&mut self, depth: usize) -> Parsed<Shape> {
        if depth > MAX_SHAPE_DEPTH {
            return Err(self.error(format!("shapes may nest at most {MAX_SHAPE_DEPTH} deep")));
        }

        self.skip_inline();
        let Some(word) = self.peek_word() else {
            return Err(self.unexpected("a shape"));
        };

        match word {
            "text" => {
                self.position += word.len();
                self.open_call("text")?;
                let pointer = self.expression()?;
                self.skip_blank();
                let length = if self.eat(",") {
                    Some(self.expression()?)
                } else {
                    None
                };

                self.close_call("text")?;
                Ok(Shape::Text { pointer, length })
            }
            "value" => {
                self.position += word.len();
                self.open_call("value")?;
                let value = self.expression()?;
                self.close_call("value")?;
                Ok(Shape::Value(value))
            }
            "empty" => {
                self.position += word.len();
                self.open_call("empty")?;
                self.skip_blank();
                let text = self.template()?;
                self.close_call("empty")?;
                Ok(Shape::Empty(text))
            }
            "sequence" | "map" => {
                self.position += word.len();
                self.open_call(word)?;
                self.skip_blank();
                let count = if self.eat_word("_") {
                    Count::Unknown
                } else {
                    Count::Known(self.expression()?)
                };

                self.close_call(word)?;
                let clauses = self.clauses()?;
                self.skip_blank();
                if word == "sequence" {
                    self.expect("=>", "before the element")?;
                    let element = self.expression()?;
                    return Ok(Shape::Sequence {
                        count,
                        clauses,
                        element,
                    });
                }
                self.expect("=>", "before the entry's key")?;
                let key = self.key()?;
                self.skip_blank();
                self.expect(":", "between the entry's key and value")?;
                let value = self.expression()?;
                Ok(Shape::Map {
                    count,
                    clauses,
                    key,
                    value,
                })
            }
            "if" => {
                self.position += word.len();
                let condition = self.expression()?;
                let then = self.branch(depth)?;
                self.skip_blank();
                self.expect_word("else", "after the `if` branch")?;
                self.skip_blank();
                let otherwise = if self.peek_word() == Some("if") {
                    self.shape(depth + 1)?
                } else {
                    self.branch(depth)?
                };

                Ok(Shape::If {
                    condition,
                    then: Box::new(then),
                    otherwise: Box::new(otherwise),
                })
            }
            "record" | "tuple" => {
                self.position += word.len();
                self.record(word == "tuple")
            }
            "dynamic" => {
                self.position += word.len();
                self.open_call("dynamic")?;
                let pointer = self.expression()?;
                self.skip_blank();
                self.expect(",", "between `dynamic`'s pointer and type")?;
                self.skip_blank();
                let ty = if self.eat_call("arg")? {
                    let of = self.type_expr(0)?;
                    self.skip_blank();
                    self.expect(",", "between `arg`'s type and position")?;
                    let index = self.expression()?;
                    self.close_call("arg")?;
                    DynamicType::Argument { of, index }
                } else {
                    let ty = self.type_expr(0)?;
                    if self.eat_word_after_blank("of") {
                        DynamicType::Function {
                            ty,
                            code: self.expression()?,
                        }
                    } else {
                        DynamicType::Fixed(ty)
                    }
                };

                self.close_call("dynamic")?;
                Ok(Shape::Dynamic { pointer, ty })
            }
            "match" => {
                self.position += word.len();
                self.match_shape(depth)
            }
            _ => Err(self.unexpected(
                "a shape: `text`, `value`, `empty`, `sequence`, `map`, `record`, `tuple`, `dynamic`, \
                 or `if`",
            )),
        }
    }

    fn match_shape(&mut self, depth: usize) -> Parsed<Shape> {
        let scrutinee = self.expression()?;
        self.skip_blank();
        self.expect("{", "to open the match's arms")?;
        let mut arms = Vec::new();
        let mut default = None;

        loop {
            self.skip_blank();
            if self.eat("}") {
                break;
            }

            if arms.len() == MAX_ARMS {
                return Err(self.error(format!("a match may have at most {MAX_ARMS} arms")));
            }

            let arm_start = self.position;
            if default.is_some() {
                return Err(self.error("the `_` arm is a match's last"));
            }

            let value = if self.eat_word("_") {
                None
            } else {
                Some(self.expression()?)
            };

            self.skip_blank();
            self.expect("=>", "after the arm's value")?;
            self.skip_blank();
            self.eat_word("show");
            let shape = self.shape(depth + 1)?;
            match value {
                Some(value) => {
                    let line = value.line;
                    let text = format!("({}) == ({})", scrutinee.text(), value.text());
                    let expression = Expression::parse_view(&text)
                        .map_err(|error| self.error_at(arm_start, error.to_string()))?;
                    arms.push((Expr { expression, line }, shape));
                }
                None => default = Some(shape),
            }

            self.skip_blank();
            self.eat(",");
        }

        if arms.is_empty() {
            return Err(self.error("a match needs an arm with a value"));
        }

        let mut shape = default.unwrap_or(Shape::Unmatched(scrutinee));

        for (condition, then) in arms.into_iter().rev() {
            shape = Shape::If {
                condition,
                then: Box::new(then),
                otherwise: Box::new(shape),
            };
        }

        Ok(shape)
    }

    fn record(&mut self, tuple: bool) -> Parsed<Shape> {
        self.skip_blank();
        self.expect("{", "to open the record")?;
        let mut members: Vec<(String, Expr)> = Vec::new();

        loop {
            self.skip_blank();
            if self.eat("}") {
                return Ok(Shape::Record { members, tuple });
            }

            if members.len() == MAX_RECORD_MEMBERS {
                return Err(self.error(format!(
                    "a record may have at most {MAX_RECORD_MEMBERS} members"
                )));
            }

            let start = self.position;
            let digits = self.rest().bytes().take_while(u8::is_ascii_digit).count();
            let name = if digits > 0 {
                self.position += digits;
                self.text[start..self.position].to_owned()
            } else {
                self.name("a member's name")?
            };

            if members.iter().any(|(existing, _)| *existing == name) {
                return Err(self.error_at(start, format!("the record has two members `{name}`")));
            }

            self.skip_inline();
            self.expect("=", "after the member's name")?;
            members.push((name, self.member_expression()?));
            self.skip_blank();
            self.eat(",");
        }
    }

    fn clauses(&mut self) -> Parsed<Vec<Clause>> {
        let mut clauses = Vec::new();

        loop {
            self.skip_blank();
            if self.peek_word() != Some("for") {
                break;
            }

            if clauses.len() == MAX_CLAUSES {
                return Err(self.error(format!("generators may nest at most {MAX_CLAUSES} deep")));
            }

            self.position += "for".len();
            let mut variables = vec![self.name("the generator's variable")?];

            loop {
                self.skip_inline();
                if !self.eat(",") {
                    break;
                }

                if variables.len() == crate::view::kernel::MAX_WORDS {
                    return Err(self.error(format!(
                        "a kernel's items have at most {} words",
                        crate::view::kernel::MAX_WORDS
                    )));
                }

                variables.push(self.name("the generator's next variable")?);
            }

            self.expect_word("in", "after the generator's variable")?;
            self.skip_inline();
            let start = self.position;
            let generator = self.generator()?;
            if variables.len() > 1 && !matches!(generator, Generator::Kernel { .. }) {
                return Err(self.error_at(start, "only a kernel's items have several variables"));
            }

            let mut items = Vec::new();

            loop {
                self.skip_blank();
                if self.eat_word("if") {
                    items.push(Item::Filter(self.expression()?));
                } else if self.eat_word("let") {
                    let name = self.name("a name")?;
                    self.skip_inline();
                    self.expect("=", "after the name")?;
                    items.push(Item::Let {
                        name,
                        value: self.expression()?,
                    });
                } else {
                    break;
                }
            }

            clauses.push(Clause {
                variables,
                generator,
                items,
            });
        }

        if clauses.is_empty() {
            return Err(self.unexpected("`for` and a generator after the count"));
        }

        Ok(clauses)
    }

    fn generator(&mut self) -> Parsed<Generator> {
        let Some(word @ ("range" | "list" | "inorder" | "kernel")) = self.peek_word() else {
            return Err(self.unexpected("a generator: `range`, `list`, `inorder`, or `kernel`"));
        };

        self.position += word.len();
        self.open_call(word)?;
        if word == "kernel" {
            return self.kernel();
        }

        let first = self.expression()?;
        let generator = match word {
            "range" => Generator::Range(first),
            "list" => Generator::List {
                head: first,
                next: self.link()?,
            },
            _ => Generator::Inorder {
                root: first,
                left: self.link()?,
                right: self.link()?,
            },
        };

        self.close_call(word)?;
        Ok(generator)
    }

    fn kernel(&mut self) -> Parsed<Generator> {
        self.skip_blank();
        let start = self.position;
        let name = self.string()?;
        if !is_kernel_name(&name) {
            return Err(self.error_at(start, KERNEL_NAME.to_owned()));
        }

        let mut arguments = Vec::new();

        loop {
            self.skip_blank();
            if !self.eat(",") {
                break;
            }

            if arguments.len() == crate::view::kernel::MAX_ARGUMENTS {
                return Err(self.error(format!(
                    "a kernel takes at most {} arguments",
                    crate::view::kernel::MAX_ARGUMENTS
                )));
            }

            self.skip_blank();
            arguments.push(self.expression()?);
        }

        self.close_call("kernel")?;
        Ok(Generator::Kernel {
            name,
            line: self.location(start).0,
            arguments,
        })
    }

    fn link(&mut self) -> Parsed<Link> {
        self.skip_blank();
        self.expect(",", "before the next argument")?;
        self.skip_blank();
        let parameter = self.name("the node's name")?;
        self.skip_blank();
        self.expect("=>", "after the node's name")?;
        let expression = self.expression()?;
        Ok(Link {
            parameter,
            expression,
        })
    }

    fn key(&mut self) -> Parsed<Expr> {
        self.skip_inline();
        let start = self.position;
        let end = self.scan_expression_until(true);
        let expression = self.expression_text(start, end)?;
        self.position = end;
        Ok(expression)
    }

    fn branch(&mut self, depth: usize) -> Parsed<Shape> {
        self.skip_blank();
        self.expect("{", "to open the branch")?;
        self.skip_blank();
        self.eat_word("show");
        let shape = self.shape(depth + 1)?;
        self.skip_blank();
        self.expect("}", "to close the branch")?;
        Ok(shape)
    }

    pub(super) fn eat_call(&mut self, name: &str) -> Parsed<bool> {
        let call = self.peek_word() == Some(name)
            && self.rest()[name.len()..].trim_start().starts_with('(');
        if call {
            self.position += name.len();
            self.open_call(name)?;
        }

        Ok(call)
    }

    pub(super) fn open_call(&mut self, name: &str) -> Parsed<()> {
        self.skip_inline();
        self.expect("(", &format!("after `{name}`"))
    }

    pub(super) fn close_call(&mut self, name: &str) -> Parsed<()> {
        self.skip_blank();
        self.expect(")", &format!("to close `{name}(`"))
    }

    fn string(&mut self) -> Parsed<String> {
        let start = self.position;
        if !self.eat("\"") {
            return Err(self.unexpected("a string in double quotes"));
        }

        let mut text = String::new();

        loop {
            let Some(character) = self.rest().chars().next() else {
                return Err(self.error_at(start, "the string is not closed"));
            };

            self.position += character.len_utf8();
            match character {
                '"' => return Ok(text),
                '\n' => return Err(self.error_at(start, "the string is not closed")),
                '\\' => text.push(self.escape(start)?),
                character => text.push(character),
            }
        }
    }

    fn escape(&mut self, start: usize) -> Parsed<char> {
        let Some(character) = self.rest().chars().next() else {
            return Err(self.error_at(start, "the string is not closed"));
        };

        self.position += character.len_utf8();
        Ok(match character {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '0' => '\0',
            '\\' | '"' | '\'' | '{' | '}' => character,
            _ => {
                return Err(self.error_at(
                    self.position - character.len_utf8() - 1,
                    format!("`\\{character}` is not an escape"),
                ));
            }
        })
    }

    fn template(&mut self) -> Parsed<Vec<Piece>> {
        let start = self.position;
        if !self.eat("\"") {
            return Err(self.unexpected("a summary in double quotes"));
        }

        let mut pieces = Vec::new();
        let mut literal = String::new();

        loop {
            let Some(character) = self.rest().chars().next() else {
                return Err(self.error_at(start, "the summary is not closed"));
            };

            match character {
                '"' => {
                    self.position += 1;
                    if !literal.is_empty() {
                        pieces.push(Piece::Literal(literal));
                    }

                    return Ok(pieces);
                }
                '\n' => return Err(self.error_at(start, "the summary is not closed")),
                '\\' => {
                    self.position += 1;
                    literal.push(self.escape(start)?);
                }
                '{' => {
                    self.position += 1;
                    if !literal.is_empty() {
                        pieces.push(Piece::Literal(std::mem::take(&mut literal)));
                    }

                    let end = self.rest().find('}').ok_or_else(|| {
                        self.error("the `{` in the summary is not closed with `}`")
                    })?;
                    let hole_start = self.position;
                    let hole = &self.text[hole_start..hole_start + end];
                    if hole.contains(['"', '\n']) {
                        return Err(self.error("a summary's `{…}` holds one expression"));
                    }

                    let (value_end, format) = self.hole_format(hole_start, hole_start + end);
                    pieces.push(Piece::Hole {
                        value: self.expression_text(hole_start, value_end)?,
                        format,
                    });
                    self.position = hole_start + end + 1;
                }
                '}' => return Err(self.error("write `\\}` for a `}` in a summary")),
                character => {
                    self.position += character.len_utf8();
                    literal.push(character);
                }
            }
        }
    }
}
