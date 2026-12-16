use super::{Kind, Language, lex};

fn shown(text: &str, language: Language) -> Vec<Vec<(String, Kind)>> {
    lex(text, language)
        .into_iter()
        .zip(text.split('\n'))
        .map(|(spans, line)| {
            spans
                .into_iter()
                .map(|(range, kind)| (line[range].to_owned(), kind))
                .collect()
        })
        .collect()
}

fn of(spans: &[(&str, Kind)]) -> Vec<(String, Kind)> {
    spans
        .iter()
        .map(|(text, kind)| ((*text).to_owned(), *kind))
        .collect()
}

#[test]
fn comments_and_strings_that_span_lines_are_known_on_every_line() {
    use Kind::{Comment, Keyword, Number, String};
    let c = "#include <stdio.h>\n/* one\n   two */ int x = 0x1f; // done\nchar *s = \"a\\\"b\";";
    assert_eq!(
        shown(c, Language::C),
        [
            of(&[("#include", Keyword)]),
            of(&[("/* one", Comment)]),
            of(&[
                ("   two */", Comment),
                ("int", Keyword),
                ("0x1f", Number),
                ("// done", Comment),
            ]),
            of(&[("char", Keyword), ("\"a\\\"b\"", String)]),
        ]
    );

    let rust = "/* a /* b */ c */ fn f<'a>(x: &'a u8) -> char {\n    let s = \"one\ntwo\";\n    let r = r#\"x\"y\"#; for i in 0..5 {} 'q'\n}";
    assert_eq!(
        shown(rust, Language::Rust),
        [
            of(&[("/* a /* b */ c */", Comment), ("fn", Keyword)]),
            of(&[("let", Keyword), ("\"one", String)]),
            of(&[("two\"", String)]),
            of(&[
                ("let", Keyword),
                ("r#\"x\"y\"#", String),
                ("for", Keyword),
                ("in", Keyword),
                ("0", Number),
                ("5", Number),
                ("'q'", String),
            ]),
            of(&[]),
        ]
    );

    let go = "s := `one\ntwo` + \"x\"";
    assert_eq!(
        shown(go, Language::Go),
        [
            of(&[("`one", String)]),
            of(&[("two`", String), ("\"x\"", String)])
        ]
    );
    let cpp = "auto s = R\"x(one\n)\" still)x\";";
    assert_eq!(
        shown(cpp, Language::Cpp),
        [
            of(&[("auto", Keyword), ("R\"x(one", String)]),
            of(&[(")\" still)x\"", String)]),
        ]
    );
    let zig = "const s =\n    \\\\one \"two\n;";
    assert_eq!(
        shown(zig, Language::Zig),
        [
            of(&[("const", Keyword)]),
            of(&[("\\\\one \"two", String)]),
            of(&[]),
        ]
    );
    let unterminated = "char *s = \"open\nint x;";
    assert_eq!(
        shown(unterminated, Language::C),
        [
            of(&[("char", Keyword), ("\"open", String)]),
            of(&[("int", Keyword)]),
        ]
    );
}

#[test]
fn python_soft_keywords_are_keywords_only_where_they_begin_statements() {
    use Kind::{Comment, Keyword, Number};

    let python = "match command:
case [x, *rest]:
    type Point = tuple[int, int]
match = re.match(pattern, text)
kind = type(value)
self.type = 1
case(1)
type
match (x):
match x:  # a comment: here
match = 1  # here:
type Pair[T] = tuple[T, T]
type == 1";
    assert_eq!(
        shown(python, Language::Python),
        [
            of(&[("match", Keyword)]),
            of(&[("case", Keyword)]),
            of(&[("type", Keyword)]),
            of(&[]),
            of(&[]),
            of(&[("1", Number)]),
            of(&[("1", Number)]),
            of(&[]),
            of(&[("match", Keyword)]),
            of(&[("match", Keyword), ("# a comment: here", Comment)]),
            of(&[("1", Number), ("# here:", Comment)]),
            of(&[("type", Keyword)]),
            of(&[("1", Number)]),
        ]
    );
}

#[test]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "the texts are Python's f-strings"
)]
fn python_f_strings_hold_strings_in_their_fields() {
    use Kind::{Number, String};

    let python = r#"a = f"{d["key"]}" + 1
b = f'{x!r:>{width}} {{y}}' + 2
c = rf"{d['a'] + "}"}\d" + 3
d = f"""{d["""
x"""]}""" + 4
e = "{d["k"]}" + 5
g = f"{x:'>10}" + f'{x:{"w"}}' + 6
h = f"{
  x
}" + 7"#;
    assert_eq!(
        shown(python, Language::Python),
        [
            of(&[(r#"f"{d["key"]}""#, String), ("1", Number)]),
            of(&[("f'{x!r:>{width}} {{y}}'", String), ("2", Number)]),
            of(&[(r#"rf"{d['a'] + "}"}\d""#, String), ("3", Number)]),
            of(&[(r#"f"""{d[""""#, String)]),
            of(&[(r#"x"""]}""""#, String), ("4", Number)]),
            of(&[(r#""{d[""#, String), (r#""]}""#, String), ("5", Number)]),
            of(&[
                (r#"f"{x:'>10}""#, String),
                (r#"f'{x:{"w"}}'"#, String),
                ("6", Number)
            ]),
            of(&[(r#"f"{"#, String)]),
            of(&[("  x", String)]),
            of(&[(r#"}""#, String), ("7", Number)]),
        ]
    );
}

#[test]
fn python_strings_span_lines_and_take_their_prefixes() {
    use Kind::{Comment, Keyword, Number, String};

    let python = r#"def f(): return 'it' # note
t = rb'\d' + f"{x}" + "a#b"
n = 0x1f + 1.5e-3j
s = """one
it's "two"
three""" + '''a
b''' if x else 0
@cache"#;
    assert_eq!(
        shown(python, Language::Python),
        [
            of(&[
                ("def", Keyword),
                ("return", Keyword),
                ("'it'", String),
                ("# note", Comment),
            ]),
            of(&[
                ("rb'\\d'", String),
                ("f\"{x}\"", String),
                ("\"a#b\"", String)
            ]),
            of(&[("0x1f", Number), ("1.5e-3j", Number)]),
            of(&[("\"\"\"one", String)]),
            of(&[("it's \"two\"", String)]),
            of(&[("three\"\"\"", String), ("'''a", String)]),
            of(&[
                ("b'''", String),
                ("if", Keyword),
                ("else", Keyword),
                ("0", Number),
            ]),
            of(&[]),
        ]
    );

    let unterminated = "x = 'open\ny = 1";
    assert_eq!(
        shown(unterminated, Language::Python),
        [of(&[("'open", String)]), of(&[("1", Number)])]
    );
}

#[test]
fn each_language_has_its_own_comments_strings_and_case() {
    use Kind::{Comment, Keyword, Number, String};

    let odin = "/* a /* b */ c */ x := `r\ns` // done";
    assert_eq!(
        shown(odin, Language::Odin),
        [
            of(&[("/* a /* b */ c */", Comment), ("`r", String)]),
            of(&[("s`", String), ("// done", Comment)]),
        ]
    );

    let fortran = "INTEGER :: n = 3 ! three\nprint *, 'it''s'";
    assert_eq!(
        shown(fortran, Language::Fortran),
        [
            of(&[("INTEGER", Keyword), ("3", Number), ("! three", Comment)]),
            of(&[("print", Keyword), ("'it''s'", String)]),
        ]
    );

    let d = "/+ a /+ b +/ c +/ auto s = \"one\ntwo\";";
    assert_eq!(
        shown(d, Language::D),
        [
            of(&[
                ("/+ a /+ b +/ c +/", Comment),
                ("auto", Keyword),
                ("\"one", String)
            ]),
            of(&[("two\"", String)]),
        ]
    );

    let nim = "#[ a #[ b ]# ]# let s = \"\"\"one\n\"two\"\"\"\" # done";
    assert_eq!(
        shown(nim, Language::Nim),
        [
            of(&[
                ("#[ a #[ b ]# ]#", Comment),
                ("let", Keyword),
                ("\"\"\"one", String)
            ]),
            of(&[("\"two\"\"\"\"", String), ("# done", Comment)]),
        ]
    );

    let ada =
        "Last : Integer := Items'Last; -- end\nC : Character := 'q'; S : String := \"a\"\"b\";";
    assert_eq!(
        shown(ada, Language::Ada),
        [
            of(&[("-- end", Comment)]),
            of(&[("'q'", String), ("\"a\"\"b\"", String)]),
        ]
    );
}
