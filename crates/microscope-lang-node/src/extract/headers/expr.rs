//! C++ header text helpers and constant-expression evaluator for V8 layout extraction.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Clone, Copy)]
pub(super) enum Names {
    V8,
    Plain,
}

pub(super) fn class_statements(body: &str) -> Vec<(String, bool)> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let (mut depth, mut conditionals) = (0, 0_usize);
    let mut conditional = false;
    for line in body.lines() {
        let directive = line.trim_start();
        if depth == 0 && directive.starts_with('#') {
            if directive.starts_with("#if") {
                conditionals += 1;
            } else if directive.starts_with("#endif") {
                conditionals = conditionals.checked_sub(1).expect("a balanced #endif");
            }
            continue;
        }
        for c in line.chars().chain(std::iter::once('\n')) {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        statements.push((std::mem::take(&mut current), conditional));
                        conditional = false;
                    }
                }
                ';' if depth == 0 => {
                    statements.push((
                        std::mem::take(&mut current),
                        conditional || conditionals > 0,
                    ));
                    conditional = false;
                }
                c if depth == 0 => {
                    if !c.is_whitespace() && conditionals > 0 {
                        conditional = true;
                    }
                    current.push(c);
                }
                _ => {}
            }
        }
    }
    assert!(
        current.trim().is_empty(),
        "a class body ends in {current:?}"
    );
    statements
}

pub(super) fn without_windows(body: &str) -> String {
    let mut kept = String::new();
    let mut windows: Option<bool> = None;
    for line in body.lines() {
        match (line.trim(), windows) {
            ("#ifdef V8_TARGET_OS_WIN", None) => windows = Some(true),
            ("#else", Some(true)) => windows = Some(false),
            (endif, Some(_)) if endif.starts_with("#endif") => windows = None,
            (_, Some(true)) => {}
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    assert!(windows.is_none(), "an unclosed #ifdef V8_TARGET_OS_WIN");
    kept
}

pub(super) fn align(value: i64, alignment: i64) -> i64 {
    (value + alignment - 1) / alignment * alignment
}

pub(super) fn type_size(globals: &str, ty: &str) -> i64 {
    match ty {
        "int16_t" | "uint16_t" => 2,
        "int" | "int32_t" | "uint32_t" => 4,
        "int64_t" | "uint64_t" | "void*" | "intptr_t" | "uintptr_t" | "size_t" => 8,
        "uint8_t" | "int8_t" => 1,
        "Address" if globals.contains("using Address = uintptr_t;") => 8,
        _ => panic!("no size of the type {ty:?}"),
    }
}

pub(super) fn members(body: &str) -> Vec<(String, String)> {
    let mut depth = 0;
    let body: String = body
        .chars()
        .filter(|&c| {
            let outside = depth == 0;
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            outside && depth == 0 && c != '}'
        })
        .collect();
    let body = body.as_str();
    let pattern = Regex::new(r"(?m)^\s*([\w:]+)\s+(\w+)\s*(?:=[^;\n]*)?;\s*$").expect("a pattern");
    pattern
        .captures_iter(body)
        .filter(|captures| {
            !matches!(
                &captures[1],
                "using" | "return" | "static" | "friend" | "typedef" | "class" | "struct"
            )
        })
        .map(|captures| (captures[1].to_owned(), captures[2].to_owned()))
        .collect()
}

pub(super) const FRAME_CLASSES: [(&str, &str); 4] = [
    ("InterpreterFrameConstants", "UnoptimizedFrameConstants"),
    ("UnoptimizedFrameConstants", "StandardFrameConstants"),
    ("StandardFrameConstants", "CommonFrameConstants"),
    ("CommonFrameConstants", "AllStatic"),
];

pub(super) fn expand_macros(
    text: &str,
    macros: &BTreeMap<String, Vec<(Vec<String>, String)>>,
) -> String {
    let call = Regex::new(r"\b(\w+)\s*\(").expect("a pattern");
    let identifier = Regex::new(r"\w+").expect("a pattern");
    let mut text = text.to_owned();
    let mut at = 0;
    for _ in 0..10_000 {
        let Some(found) = call.captures_at(&text, at) else {
            return text;
        };
        let whole = found.get(0).expect("the match").range();
        let name = found[1].to_owned();
        let Some(definitions) = macros.get(&name) else {
            at = whole.end;
            continue;
        };
        let [(parameters, body)] = definitions.as_slice() else {
            panic!("{name} has {} definitions", definitions.len());
        };
        assert!(!body.contains('#'), "{name} stringizes or pastes: {body:?}");

        let mut depth = 1;
        let mut arguments = vec![String::new()];
        let mut end = None;
        for (index, c) in text[whole.end..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 1 => {
                    arguments.push(String::new());
                    continue;
                }
                _ => {}
            }
            if depth == 0 {
                end = Some(whole.end + index + 1);
                break;
            }
            arguments.last_mut().expect("an argument").push(c);
        }
        let end = end.unwrap_or_else(|| panic!("an unbalanced call of {name}"));
        let arguments: Vec<&str> = arguments.iter().map(|argument| argument.trim()).collect();
        assert_eq!(
            arguments.len(),
            parameters.len(),
            "{name} is called with {arguments:?}"
        );
        let expanded = identifier.replace_all(body, |token: &regex::Captures<'_>| {
            parameters
                .iter()
                .position(|parameter| *parameter == token[0])
                .map_or_else(|| token[0].to_owned(), |at| arguments[at].to_owned())
        });
        text.replace_range(whole.start..end, expanded.trim());
        at = whole.start;
    }
    panic!("the macros do not finish expanding")
}

pub(super) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn data_members(body: &str) -> Vec<String> {
    let mut depth = 0;
    let outside: String = body
        .chars()
        .filter(|&c| {
            let outside = depth == 0;
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            outside && depth == 0 && c != '}'
        })
        .collect();
    let pattern =
        Regex::new(r"(?m)^\s*([\w:]+(?:<[^;()=]*>)?\s+\w+_(?:\[\d+\])?;)\s*$").expect("a pattern");
    pattern
        .captures_iter(&outside)
        .map(|captures| normalized(&captures[1]))
        .collect()
}

pub(super) fn strip_comments(text: &str) -> String {
    static BLOCK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").expect("a pattern"));
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"//[^\n]*").expect("a pattern"));
    LINE.replace_all(&BLOCK.replace_all(text, ""), "")
        .into_owned()
}

pub(super) fn release(text: &str) -> String {
    let mut open: Vec<Option<bool>> = Vec::new();
    let compiled = |open: &[Option<bool>]| open.iter().all(|branch| branch.unwrap_or(true));
    let debug = |condition: &str| matches!(condition.trim(), "DEBUG" | "defined(DEBUG)");
    let mut kept = String::with_capacity(text.len());
    for line in text.lines() {
        let directive = line.trim_start();
        let outer = compiled(&open);
        let keep = if let Some(condition) = directive
            .strip_prefix("#ifdef ")
            .or_else(|| directive.strip_prefix("#if "))
        {
            open.push(debug(condition).then_some(false));
            outer && !debug(condition)
        } else if let Some(condition) = directive.strip_prefix("#ifndef ") {
            open.push(debug(condition).then_some(true));
            outer && !debug(condition)
        } else if directive.starts_with("#el") {
            match open.last_mut() {
                Some(Some(branch)) => {
                    assert!(
                        directive.starts_with("#else"),
                        "a DEBUG conditional has {line:?}"
                    );
                    *branch = !*branch;
                    false
                }
                _ => compiled(&open[..open.len().saturating_sub(1)]),
            }
        } else if directive.starts_with("#endif") {
            match open.pop() {
                Some(Some(_)) => false,
                _ => compiled(&open),
            }
        } else {
            outer
        };
        if keep {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

pub(super) fn macro_body(text: &str, head: &str) -> String {
    let rest = text
        .split_once(head)
        .unwrap_or_else(|| panic!("no {head}"))
        .1;
    let mut body = String::new();
    for line in rest.lines() {
        let trimmed = line.trim_end();
        if let Some(continued) = trimmed.strip_suffix('\\') {
            body.push_str(continued);
            body.push(' ');
        } else {
            body.push_str(trimmed);
            break;
        }
    }
    body
}

pub(super) fn v_entries(body: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("V(") {
        let arguments = &rest[at + 2..];
        let mut depth = 1;
        let end = arguments
            .char_indices()
            .find(|&(_, c)| {
                depth += match c {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth == 0
            })
            .map_or_else(|| panic!("an unbalanced V( in {body:?}"), |(end, _)| end);
        let (name, value) = arguments[..end]
            .split_once(',')
            .unwrap_or_else(|| panic!("V({}) has one argument", &arguments[..end]));
        entries.push((name.trim().to_owned(), value.trim().to_owned()));
        rest = &arguments[end..];
    }
    entries
}

pub(super) fn class_body<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let pattern = format!(
        r"(?:class|struct)\s+(?:[A-Z_0-9]+(?:\([A-Z_0-9]+\))?\s+)*{name}\b\s*(?:final\s*)?(?::[^;{{]*)?\{{"
    );
    let open = Regex::new(&pattern).expect("a pattern").find(text)?.end();
    let mut depth = 1;
    let body = &text[open..];
    let end = body.char_indices().find(|&(_, c)| {
        depth += match c {
            '{' => 1,
            '}' => -1,
            _ => 0,
        };
        depth == 0
    })?;
    Some(&body[..end.0])
}

pub(super) fn namespace_constant(text: &str, name: &str) -> Option<String> {
    let pattern =
        format!(r"(?m)^(?:static\s+)?(?:const|constexpr)\s+[\w:]+\s+{name}\s*=\s*([^;]+);");
    Some(
        Regex::new(&pattern).ok()?.captures(text)?[1]
            .trim()
            .to_owned(),
    )
}

pub(in crate::extract) fn eval(
    expression: &str,
    lookup: &dyn Fn(&str) -> Option<i64>,
) -> Option<i64> {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[A-Za-z_][\w:]*|0x[0-9a-fA-F]+[uUlL]*|\d+[uUlL]*|<<|==|[-+*|()?:]")
            .expect("a pattern")
    });
    let tokens = TOKENS
        .find_iter(expression)
        .map(|token| token.as_str())
        .collect::<Vec<_>>();
    let joined: String = tokens.concat();
    let spaceless: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
    if joined != spaceless {
        return None;
    }

    let mut parser = Parser {
        tokens,
        at: 0,
        lookup,
    };
    let value = parser.ternary()?;
    (parser.at == parser.tokens.len()).then_some(value)
}

struct Parser<'a> {
    tokens: Vec<&'a str>,
    at: usize,
    lookup: &'a dyn Fn(&str) -> Option<i64>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.tokens.get(self.at).copied()
    }

    fn eat(&mut self, token: &str) -> bool {
        let found = self.peek() == Some(token);
        self.at += usize::from(found);
        found
    }

    fn ternary(&mut self) -> Option<i64> {
        let condition = self.or()?;
        if !self.eat("?") {
            return Some(condition);
        }
        let then = self.ternary()?;
        self.eat(":").then_some(())?;
        let otherwise = self.ternary()?;
        Some(if condition != 0 { then } else { otherwise })
    }

    fn or(&mut self) -> Option<i64> {
        let mut value = self.equality()?;
        while self.eat("|") {
            value |= self.equality()?;
        }
        Some(value)
    }

    fn equality(&mut self) -> Option<i64> {
        let mut value = self.shift()?;
        while self.eat("==") {
            value = i64::from(value == self.shift()?);
        }
        Some(value)
    }

    fn shift(&mut self) -> Option<i64> {
        let mut value = self.sum()?;
        while self.eat("<<") {
            value = value.checked_shl(u32::try_from(self.sum()?).ok()?)?;
        }
        Some(value)
    }

    fn sum(&mut self) -> Option<i64> {
        let mut value = self.product()?;
        loop {
            if self.eat("+") {
                value = value.checked_add(self.product()?)?;
            } else if self.eat("-") {
                value = value.checked_sub(self.product()?)?;
            } else {
                return Some(value);
            }
        }
    }

    fn product(&mut self) -> Option<i64> {
        let mut value = self.unary()?;
        while self.eat("*") {
            value = value.checked_mul(self.unary()?)?;
        }
        Some(value)
    }

    fn unary(&mut self) -> Option<i64> {
        if self.eat("-") {
            return self.unary()?.checked_neg();
        }
        if self.eat("(") {
            let value = self.ternary()?;
            return self.eat(")").then_some(value);
        }

        let token = self.peek()?;
        self.at += 1;
        let digits = token.trim_end_matches(['u', 'U', 'l', 'L']);
        if let Some(hex) = digits.strip_prefix("0x") {
            return u64::from_str_radix(hex, 16)
                .ok()
                .and_then(|value| i64::try_from(value).ok());
        }
        if digits.starts_with(|c: char| c.is_ascii_digit()) {
            return digits.parse().ok();
        }
        (self.lookup)(token)
    }
}

#[test]
fn expressions_evaluate_as_cpp_does() {
    let lookup = |name: &str| match name {
        "kTen" => Some(10),
        "A::kOne" | "ON_BOOL" => Some(1),
        _ => None,
    };
    assert_eq!(eval("1 << 1", &lookup), Some(2));
    assert_eq!(eval("A::kOne + 1", &lookup), Some(2));
    assert_eq!(eval("ON_BOOL ? 12 : 8", &lookup), Some(12));
    assert_eq!(eval("-1", &lookup), Some(-1));
    assert_eq!(eval("0xffffull", &lookup), Some(0xffff));
    assert_eq!(eval("(kTen - 2) * 2 | 1", &lookup), Some(17));
    assert_eq!(eval("kTen == 8 ? 0 : kTen", &lookup), Some(10));
    assert_eq!(eval("2 * 4 == 8 ? 0 : 1", &lookup), Some(0));
    assert_eq!(eval("kUnknown + 1", &lookup), None);
    assert_eq!(eval("sizeof(int)", &lookup), None);
}

#[test]
fn field_lists_fail_on_what_they_do_not_know() {
    let entries = v_entries(
        "V(kAOffset, kTaggedSize) V(kBOffset, X ? 0 : kIntSize) V(kUnalignedSize, OBJECT_POINTER_PADDING(kUnalignedSize))",
    );
    assert_eq!(
        entries,
        [
            ("kAOffset".to_owned(), "kTaggedSize".to_owned()),
            ("kBOffset".to_owned(), "X ? 0 : kIntSize".to_owned()),
            (
                "kUnalignedSize".to_owned(),
                "OBJECT_POINTER_PADDING(kUnalignedSize)".to_owned()
            ),
        ]
    );
    let headers = super::Headers {
        files: BTreeMap::new(),
        config: BTreeMap::from([("X", true)]),
    };
    assert_eq!(headers.field_size("X ? 0 : 4ignored"), 0);
    let unknown = std::panic::catch_unwind(|| headers.field_size("UNKNOWN_BOOL ? 0 : 0"));
    assert!(unknown.is_err(), "an unknown configuration fails");
    let odd = std::panic::catch_unwind(|| headers.field_size("sizeof(Foo)"));
    assert!(odd.is_err(), "an unknown size fails");
}

#[test]
fn thread_local_top_fails_on_what_it_does_not_know() {
    let headers = |members: &str| super::Headers {
        files: BTreeMap::from([
            ("src/common/globals.h", String::new()),
            (
                "include/v8-internal.h",
                "typedef uintptr_t Address;".to_owned(),
            ),
            (
                "src/execution/thread-local-top.h",
                format!(
                    "class ThreadLocalTop {{\n public:\n  static constexpr uint32_t kSizeInBytes = 24;\n  void Clear();\n{members}\n}};\n"
                ),
            ),
        ]),
        config: BTreeMap::new(),
    };
    let known = "  Address c_entry_fp_;\n  uint8_t flag_ = 0;\n  Address js_entry_sp_;";
    let (size, offsets) = headers(known).thread_local_top();
    assert_eq!(size, 24);
    assert_eq!(
        offsets,
        BTreeMap::from([
            ("c_entry_fp_".to_owned(), 0),
            ("flag_".to_owned(), 8),
            ("js_entry_sp_".to_owned(), 16),
        ])
    );

    for (what, members, says) in [
        (
            "an unknown statement",
            "  Address c_entry_fp_;\n  int (*table_)[2];\n  Address js_entry_sp_;",
            "an unknown statement",
        ),
        (
            "a member of a function's pointer type",
            "  Address c_entry_fp_;\n  void (*callback_)(int);\n  Address js_entry_sp_;",
            "an unknown statement",
        ),
        (
            "an unknown member type",
            "  Address c_entry_fp_;\n  Unknown flag_;\n  Address js_entry_sp_;",
            "no size of the member type",
        ),
        (
            "a member under a conditional",
            "  Address c_entry_fp_;\n#if V8_SOMETHING\n  uint8_t flag_;\n#endif\n  Address js_entry_sp_;",
            "flag_ is under a conditional",
        ),
        (
            "a size that is not kSizeInBytes",
            "  Address c_entry_fp_;\n  Address js_entry_sp_;",
            "not kSizeInBytes",
        ),
    ] {
        let headers = headers(members);
        let failure = std::panic::catch_unwind(|| headers.thread_local_top()).expect_err(what);
        let message = failure
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(message.contains(says), "{what}: {message}");
    }
}
