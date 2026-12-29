use proptest::prelude::*;

use super::ast::{BinaryOp, CastForm, NodeKind, Suffix, UnaryOp};
use super::lexer::{MAX_TEXT_BYTES, TokenKind, lex};
use super::parser::{MAX_DEPTH, MAX_NODES};
use super::*;
use crate::eval::error::ErrorKind;
use crate::eval::number::Float;

fn parse(text: &str) -> Expression {
    Expression::parse(text).unwrap_or_else(|error| panic!("`{text}`: {error}"))
}

fn tree(text: &str) -> Tree {
    parse(text)
        .tree()
        .unwrap_or_else(|| panic!("`{text}` has several readings"))
        .clone()
}

fn error(text: &str) -> ExpressionError {
    match Expression::parse(text) {
        Ok(expression) => panic!("`{text}` parsed as `{expression}`"),
        Err(error) => error,
    }
}

fn points_at(text: &str) -> (ErrorKind, &str) {
    let error = error(text);
    (error.kind, error.span.text(text))
}

fn normal(text: &str) -> String {
    parse(text).to_string()
}

fn single_token(text: &str) -> TokenKind {
    let tokens = lex(text).unwrap_or_else(|error| panic!("`{text}`: {error}"));
    assert_eq!(tokens.len(), 2, "`{text}` is one token: {tokens:?}");
    tokens[0].kind.clone()
}

#[test]
fn literals_read_as_written() {
    let int = |value, suffix| TokenKind::Integer { value, suffix };
    let typed = |width, signed| Some(Suffix::Int { width, signed });
    for (text, expected) in [
        ("0", int(0, None)),
        ("42", int(42, None)),
        ("1_000", int(1000, None)),
        ("0x2a", int(42, None)),
        ("0XFF", int(255, None)),
        ("0o17", int(15, None)),
        ("0b1010_1010", int(170, None)),
        ("255u8", int(255, typed(8, false))),
        ("1_i64", int(1, typed(64, true))),
        ("0xffu8", int(255, typed(8, false))),
        ("0xff_i7", int(255, typed(7, true))),
        ("0x1f32", int(0x1f32, None)),
        ("7u128", int(7, typed(128, false))),
        ("3usize", int(3, Some(Suffix::Size { signed: false }))),
        (
            "340282366920938463463374607431768211455",
            int(u128::MAX, None),
        ),
        ("1.5", TokenKind::Float(Float::from_f64(1.5))),
        ("1e3", TokenKind::Float(Float::from_f64(1000.0))),
        ("2.5e-3", TokenKind::Float(Float::from_f64(0.0025))),
        ("1_0.2_5", TokenKind::Float(Float::from_f64(10.25))),
        ("2.5f32", TokenKind::Float(Float::from_f32(2.5))),
        ("1f32", TokenKind::Float(Float::from_f32(1.0))),
        ("3f64", TokenKind::Float(Float::from_f64(3.0))),
        ("'a'", TokenKind::Char(97)),
        ("'\\n'", TokenKind::Char(10)),
        ("'\\''", TokenKind::Char(39)),
        ("'\\u{e9}'", TokenKind::Char(0xe9)),
        ("'é'", TokenKind::Char(0xe9)),
        ("\"a\\\"b\"", TokenKind::Text(b"a\"b".to_vec())),
        ("\"\\xff\\u{e9}\"", TokenKind::Text(vec![0xff, 0xc3, 0xa9])),
        ("\"\"", TokenKind::Text(Vec::new())),
        (
            "`my-pkg.global`",
            TokenKind::Quoted("my-pkg.global".to_owned()),
        ),
        ("$rax", TokenKind::Register("rax".to_owned())),
        ("_name9", TokenKind::Ident("_name9".to_owned())),
    ] {
        assert_eq!(single_token(text), expected, "`{text}`");
    }
}

#[test]
fn malformed_literals_point_at_themselves_and_suggest_fixes() {
    for (text, pointed) in [
        ("1 + 2q8", "2q8"),
        ("0x", "0x"),
        ("3.5e39f32", "3.5e39f32"),
        ("0b2", "0b2"),
        ("0x1p3", "0x1p3"),
        ("1u0", "1u0"),
        ("1u129", "1u129"),
        ("1u08", "1u08"),
        ("''", "''"),
        ("'\\xff'", "'\\xff"),
        ("\"open", "\"open"),
        ("\"\\q\"", "\"\\q"),
        ("\"\\u{d800}\"", "\"\\u"),
        ("``", "``"),
        ("`open", "`open"),
        ("$", "$"),
        ("a @ b", "@"),
        ("naïve", "ï"),
    ] {
        assert_eq!(points_at(text), (ErrorKind::Syntax, pointed), "`{text}`");
    }

    assert_eq!(
        error("017").hint.as_deref(),
        Some("write 0o17 for octal or 17 for decimal")
    );
    assert!(error("17UL").hint.unwrap().contains("17 as unsigned long"));
    assert!(error("naïve").hint.unwrap().contains("backticks"));
    assert_eq!(error("nullptr").hint.as_deref(), Some("write `null`"));
    assert_eq!(
        error("1 + a.b[2].len()").hint.as_deref(),
        Some("write `len(a.b[2])`")
    );
    assert_eq!(error("a.is_empty()").hint, None);
    assert_eq!(
        error("d['nut']").hint.as_deref(),
        Some("text goes in double quotes, as in `\"nut\"`")
    );
    assert_eq!(error("'ab").hint, None);
}

const LEVELS: &[&[&str]] = &[
    &["||"],
    &["&&"],
    &["==", "!=", "<", "<=", ">", ">="],
    &["|"],
    &["^"],
    &["&"],
    &["<<", ">>"],
    &["+", "-"],
    &["*", "/", "%"],
];

fn level(op: &str) -> usize {
    LEVELS
        .iter()
        .position(|level| level.contains(&op))
        .expect("a listed operator")
}

#[test]
fn every_pair_of_binary_operators_groups_by_the_table() {
    let operators: Vec<&str> = LEVELS
        .iter()
        .flat_map(|level| level.iter().copied())
        .collect();
    for &first in &operators {
        for &second in &operators {
            let text = format!("a {first} b {second} c");
            let (first_level, second_level) = (level(first), level(second));
            if first_level == second_level && LEVELS[first_level].contains(&"==") {
                assert_eq!(points_at(&text), (ErrorKind::Syntax, second), "`{text}`");
                continue;
            }

            let grouped = if first_level >= second_level {
                format!("((a {first} b) {second} c)")
            } else {
                format!("(a {first} (b {second} c))")
            };

            assert!(tree(&text).same_shape(&tree(&grouped)), "`{text}`");
            assert_eq!(normal(&grouped), text, "`{grouped}` needs no parentheses");
        }

        for prefix in ["-", "!", "~", "*", "&"] {
            let text = format!("{prefix}a {first} b");
            assert!(
                tree(&text).same_shape(&tree(&format!("({prefix}a) {first} b"))),
                "`{text}`"
            );
        }

        let text = format!("a {first} b as u8");
        assert!(
            tree(&text).same_shape(&tree(&format!("a {first} (b as u8)"))),
            "`{text}`"
        );
        let text = format!("a {first} b ? c : d");
        assert!(
            tree(&text).same_shape(&tree(&format!("(a {first} b) ? c : d"))),
            "`{text}`"
        );
        let text = format!("a = b {first} c");
        assert!(
            tree(&text).same_shape(&tree(&format!("a = (b {first} c)"))),
            "`{text}`"
        );
    }

    for (text, grouped) in [
        ("-a as u8", "(-a) as u8"),
        ("a as u8 as i16", "(a as u8) as i16"),
        ("*p.x", "*(p.x)"),
        ("-a[0]", "-(a[0])"),
        ("&a->b", "&(a->b)"),
        ("(int)a.b", "(int)(a.b)"),
        ("(int)a as u8", "((int)a) as u8"),
        ("a ? b : c ? d : e", "a ? b : (c ? d : e)"),
        ("a = b = c", "a = (b = c)"),
        ("a += b -= c", "a += (b -= c)"),
        ("x & 1 == 0", "(x & 1) == 0"),
        ("1 << 70 >> 68", "(1 << 70) >> 68"),
        ("a - b - c", "(a - b) - c"),
        ("a ? b : c = d", "(a ? b : c) = d"),
    ] {
        assert!(
            tree(text).same_shape(&tree(grouped)),
            "`{text}` is `{grouped}`"
        );
    }
}

#[test]
fn casts_are_read_from_their_spelling() {
    let cast = |text: &str| {
        let t = tree(text);
        let NodeKind::Cast { ty, form, .. } = t.kind(t.root()).clone() else {
            panic!("`{text}` is a cast");
        };

        (super::print::type_text(&ty), form)
    };

    for (text, ty, form) in [
        ("(int)x", "int", CastForm::Prefix),
        ("(T)x", "T", CastForm::Prefix),
        ("(T)(x)", "T", CastForm::Prefix),
        ("(T)!x", "T", CastForm::Prefix),
        ("(T)1", "T", CastForm::Prefix),
        ("(const T)-1", "T", CastForm::Prefix),
        ("(struct S*)&x", "struct S*", CastForm::Prefix),
        ("(T**)p", "T**", CastForm::Prefix),
        ("(int)-1", "int", CastForm::Prefix),
        ("(ns::T)x", "ns::T", CastForm::Prefix),
        ("(main.point)x", "main.point", CastForm::Prefix),
        ("(`Option<i32>`)x", "`Option<i32>`", CastForm::Prefix),
        ("x as u8", "u8", CastForm::As),
        ("x as *T", "T*", CastForm::As),
        (
            "x as long unsigned long",
            "unsigned long long",
            CastForm::As,
        ),
        ("x as struct S", "struct S", CastForm::As),
    ] {
        assert_eq!(cast(text), (ty.to_owned(), form), "`{text}`");
    }

    let product = tree("x as T * 2");
    assert!(matches!(
        product.kind(product.root()),
        NodeKind::Binary {
            op: BinaryOp::Mul,
            ..
        }
    ));
    let member = tree("(*p).x");
    let NodeKind::Member { base, .. } = member.kind(member.root()) else {
        panic!("a member");
    };

    assert!(matches!(
        member.kind(*base),
        NodeKind::Unary {
            op: UnaryOp::Deref,
            ..
        }
    ));

    for text in [
        "(n) + 1",
        "(n)[0]",
        "(p).x",
        "(p)->x",
        "(n) == 1",
        "(n)",
        "(n) as u8",
    ] {
        assert!(!parse(text).has_ambiguities(), "`{text}`");
        assert!(
            !matches!(
                tree(text).kind(tree(text).root()),
                NodeKind::Cast {
                    form: CastForm::Prefix,
                    ..
                }
            ),
            "`{text}`"
        );
    }

    assert_eq!(points_at("(int) + 1"), (ErrorKind::Syntax, "+"));
}

fn resolve_mask(expression: &Expression, mask: usize) -> Tree {
    let mut index = 0_usize;
    expression
        .resolve(|_, _| {
            let is_cast = (mask >> index) & 1 != 0;
            index += 1;
            Ok(is_cast)
        })
        .expect("resolution succeeds")
        .into_owned()
}

#[test]
fn a_parenthesized_name_before_an_operator_has_both_readings() {
    for (text, as_value, as_type) in [
        ("(n) - 1", "n - 1", "(n)(-1)"),
        ("(n) - a * b", "n - a * b", "((n)(-a)) * b"),
        ("(n) * p + 1", "n * p + 1", "(n)(*p) + 1"),
        ("(n) & x", "n & x", "(n)(&x)"),
        ("x * (n) - 1", "x * n - 1", "x * (n)(-1)"),
        (
            "2 * ((n) - a * b)",
            "2 * (n - a * b)",
            "2 * (((n)(-a)) * b)",
        ),
        ("(int)(n) - 1", "((int)n) - 1", "(int)(n)(-1)"),
        ("(n) - a as int", "n - (a as int)", "((n)(-a)) as int"),
        ("((n) - 1).x", "(n - 1).x", "((n)(-1)).x"),
        ("(a.b) - 1", "a.b - 1", "(a.b)(-1)"),
        ("(::g) - 1", "::g - 1", "(::g)(-1)"),
        ("-(n) - 1", "-n - 1", "-(n)(-1)"),
    ] {
        let expression = parse(text);
        assert!(expression.has_ambiguities(), "`{text}`");
        let value = resolve_mask(&expression, 0);
        let cast = resolve_mask(&expression, 1);
        value.check_spans(text).expect("value spans valid");
        cast.check_spans(text).expect("cast spans valid");
        assert!(value.same_shape(&tree(as_value)), "`{text}` as a value");
        assert!(cast.same_shape(&tree(as_type)), "`{text}` as a type");
        assert_eq!(
            expression.to_string(),
            text,
            "the normal form keeps the parentheses"
        );
    }

    let expression = parse("(a) - (b) - c");
    assert!(expression.has_ambiguities());
    let mut names = Vec::new();
    let _ = expression
        .resolve(|_, span| {
            names.push(span.text("(a) - (b) - c").to_owned());
            Ok(false)
        })
        .expect("resolution succeeds");
    assert_eq!(names, ["(a)", "(b)"]);
    assert!(resolve_mask(&expression, 0b11).same_shape(&tree("(a)(-(b)(-c))")));
    assert!(resolve_mask(&expression, 0b01).same_shape(&tree("(a)(-b) - c")));
    assert!(resolve_mask(&expression, 0b10).same_shape(&tree("a - (b)(-c)")));
    assert!(resolve_mask(&expression, 0b00).same_shape(&tree("(a - b) - c")));

    for text in [
        "(int) - 1",
        "(n.0) - 1",
        "sizeof(n) - 1",
        "len(n) - 1",
        "(1) - 1",
        "(true) - 1",
    ] {
        assert!(!parse(text).has_ambiguities(), "`{text}`");
    }

    assert_eq!(points_at("(a)-(b)-(c)-(d)-(e)-f"), (ErrorKind::Limit, "("));
    assert_eq!(error("(a)-(b)-(c)-(d)-(e)-f").span.start, 16);

    // Parenthesized prefix cast wrapping an ambiguous prefix must preserve
    // balanced spans in both readings.
    let nested = "((unsigned long)(a.b) & b.c)";
    check_invariants(nested).expect("nested parenthesized cast invariants");
}

#[test]
fn only_views_call_built_in_functions() {
    let view = |text: &str| {
        Expression::parse_view(text).unwrap_or_else(|error| panic!("`{text}`: {error}"))
    };

    let expression = view("inner(inner(buf) . ptr) as *T");
    assert_eq!(expression.to_string(), "inner(inner(buf).ptr) as *T");
    assert_eq!(
        Expression::parse_view(&expression.to_string())
            .expect("the normal form parses")
            .to_string(),
        expression.to_string()
    );

    let expression = view("inner(x) - 1");
    assert!(!expression.has_ambiguities());
    let tree = expression.tree().expect("one reading");
    assert!(matches!(
        tree.kind(tree.root()),
        NodeKind::Binary {
            op: BinaryOp::Sub,
            ..
        }
    ));
    assert_eq!(view("inner.inner").to_string(), "inner.inner");
    assert_eq!(points_at("inner(x)"), (ErrorKind::Syntax, "inner("));
    assert_eq!(normal("inner + 1"), "inner + 1");
    let unclosed = Expression::parse_view("inner(x").expect_err("unclosed");
    assert_eq!(unclosed.kind, ErrorKind::Syntax);
}

#[test]
fn tuples_are_read_in_parentheses_and_in_brackets() {
    let items = |text: &str| {
        let t = tree(text);
        let NodeKind::Tuple(items) = t.kind(t.root()).clone() else {
            panic!("`{text}` is a tuple");
        };

        items
            .iter()
            .map(|item| t.span(*item).text(text).to_owned())
            .collect::<Vec<_>>()
    };

    assert_eq!(items("(1, 2)"), ["1", "2"]);
    assert_eq!(items("(a,)"), ["a"]);
    assert!(items("()").is_empty());
    assert_eq!(
        items("((1, 2), x + 1, \"s\")"),
        ["(1, 2)", "x + 1", "\"s\""]
    );
    assert_eq!(items("(1, 2,)"), ["1", "2"]);

    for (text, index) in [
        ("d[1, 2]", "1, 2"),
        ("d[1,]", "1,"),
        ("d[(1, 2)]", "(1, 2)"),
        ("d[a, (b, c)]", "a, (b, c)"),
    ] {
        let t = tree(text);
        let NodeKind::Index { index: key, .. } = t.kind(t.root()) else {
            panic!("`{text}` is an index");
        };

        assert!(
            matches!(t.kind(*key), NodeKind::Tuple(_)),
            "`{text}` indexes by a tuple"
        );
        assert_eq!(t.span(*key).text(text), index, "`{text}`");
    }

    assert!(parse("d[1, 2]").same_shape(&parse("d[(1, 2)]")));
    assert!(!parse("d[(1)]").same_shape(&parse("d[(1,)]")));
    assert!(!parse("(1, 2)").same_shape(&parse("(1, 2, 3)")));

    assert!(matches!(
        tree("(a)").kind(tree("(a)").root()),
        NodeKind::Name(_)
    ));
    for text in ["(int)x", "(py)x", "(T*)p", "(n) - 1"] {
        let expression = parse(text);
        let reading = resolve_mask(&expression, usize::from(expression.has_ambiguities()));
        assert!(
            !matches!(reading.kind(reading.root()), NodeKind::Tuple(_)),
            "`{text}`"
        );
    }

    for (text, expected) in [
        ("( 1 ,2 )", "(1, 2)"),
        ("(a ,)", "(a,)"),
        ("( )", "()"),
        ("d [ 1 , 2 ]", "d[(1, 2)]"),
        ("d[1,]", "d[(1,)]"),
        ("d[((1, 2))]", "d[(1, 2)]"),
        ("((1, 2), 3)", "((1, 2), 3)"),
        ("(a = 1, b)", "(a = 1, b)"),
        ("(c ? 1 : 2, 3)", "(c ? 1 : 2, 3)"),
    ] {
        assert_eq!(normal(text), expected, "`{text}`");
        assert!(
            parse(expected).same_shape(&parse(text)),
            "`{expected}` reads as `{text}`"
        );
    }

    for (text, pointed) in [
        ("d[1, 2:3]", ":"),
        ("d[1, 2..3]", ".."),
        ("d[:1, 2]", ","),
        ("(1, 2", ""),
        ("(1 2)", "2"),
        ("(,)", ","),
        ("d[,]", ","),
        ("(1,,)", ","),
        ("f(1, 2)", "f("),
    ] {
        assert_eq!(points_at(text), (ErrorKind::Syntax, pointed), "`{text}`");
    }

    for text in ["(1, 2)", "m[1, 2]", "()", "(a,)"] {
        let error = Expression::parse_view(text).expect_err(text);
        assert_eq!(error.kind, ErrorKind::Syntax, "`{text}`");
        assert!(
            error.message.contains("tuple"),
            "`{text}`: {}",
            error.message
        );
    }
}

#[test]
fn syntax_errors_point_at_the_offending_text() {
    for (text, kind, pointed) in [
        ("a == b != c", ErrorKind::Syntax, "!="),
        ("ns::f(x)", ErrorKind::Syntax, "ns::f("),
        ("a + b.c(x)", ErrorKind::Syntax, "b.c("),
        ("", ErrorKind::Syntax, ""),
        (")", ErrorKind::Syntax, ")"),
        ("a b", ErrorKind::Syntax, "b"),
        ("a ? b", ErrorKind::Syntax, ""),
        ("a[1", ErrorKind::Syntax, ""),
        ("(a", ErrorKind::Syntax, ""),
        ("a.", ErrorKind::Syntax, ""),
        ("a->1x", ErrorKind::Syntax, "x"),
        ("x as", ErrorKind::Syntax, ""),
        ("x as 1", ErrorKind::Syntax, "1"),
        ("as", ErrorKind::Syntax, "as"),
        ("a::", ErrorKind::Syntax, ""),
        ("&&x", ErrorKind::Syntax, "&&"),
        ("sizeof x", ErrorKind::Syntax, "x"),
    ] {
        assert_eq!(points_at(text), (kind, pointed), "`{text}`");
    }
}

#[test]
fn limits_bound_text_depth_and_size() {
    let long = "a".repeat(MAX_TEXT_BYTES + 1);
    assert_eq!(error(&long).kind, ErrorKind::Limit);
    let at_limit = format!(
        "{}a{}",
        "(".repeat(MAX_DEPTH / 2 - 1),
        ")".repeat(MAX_DEPTH / 2 - 1)
    );
    parse(&at_limit);
    let deep = format!("{}a{}", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
    assert_eq!(error(&deep).kind, ErrorKind::Limit);
    let negations = format!("{}a", "-".repeat(MAX_DEPTH + 1));
    assert_eq!(error(&negations).kind, ErrorKind::Limit);
    let wide = vec!["a"; MAX_NODES / 2 + 1].join(" + ");
    assert_eq!(error(&wide).kind, ErrorKind::Limit);
}

#[test]
fn normal_form_spaces_operators_and_keeps_needed_parentheses() {
    for (text, expected) in [
        ("a+b*c", "a + b * c"),
        ("(a+b)*c", "(a + b) * c"),
        ("((a))", "a"),
        ("- ( - x)", "--x"),
        ("&(&x)", "& &x"),
        ("(n)  -  1", "(n)  -  1"),
        ("( T )( - 1 )", "(T)(-1)"),
        ("(int)-1", "(int)-1"),
        ("(a).b", "a.b"),
        ("a.b", "a.b"),
        ("(a.b).c", "a.b.c"),
        ("one.c::duplicate + 1", "one.c::duplicate + 1"),
        ("t.0.1", "t.0.1"),
        ("0x1.5", "(1).5"),
        ("1u8.5", "1u8.5"),
        ("p -> x", "p->x"),
        ("x as * T", "x as *T"),
        ("( T * ) p", "(T*)p"),
        ("a [ 1 .. 4 ]", "a[1..4]"),
        ("`a b` + `c`", "`a b` + c"),
        ("`as`", "`as`"),
        ("r#type.r#as", "type.`as`"),
        ("o.null.true->as", "o.`null`.`true`->`as`"),
        ("`int` + 1", "`int` + 1"),
        ("'\\u{1}' + '\\''", "'\\u{1}' + '\\''"),
        ("\"a\\x00\\xff\\\"\"", "\"a\\0\\xff\\\"\""),
        (
            "1.0 + 2.5f32 + 1e300 + 0x10_u8",
            "1.0 + 2.5f32 + 1e300 + 16u8",
        ),
        ("3isize", "3isize"),
        ("(a ? b : c) ? d : e", "(a ? b : c) ? d : e"),
        ("a ? (b = 1) : c", "a ? (b = 1) : c"),
        ("(a = b) + 1", "(a = b) + 1"),
        ("-(a as u8)", "-(a as u8)"),
        ("(-a) as u8", "-a as u8"),
        ("sizeof ( T )", "sizeof(T)"),
        ("sizeof(unsigned int)", "sizeof(unsigned int)"),
        ("sizeof(T mut)", "sizeof(const T)"),
        ("len( a )", "len(a)"),
        ("len + 1", "len + 1"),
        ("$pc", "$pc"),
        ("::g", "::g"),
        ("true && null == p", "true && null == p"),
        ("(a < b) == c", "(a < b) == c"),
    ] {
        assert_eq!(normal(text), expected, "`{text}`");
        assert!(
            parse(expected).same_shape(&parse(text)),
            "`{expected}` reads as `{text}`"
        );
    }
}

fn gap() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["", "", " ", " ", "  ", "\t", "\n "])
}

fn gap_before(operand: &str) -> impl Strategy<Value = &'static str> + use<> {
    let joins = operand.starts_with(['-', '!', '~', '*', '&']);
    gap().prop_map(move |gap| if joins && gap.is_empty() { " " } else { gap })
}

fn assigns(text: &str) -> bool {
    text.replace("==", "").contains('=')
}

fn operand_of(op: &str, text: String) -> String {
    let compares = text.contains("==") || text.replace("<<", "").contains('<');
    let looser = matches!(op, "&&" | "||" | "=" | "+=");
    if compares && !looser {
        format!("({text})")
    } else {
        text
    }
}

fn expression_text() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("a".to_owned()),
        Just("b.c".to_owned()),
        Just("ns::d".to_owned()),
        Just("`q x`".to_owned()),
        Just("$rax".to_owned()),
        Just("null".to_owned()),
        Just("true".to_owned()),
        Just("'z'".to_owned()),
        Just("\"s\\n\"".to_owned()),
        Just("1.5".to_owned()),
        Just("2.5f32".to_owned()),
        (0..300_u32).prop_map(|value| value.to_string()),
        (0..300_u32).prop_map(|value| format!("{value}u8")),
        Just("0xff".to_owned()),
        Just("(T)".to_owned()),
    ];
    leaf.prop_recursive(6, 48, 3, |inner| {
        let binary = prop_oneof![
            Just("+"),
            Just("-"),
            Just("*"),
            Just("/"),
            Just("%"),
            Just("<<"),
            Just(">>"),
            Just("&"),
            Just("|"),
            Just("^"),
            Just("&&"),
            Just("||"),
            Just("=="),
            Just("<"),
            Just("="),
            Just("+="),
        ];
        let prefix = prop_oneof![Just("-"), Just("!"), Just("~"), Just("*"), Just("&")];
        let types = prop_oneof![
            Just("int"),
            Just("T"),
            Just("unsigned long"),
            Just("T*"),
            Just("struct S"),
        ];
        prop_oneof![
            (inner.clone(), gap(), binary, inner.clone()).prop_flat_map(
                |(left, before, op, right)| {
                    let (left, right) = (operand_of(op, left), operand_of(op, right));
                    gap_before(&right)
                        .prop_map(move |after| format!("{left}{before}{op}{after}{right}"))
                }
            ),
            (prefix, inner.clone()).prop_flat_map(|(op, operand)| {
                gap_before(&operand).prop_map(move |gap| format!("{op}{gap}{operand}"))
            }),
            (gap(), inner.clone(), gap())
                .prop_map(|(before, operand, after)| format!("({before}{operand}{after})")),
            inner.clone().prop_map(|operand| format!("({operand}).f")),
            inner
                .clone()
                .prop_map(|operand| format!("({operand})->g.0")),
            (inner.clone(), inner.clone()).prop_map(|(base, index)| format!("({base})[{index}]")),
            (inner.clone(), inner.clone())
                .prop_map(|(base, index)| format!("({base})[{index}, 1]")),
            (inner.clone(), gap(), inner.clone()).prop_map(|(a, gap, b)| format!("({a},{gap}{b})")),
            inner.clone().prop_map(|item| format!("({item},)")),
            (inner.clone(), inner.clone(), inner.clone(), gap(), gap()).prop_map(
                |(a, b, c, before, after)| {
                    let b = if assigns(&b) { format!("({b})") } else { b };
                    format!("{a}{before}?{after}{b} : {c}")
                }
            ),
            (types.clone(), inner.clone()).prop_map(|(ty, operand)| format!("({ty}){operand}")),
            (inner.clone(), types)
                .prop_map(|(operand, ty)| format!("({operand}) as {}", ty.trim_end_matches('*'))),
            (
                prop_oneof![Just("n"), Just("ns::T"), Just("a.b")],
                prop_oneof![Just("-"), Just("*"), Just("&")],
                inner.clone()
            )
                .prop_map(|(name, op, rest)| format!("({name}) {op} {rest}")),
            inner
                .clone()
                .prop_map(|operand| format!("sizeof({operand})")),
            inner.clone().prop_map(|operand| format!("len({operand})")),
            inner.clone().prop_map(|operand| format!("cap({operand})")),
            (
                inner.clone(),
                proptest::option::of(inner.clone()),
                proptest::option::of(inner)
            )
                .prop_map(|(base, start, end)| format!(
                    "({base})[{}:{}]",
                    start.unwrap_or_default(),
                    end.unwrap_or_default()
                )),
        ]
    })
}

#[test]
fn printed_casts_and_nested_assignments_read_back_the_same() {
    for text in [
        "(n) - ((a) as int) as int",
        "sizeof(a ? (a = a) : a)",
        "sizeof((len(a)).f)",
        "sizeof((cap(a)).f)",
    ] {
        parse(text);
        check_invariants(text).unwrap_or_else(|error| panic!("{text}: {error}"));
    }
}

#[test]
fn comparisons_joined_by_a_tighter_operator_chain() {
    let error = Expression::parse("(8)->g.0 <1.5 &ns::d==  $rax")
        .expect_err("comparisons joined by `&` chain");
    assert!(
        error.to_string().contains("comparisons do not chain"),
        "{error}"
    );

    let text = "((8)->g.0 <1.5) & (ns::d==  $rax)";
    parse(text);
    check_invariants(text).unwrap_or_else(|error| panic!("{text}: {error}"));
}

proptest! {
    #[test]
    fn the_normal_form_reads_back_the_same(text in expression_text()) {
        if let Err(error) = Expression::parse(&text) {
            prop_assert!(false, "`{}`: {}", text, error);
        }

        check_invariants(&text).map_err(TestCaseError::fail)?;
    }
}

#[test]
fn children_are_named_by_expressions_that_parse_back() {
    let assert_valid = |expr: &Expression| {
        expr.parsed
            .tree
            .check_spans(expr.text())
            .unwrap_or_else(|error| panic!("`{}`: {error}", expr.text()));
        let reparsed = Expression::parse(expr.text())
            .unwrap_or_else(|error| panic!("reparse `{}`: {error}", expr.text()));
        assert!(
            reparsed.same_shape(expr),
            "direct AST `{}` differs from reparsed",
            expr.text()
        );
    };

    let pair = Expression::name("pair").expect("a name");
    assert_valid(&pair);
    let first = pair.member("first").expect("a member");
    assert_valid(&first);
    assert_eq!(first.to_string(), "pair.first");
    let dotted = pair.member("a.b").expect("a member");
    assert_valid(&dotted);
    assert_eq!(dotted.to_string(), "pair.`a.b`");
    let target = Expression::name("p")
        .and_then(|name| name.dereferenced())
        .expect("a pointee");
    assert_valid(&target);
    assert_eq!(target.to_string(), "*p");
    let target_x = target.member("x").expect("a member");
    assert_valid(&target_x);
    assert_eq!(target_x.to_string(), "(*p).x");
    let indexed = pair.indexed(&[-2, 3]).expect("an element");
    assert_valid(&indexed);
    assert_eq!(indexed.to_string(), "pair[-2][3]");
    let range = pair.range(1, 4).expect("a range");
    assert_eq!(range.to_string(), "pair[1..4]");
    assert!(range.member("x").is_none());
    assert!(range.indexed(&[0]).is_none());
    assert!(range.dereferenced().is_none());
    let spaced = Expression::name("has space").expect("a name");
    assert_valid(&spaced);
    assert_eq!(spaced.to_string(), "`has space`");
    let global = Expression::outermost("counter").expect("outermost");
    assert_valid(&global);
    assert_eq!(global.to_string(), "::counter");
    let sum = Expression::parse("a + b").expect("a sum");
    let sum_c = sum.member("c").expect("a member");
    assert_valid(&sum_c);
    assert_eq!(sum_c.to_string(), "(a + b).c");
    assert!(Expression::name("").is_none());
    assert!(Expression::name("a`b").is_none());
    assert!(pair.member("").is_none());
    assert!(pair.member("a`b").is_none());
}

#[test]
fn backticked_names_in_type_instance_roundtrip() {
    for text in [
        "(`\0\0\0\0 `().S)a  ",
        "(`x`().S)a",
        "(T(`x`).S)a",
        "(Pair(u32, []const u8).S)a",
    ] {
        if let Ok(expr) = Expression::parse(text) {
            let rendered = expr.to_string();
            let reparsed = Expression::parse(&rendered)
                .unwrap_or_else(|e| panic!("formatted `{rendered}` from `{text:?}` failed: {e}"));
            assert_eq!(reparsed.to_string(), rendered, "{text:?}");
        }
    }
}
