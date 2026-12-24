//! Finds the functions that a script's text gives a name. V8 lists a function only once the code
//! around it has run, which is too late for a breakpoint in it.

use std::cell::Cell;

/// Where a function may begin, in UTF-16 units. V8 knows whether one does: the text can also be
/// in a comment or a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// At the function's parameters.
    pub inside: usize,

    /// Just before the function. `None` at the start of the script.
    pub before: Option<usize>,

    /// Where the function ends, or somewhat later. V8 can pause here as an arrow function returns.
    pub end: usize,
}

/// A regular expression that finds the names in the texts that `candidates` is for.
#[must_use]
pub fn pattern<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut any = String::new();
    for name in names {
        if !any.is_empty() {
            any.push('|');
        }
        for character in name.chars() {
            if character.is_ascii_punctuation() {
                any.push('\\');
            }
            any.push(character);
        }
    }
    format!("(?:{any})(?![\\w$])")
}

/// Finds where the functions called `name` may begin: in declarations, methods, classes, and
/// values given to a variable or a property of that name.
#[must_use]
pub fn candidates(text: &[u16], name: &str) -> Vec<Candidate> {
    let script = Script {
        text,
        left: Cell::new(text.len().saturating_mul(READINGS)),
    };
    let first = name.encode_utf16().next();
    let length = name.encode_utf16().count();
    let mut found = Vec::new();
    for (start, &unit) in text.iter().enumerate() {
        if Some(unit) != first || !script.reads(start, name) {
            continue;
        }
        let end = start + length;
        let longer = (start.checked_sub(1))
            .is_some_and(|before| script.is_word(before) && !script.is(before, '#'));
        if !longer && !script.is_word(end) {
            let before = found.len();
            script.named(start, end, &mut found);
            if found.len() > before {
                found.retain(|function| !script.exports(*function, name));
            }
        }
    }
    found
}

/// How much of a script is read to find one name in it, in times its length.
const READINGS: usize = 64;

struct Script<'a> {
    text: &'a [u16],

    /// How many more units may be read. Brackets inside brackets are read again and again.
    left: Cell<usize>,
}

impl Script<'_> {
    fn is(&self, at: usize, character: char) -> bool {
        self.text.get(at).copied() == u16::try_from(u32::from(character)).ok()
    }

    /// Whether the text goes on with this at `at`.
    fn reads(&self, at: usize, words: &str) -> bool {
        let mut units = (at..).zip(words.encode_utf16());
        units.all(|(at, unit)| self.text.get(at) == Some(&unit))
    }

    fn spend(&self, units: usize) {
        self.left.set(self.left.get().saturating_sub(units));
    }

    fn character(&self, at: usize) -> Option<char> {
        let unit = *self.text.get(at)?;
        Some(char::from_u32(unit.into()).unwrap_or(char::REPLACEMENT_CHARACTER))
    }

    fn is_space(&self, at: usize) -> bool {
        (self.character(at)).is_some_and(|it| it.is_whitespace() || it == '\u{FEFF}')
    }

    /// Whether the unit is part of a name, a number or a keyword.
    fn is_word(&self, at: usize) -> bool {
        self.character(at).is_some_and(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '$' | '#' | '\\')
                || (!character.is_ascii() && !self.is_space(at))
        })
    }

    fn ends_line(&self, at: usize) -> bool {
        matches!(
            self.character(at),
            Some('\n' | '\r' | '\u{2028}' | '\u{2029}')
        )
    }

    /// Whether the token is this word, which is ASCII.
    fn is_the_word(&self, token: Token, word: &str) -> bool {
        token.end - token.start == word.len() && self.reads(token.start, word)
    }

    const fn tokens(&self, at: usize) -> Tokens<'_> {
        Tokens {
            script: self,
            at,
            open: Vec::new(),
            operand: false,
        }
    }

    /// Where the spaces and comments that begin at `at` end.
    fn after_blank(&self, mut at: usize) -> usize {
        loop {
            if self.is_space(at) {
                at += 1;
            } else if self.is(at, '/') && self.is(at + 1, '/') {
                while at < self.text.len() && !self.ends_line(at) {
                    at += 1;
                }
            } else if self.is(at, '/') && self.is(at + 1, '*') {
                at += 2;
                while at < self.text.len() && !(self.is(at, '*') && self.is(at + 1, '/')) {
                    at += 1;
                }
                at += 2;
            } else {
                return at.min(self.text.len());
            }
        }
    }

    /// Where the word before `end`, or before the spaces there, begins.
    fn word_before(&self, end: usize, word: &str) -> Option<usize> {
        let end = self.before_spaces(end);
        let start = end.checked_sub(word.len())?;
        let longer = start.checked_sub(1).is_some_and(|it| self.is_word(it));
        (self.reads(start, word) && !longer).then_some(start)
    }

    fn before_spaces(&self, mut end: usize) -> usize {
        while let Some(before) = end.checked_sub(1)
            && self.is_space(before)
        {
            end = before;
        }
        end
    }

    /// Finds the functions that the name in `start..end` is given to.
    fn named(&self, mut start: usize, mut end: usize, found: &mut Vec<Candidate>) {
        if start > 0 && self.is(start - 1, '#') {
            start -= 1;
        }
        let quoted = (['"', '\''].into_iter())
            .any(|quote| start > 0 && self.is(start - 1, quote) && self.is(end, quote));
        if quoted {
            (start, end) = (start - 1, end + 1);
            if start > 0 && self.is(start - 1, '[') && self.is(end, ']') {
                (start, end) = (start - 1, end + 1);
            }
        }

        if self.word_before(start, "class").is_some() {
            found.extend(self.constructor(end));
            return;
        }
        if self.word_before(start, "export").is_some() {
            // `export default` names what follows it.
            self.values(end, end, found);
            return;
        }
        let mut tokens = self.tokens(end);
        tokens.operand = true;
        let Some(next) = tokens.next() else { return };
        if self.is(next.start, '(') {
            let before = self.declaration(start).checked_sub(1);
            found.extend(tokens.parameters_and_body(next, before));
            return;
        }

        let operators = ["??=", "||=", "&&=", "=", ":"];
        let Some(operator) = (operators.into_iter()).find(|it| self.reads(next.start, it)) else {
            return;
        };
        let value = next.start + operator.len();
        let compared = operator == "=" && (self.is(value, '=') || self.is(value, '>'));
        let of_a_condition = operator == ":"
            && (self.word_before(start, "case").is_some()
                || (self.before_spaces(start).checked_sub(1))
                    .is_some_and(|before| self.is(before, '?')));
        if !compared && !of_a_condition {
            self.values(value, next.start, found);
        }
    }

    /// Whether the function only gives the variable of its own name. Bundlers write one for each
    /// export, and a program calls it whenever it uses the export.
    fn exports(&self, function: Candidate, name: &str) -> bool {
        let forms = [
            format!("()=>{name}"),
            format!("()=>({name})"),
            format!("(){{return {name}}}"),
            format!("(){{return {name};}}"),
        ];
        let mut tokens = self.tokens(function.inside);
        let mut text = String::new();
        while tokens.at < function.end
            && forms.iter().any(|form| form.starts_with(&text))
            && let Some(token) = tokens.next()
        {
            let units = self.text.get(token.start..token.end).unwrap_or_default();
            text.push_str(&String::from_utf16_lossy(units));
            if text.ends_with("return") {
                text.push(' ');
            }
        }
        forms.contains(&text)
    }

    /// Where a declaration or a method with its name at `name` begins.
    fn declaration(&self, name: usize) -> usize {
        let mut start = name;
        loop {
            let end = self.before_spaces(start);
            let words = ["async", "get", "set", "static", "function"];
            if let Some(word) = words.iter().find_map(|word| self.word_before(end, word)) {
                start = word;
            } else if end > 0 && self.is(end - 1, '*') {
                start = end - 1;
            } else {
                return start;
            }
        }
    }

    /// Finds the functions that the expression at `at` may give, such as either of `a ? b : c`.
    fn values(&self, at: usize, before: usize, found: &mut Vec<Candidate>) {
        let mut tokens = self.tokens(at);
        // How many functions came before each parenthesis that is open.
        let mut parentheses = Vec::new();
        loop {
            let operand = tokens.operand;
            let Some(token) = tokens.next_of_expression() else {
                return;
            };
            if !operand && let Some((function, end)) = self.literal(token.start, before) {
                if token.kind == Kind::Open {
                    tokens.open.pop();
                }
                (tokens.at, tokens.operand) = (end, true);
                // What a call gives is not the function that is called.
                if !tokens.calls() {
                    found.extend(function);
                }
                continue;
            }

            match token.kind {
                Kind::Open if !operand && self.is(token.start, '(') => {
                    parentheses.push(found.len());
                }
                Kind::Open => tokens.skip_brackets(),
                Kind::Close => {
                    let outside = parentheses.pop().unwrap_or_default();
                    if tokens.calls() {
                        found.truncate(outside);
                    }
                }
                Kind::Word | Kind::Literal | Kind::Operator => {}
            }
        }
    }

    /// The function or class written at `at`, and where it ends. A class may have no constructor.
    fn literal(&self, at: usize, before: usize) -> Option<(Option<Candidate>, usize)> {
        let mut tokens = self.tokens(at);
        let mut token = tokens.next()?;
        if self.is_the_word(token, "class") {
            let function = self.constructor(tokens.at);
            tokens.class_body()?;
            tokens.skip_brackets();
            return Some((function, tokens.at));
        }

        if self.is_the_word(token, "async") {
            token = tokens.next()?;
        }
        if self.is_the_word(token, "function") {
            token = tokens.next()?;
            while token.kind == Kind::Word || self.is(token.start, '*') {
                token = tokens.next()?;
            }
            let function = tokens.parameters_and_body(token, Some(before))?;
            return Some((Some(function), function.end));
        }

        match token.kind {
            Kind::Word => {}
            Kind::Open if self.is(token.start, '(') => tokens.skip_brackets(),
            _ => return None,
        }
        let arrow = tokens.next()?;
        if !self.reads(arrow.start, "=>") {
            return None;
        }
        let function = Candidate {
            inside: token.start,
            before: Some(before),
            end: tokens.arrow_body(),
        };
        Some((Some(function), function.end))
    }

    /// The constructor of the class whose name, if any, ends at `at`.
    fn constructor(&self, at: usize) -> Option<Candidate> {
        let mut tokens = self.tokens(at);
        tokens.class_body()?;
        loop {
            let token = tokens.next()?;
            match token.kind {
                Kind::Open => tokens.skip_brackets(),
                Kind::Close => return None,
                Kind::Word if self.is_the_word(token, "constructor") => {
                    let mut rest = self.tokens(tokens.at);
                    rest.operand = true;
                    let before = token.start.checked_sub(1);
                    let function = (rest.next())
                        .and_then(|parameters| rest.parameters_and_body(parameters, before));
                    if function.is_some() {
                        return function;
                    }
                }
                Kind::Word | Kind::Literal | Kind::Operator => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,

    /// A string, a template or a regular expression.
    Literal,

    Open,
    Close,
    Operator,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

struct Tokens<'a> {
    script: &'a Script<'a>,
    at: usize,

    /// The brackets that are open, and whether each is one that a template holds.
    open: Vec<bool>,

    /// Whether an operand came last, so that a `/` divides it.
    operand: bool,
}

impl Iterator for Tokens<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        let script = self.script;
        let start = script.after_blank(self.at);
        script.spend(start - self.at);
        if script.left.get() == 0 {
            return None;
        }
        let (kind, end) = match script.character(start)? {
            quote @ ('"' | '\'') => self
                .string(start, quote)
                .map_or((Kind::Operator, start + 1), |end| (Kind::Literal, end)),
            '`' => self.template(start + 1, false),
            '/' if !self.operand => self
                .regular_expression(start)
                .map_or((Kind::Operator, start + 1), |end| (Kind::Literal, end)),
            '(' | '[' | '{' => {
                self.open.push(false);
                (Kind::Open, start + 1)
            }
            ')' | ']' | '}' => match self.open.pop() {
                Some(true) => self.template(start + 1, true),
                Some(false) | None => (Kind::Close, start + 1),
            },
            '=' if script.is(start + 1, '>') => (Kind::Operator, start + 2),
            '?' if script.is(start + 1, '?') || script.is(start + 1, '.') => {
                (Kind::Operator, start + 2)
            }
            _ if script.is_word(start) => (Kind::Word, self.word(start)),
            _ => (Kind::Operator, start + 1),
        };

        script.spend(end - start);
        self.at = end;
        let token = Token { kind, start, end };
        self.operand = match kind {
            Kind::Word => !self.is_operator(token),
            Kind::Literal | Kind::Close => true,
            Kind::Open | Kind::Operator => false,
        };
        Some(token)
    }
}

impl Tokens<'_> {
    /// Whether the word is one that an operand follows.
    fn is_operator(&self, word: Token) -> bool {
        const OPERATORS: [&str; 14] = [
            "await",
            "case",
            "delete",
            "do",
            "else",
            "in",
            "instanceof",
            "new",
            "of",
            "return",
            "throw",
            "typeof",
            "void",
            "yield",
        ];
        (OPERATORS.iter()).any(|operator| self.script.is_the_word(word, operator))
    }

    fn word(&self, mut at: usize) -> usize {
        while self.script.is_word(at) {
            at += 1;
        }
        at
    }

    fn string(&self, start: usize, quote: char) -> Option<usize> {
        let mut at = start + 1;
        while !self.script.is(at, quote) {
            if self.script.is(at, '\\') {
                at += 1;
            } else if at >= self.script.text.len() || self.script.ends_line(at) {
                self.script.spend(at - start);
                return None;
            }
            at += 1;
        }
        Some(at + 1)
    }

    fn regular_expression(&self, start: usize) -> Option<usize> {
        let script = self.script;
        let mut at = start + 1;
        let mut in_class = false;
        while in_class || !script.is(at, '/') {
            if at >= script.text.len() || script.ends_line(at) {
                script.spend(at - start);
                return None;
            }
            match script.character(at) {
                Some('\\') => at += 1,
                Some('[') => in_class = true,
                Some(']') => in_class = false,
                _ => {}
            }
            at += 1;
        }
        Some(self.word(at + 1))
    }

    /// Reads a template's own text, up to its end or to the next `${`.
    fn template(&mut self, mut at: usize, continues: bool) -> (Kind, usize) {
        while at < self.script.text.len() {
            if self.script.is(at, '`') {
                at += 1;
                break;
            }
            if self.script.is(at, '$') && self.script.is(at + 1, '{') {
                self.open.push(true);
                let kind = if continues {
                    Kind::Operator
                } else {
                    Kind::Open
                };
                return (kind, at + 2);
            }
            at += if self.script.is(at, '\\') { 2 } else { 1 };
        }
        let kind = if continues {
            Kind::Close
        } else {
            Kind::Literal
        };
        (kind, at.min(self.script.text.len()))
    }

    /// Skips to the end of the bracket that was just read.
    fn skip_brackets(&mut self) {
        let depth = self.open.len();
        while self.open.len() >= depth && self.next().is_some() {}
    }

    /// Reads a class up to its body.
    fn class_body(&mut self) -> Option<Token> {
        loop {
            let token = self.next()?;
            match token.kind {
                Kind::Open if self.script.is(token.start, '{') => return Some(token),
                Kind::Open => self.skip_brackets(),
                Kind::Close => return None,
                Kind::Word | Kind::Literal | Kind::Operator => {}
            }
        }
    }

    /// Reads the rest of a function from the token that is to begin its parameters.
    fn parameters_and_body(
        &mut self,
        parameters: Token,
        before: Option<usize>,
    ) -> Option<Candidate> {
        if !self.script.is(parameters.start, '(') {
            return None;
        }
        self.skip_brackets();
        let body = self.next()?;
        if !self.script.is(body.start, '{') {
            return None;
        }
        self.skip_brackets();
        Some(Candidate {
            inside: parameters.start,
            before,
            end: self.at,
        })
    }

    /// Reads what follows an arrow, and says where it ends.
    fn arrow_body(&mut self) -> usize {
        let start = self.script.after_blank(self.at);
        if self.script.is(start, '{') {
            self.next();
            self.skip_brackets();
            return self.at;
        }
        let mut conditions = 0_usize;
        loop {
            let end = self.at;
            let Some(token) = self.next_of_expression() else {
                return end;
            };
            if token.kind == Kind::Open {
                self.skip_brackets();
            } else if self.script.is(token.start, '?') && token.end - token.start == 1 {
                conditions += 1;
            } else if self.script.is(token.start, ':') {
                // The arrow function is the first choice of a condition around it.
                let Some(within) = conditions.checked_sub(1) else {
                    self.at = end;
                    return end;
                };
                conditions = within;
            }
        }
    }

    /// The next token of an expression, or `None` where it ends.
    fn next_of_expression(&mut self) -> Option<Token> {
        let (at, operand) = (self.at, self.operand);
        let outermost = self.open.is_empty();
        let token = self.next()?;
        let script = self.script;
        let ends = match token.kind {
            Kind::Operator => {
                outermost && (script.is(token.start, ',') || script.is(token.start, ';'))
            }
            Kind::Close => outermost,
            // Two operands in a row are two statements, on two lines.
            Kind::Word => operand && !self.is_operator(token),
            Kind::Literal => operand && !script.is(token.start, '`'),
            Kind::Open => operand && script.is(token.start, '{'),
        };
        if ends {
            self.at = at;
            return None;
        }
        Some(token)
    }

    /// Whether a call comes next.
    fn calls(&self) -> bool {
        self.script.is(self.script.after_blank(self.at), '(')
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The text of each function called `target`, and whether something comes before it.
    fn found(text: &str) -> Vec<(String, bool)> {
        let units = text.encode_utf16().collect::<Vec<_>>();
        (candidates(&units, "target").into_iter())
            .map(|function| {
                let text = String::from_utf16_lossy(&units[function.inside..function.end]);
                (text, function.before.is_some())
            })
            .collect()
    }

    #[test]
    fn a_function_is_found_however_it_gets_its_name() {
        let block = [
            "function target() { a }",
            "async function* target () { a }",
            "const target = function () { a };",
            "const target = () => { a };",
            "const target = async (x) => { a }, y = 1;",
            "exports.target = function other() { a };",
            "exports.other = exports.target = function () { a };",
            "A.prototype.target = function () { a };",
            "o.target ??= () => { a };",
            "const target = o.target || function () { a };",
            "const target = (function () { a });",
            "const target = (0, function () { a });",
            "const target = function () { a }.bind(o);",
            "const o = { target: /* one */ function () { a } };",
            "const o = { 'target': () => { a }, b: 1 };",
            "const o = { target() { a } };",
            "const o = { ['target']() { a } };",
            "const o = { async *target() { a } };",
            "class A { target() { a } }",
            "class A { static async target() { a } }",
            "class A { get target() { a } }",
            "class A { #target() { a } }",
            "class A { target = () => { a }; }",
            "class target { constructor() { a } }",
            "class target extends mix({ b: 1 }) { b = 1; c() {} constructor() { a } }",
            "exports.target = class extends B { constructor() { a } };",
            "function outer() { return () => { function target() { a } }; }",
            "const { target = () => { a } } = o;",
        ];
        for text in block {
            let functions = found(text);
            assert_eq!(functions.len(), 1, "{text}");
            assert!(functions[0].0.ends_with("{ a }"), "{text}: {functions:?}");
        }

        for (text, functions) in [
            ("const target = x => x + 1;", vec!["x => x + 1"]),
            ("const target = x => x ? 1 : 2\nb", vec!["x => x ? 1 : 2"]),
            ("f(target = (x) => [x, 1], 2)", vec!["(x) => [x, 1]"]),
            ("const target = () => a.target;", vec!["() => a.target"]),
            ("const target = () => targets;", vec!["() => targets"]),
            (
                "const target = a?.b ? x => x : y => y;",
                vec!["x => x", "y => y"],
            ),
            (
                "function target(a = ')', { b } = {}) {}",
                vec!["(a = ')', { b } = {}) {}"],
            ),
        ] {
            let texts = found(text).into_iter().map(|(text, _)| text);
            assert_eq!(texts.collect::<Vec<_>>(), functions, "{text}");
        }
    }

    #[test]
    fn what_only_mentions_the_name_is_not_a_function() {
        for text in [
            "target(() => { a });",
            "if (target(1)) { a }",
            "const target = 1, b = () => { a };",
            "const target = b\nc = () => { a };",
            "target == (() => { a });",
            "const target = function () { a }();",
            "const target = (() => { a })();",
            "const target = call(() => { a });",
            "const b = c ? target : () => { a };",
            "switch (b) { case target: () => { a }; }",
            "function targets() { a } function my_target() { a } function $target() { a }",
            "class target { b() { a } } class C { constructor() { a } }",
            // How esbuild, webpack and SWC write an export.
            "__export(a, { target: () => target });",
            "d(a, { \"target\": () => (/* binding */ target) });",
            "_export(a, { target: function() { return target; } });",
            "_export(a, { get target () {\n return target\n} });",
            "",
        ] {
            assert_eq!(found(text), [], "{text}");
        }
    }

    #[test]
    fn a_function_ends_after_brackets_that_are_not_code() {
        for body in [
            "{ '}' }",
            "{ \"\\\"}\" }",
            "{ /[/}]\\/}/g.test(b) }",
            "{ a = b / 2; '}' / 1 }",
            "{ `}${`}${{ b: '}' }}`}}` }",
            "{ /* } */ b // }\n }",
            "{ return /}/ }",
        ] {
            let text = format!("function target() {body} }}");
            assert_eq!(found(&text), [(format!("() {body}"), false)], "{text}");
        }
    }

    #[test]
    fn a_name_is_looked_for_as_v8_reads_it() {
        assert_eq!(pattern(["a", "$b"]), r"(?:a|\$b)(?![\w$])");
    }

    #[test]
    fn a_text_made_to_be_read_again_and_again_is_given_up_on() {
        for part in [
            "target=(",
            "target=`${",
            "target=/[",
            "target=/*",
            "target='",
        ] {
            let text = part.repeat(20_000).encode_utf16().collect::<Vec<_>>();
            assert!(candidates(&text, "target").is_empty(), "{part}");
        }
    }

    proptest! {
        #[test]
        fn a_function_lies_within_any_text(
            parts in prop::collection::vec(
                prop::sample::select(vec![
                    "target", "function", "class", "constructor", "async", "get", "=>", "=", ":",
                    "?", "?.", "(", ")", "{", "}", "[", "]", "`", "${", "'", "\"", "/", "//", "/*",
                    "*/", "*", "#", "\\", ",", ";", "\n", " ", "x", "\u{1F600}", "export",
                ]),
                0..40,
            )
        ) {
            let text = parts.concat().encode_utf16().collect::<Vec<_>>();
            for function in candidates(&text, "target") {
                prop_assert!(function.before.is_none_or(|before| before < function.inside));
                prop_assert!(function.inside < function.end && function.end <= text.len());
            }
        }
    }
}
