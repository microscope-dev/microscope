use proptest::prelude::*;

use super::*;

#[derive(Debug, Clone)]
struct Integer {
    value: IntegerValue,
    hex: bool,
    upper: bool,
    group: Option<usize>,
    suffix: &'static str,
}

impl Integer {
    fn render(&self) -> String {
        let (negative, magnitude) = match self.value {
            IntegerValue::Unsigned(value) => (false, value),
            IntegerValue::Signed(value) => (value < 0, value.unsigned_abs()),
        };
        let digits = match (self.hex, self.upper) {
            (false, _) => magnitude.to_string(),
            (true, false) => format!("{magnitude:x}"),
            (true, true) => format!("{magnitude:X}"),
        };

        let digits = self.group.map_or_else(
            || digits.clone(),
            |group| {
                let characters = digits.chars().collect::<Vec<_>>();
                characters
                    .rchunks(group)
                    .rev()
                    .map(String::from_iter)
                    .collect::<Vec<_>>()
                    .join("_")
            },
        );

        let prefix = match (self.hex, self.upper) {
            (false, _) => "",
            (true, false) => "0x",
            (true, true) => "0X",
        };
        let sign = if negative { "-" } else { "" };
        format!("{sign}{prefix}{digits}{}", self.suffix)
    }
}

fn integer() -> impl Strategy<Value = Integer> {
    (
        prop_oneof![
            crate::test_strategies::u128_edges().prop_map(IntegerValue::Unsigned),
            crate::test_strategies::i128_edges()
                .prop_map(|value| IntegerValue::Signed(value.min(-1))),
        ],
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(1_usize..4),
        prop::sample::select(vec![
            "", "u", "U", "ul", "LL", "uLL", "i8", "i32", "u64", "i128", "usize",
        ]),
    )
        .prop_map(|(value, hex, upper, group, suffix)| Integer {
            value,
            hex,
            upper,
            group,
            suffix,
        })
}

#[derive(Debug, Clone)]
struct Name {
    path: Vec<String>,
    base: String,
    arguments: Option<Vec<Argument>>,
}

#[derive(Debug, Clone)]
enum Argument {
    Type(Name),
    Integer(Integer),
}

const SEPARATORS: [&str; 4] = [",", ", ", " ,", " ,  "];

impl Name {
    fn render(&self, syntax: NameSyntax, separator: &str) -> String {
        let arguments = |arguments: &[Argument], parameters: bool| {
            arguments
                .iter()
                .zip(0..)
                .map(|(argument, index)| {
                    let (text, marks) = match argument {
                        Argument::Type(name) => (name.render(syntax, separator), "$"),
                        Argument::Integer(integer) => (integer.render(), "$$"),
                    };
                    if parameters {
                        format!("P{index}:{marks}{text}")
                    } else {
                        text
                    }
                })
                .collect::<Vec<_>>()
                .join(separator)
        };

        let (scope, open, close, parameters) = match syntax {
            NameSyntax::Angle => ("::", "<", ">", false),
            NameSyntax::Go => (".", "[", "]", false),
            NameSyntax::Zig => (".", "(", ")", false),
            NameSyntax::Odin => ("::", "(", ")", true),
            NameSyntax::D => ("", "!(", ")", false),
        };

        let path = if syntax == NameSyntax::Go {
            self.path.join("/")
        } else {
            self.path.join(scope)
        };
        let mut text = if path.is_empty() {
            self.base.clone()
        } else {
            format!("{path}{scope}{}", self.base)
        };
        if let Some(list) = &self.arguments {
            text = format!("{text}{open}{}{close}", arguments(list, parameters));
        }
        text
    }

    fn check(&self, text: &str, syntax: NameSyntax) -> Result<(), TestCaseError> {
        let parsed = TypeName::parse(text, syntax);
        let path = if syntax == NameSyntax::Go && !self.path.is_empty() {
            vec![self.path.join("/")]
        } else {
            self.path.clone()
        };
        prop_assert_eq!(&parsed.path, &path, "{:?} in {:?}", text, syntax);
        prop_assert_eq!(parsed.base, &self.base, "{:?} in {:?}", text, syntax);

        let Some(arguments) = &self.arguments else {
            prop_assert_eq!(&parsed.arguments, &None, "{:?} in {:?}", text, syntax);
            return Ok(());
        };

        let texts = parsed.arguments.unwrap_or_default();
        prop_assert_eq!(texts.len(), arguments.len(), "{:?} in {:?}", text, syntax);
        for (argument, text) in arguments.iter().zip(texts) {
            match argument {
                Argument::Type(name) => name.check(text, syntax)?,
                Argument::Integer(integer) => {
                    prop_assert_eq!(parse_integer(text), Some(integer.value), "{:?}", text);
                }
            }
        }
        Ok(())
    }
}

fn identifier() -> impl Strategy<Value = String> {
    "[A-Za-z_][A-Za-z0-9_]{0,4}".prop_filter("a word some syntax reserves", |word| {
        !["map", "chan", "func", "struct", "interface"].contains(&word.as_str())
            && !word.starts_with("proc")
            && !["true", "false"].contains(&word.as_str())
    })
}

fn name(syntax: NameSyntax) -> impl Strategy<Value = Name> {
    let path = if syntax == NameSyntax::D { 0..1 } else { 0..3 };
    let leaf = (
        proptest::collection::vec(identifier(), path.clone()),
        identifier(),
    )
        .prop_map(|(path, base)| Name {
            path,
            base,
            arguments: None,
        });
    leaf.prop_recursive(3, 12, 3, move |inner| {
        (
            proptest::collection::vec(identifier(), path.clone()),
            identifier(),
            proptest::collection::vec(
                prop_oneof![
                    inner.prop_map(Argument::Type),
                    integer().prop_map(Argument::Integer),
                ],
                0..3,
            ),
        )
            .prop_map(|(path, base, arguments)| Name {
                path,
                base,
                arguments: Some(arguments),
            })
    })
}

fn syntax_and_name() -> impl Strategy<Value = (NameSyntax, Name)> {
    prop::sample::select(NameSyntax::ALL.to_vec())
        .prop_flat_map(|syntax| (Just(syntax), name(syntax)))
}

proptest! {
    /// A name rendered from a tree parses back to the tree, however
    /// its arguments are spaced, and its integers to their values.
    #[test]
    fn a_rendered_name_parses_back_to_its_tree((syntax, name) in syntax_and_name()) {
        for separator in SEPARATORS {
            let text = name.render(syntax, separator);
            name.check(&text, syntax)?;
        }
    }

    #[test]
    fn a_rendered_integer_parses_back_to_its_value(integer in integer()) {
        prop_assert_eq!(parse_integer(&integer.render()), Some(integer.value));
    }
}

#[test]
fn the_least_signed_integer_parses() {
    assert_eq!(
        parse_integer("-170141183460469231731687303715884105728"),
        Some(IntegerValue::Signed(i128::MIN))
    );
    assert_eq!(
        parse_integer("-170141183460469231731687303715884105729"),
        None
    );
}

fn parts(name: &str, syntax: NameSyntax) -> (Vec<&str>, &str, Option<Vec<&str>>) {
    let parsed = TypeName::parse(name, syntax);
    (parsed.path, parsed.base, parsed.arguments)
}

#[test]
fn names_split_into_path_base_and_arguments_in_each_syntax() {
    use NameSyntax::{Angle, D, Go, Odin, Zig};
    assert_eq!(
        parts("vector<int, std::allocator<int> >", Angle),
        (vec![], "vector", Some(vec!["int", "std::allocator<int>"]))
    );
    assert_eq!(
        parts("alloc::boxed::Box<[u8], alloc::alloc::Global>", Angle),
        (
            vec!["alloc", "boxed"],
            "Box",
            Some(vec!["[u8]", "alloc::alloc::Global"])
        )
    );

    assert_eq!(
        parts("Vec<fn(i32) -> i32>", Angle),
        (vec![], "Vec", Some(vec!["fn(i32) -> i32"]))
    );
    assert_eq!(
        parts("Fixed<(3 > 2), short int>", Angle),
        (vec![], "Fixed", Some(vec!["(3 > 2)", "short int"]))
    );
    assert_eq!(
        parts("Outer<int>::Inner", Angle),
        (vec!["Outer<int>"], "Inner", None)
    );
    assert_eq!(
        parts("workers::top::{async_fn_env#0}", Angle),
        (vec!["workers", "top"], "{async_fn_env#0}", None)
    );
    assert_eq!(
        parts("{async_fn_env#0}<u32>", Angle),
        (vec![], "{async_fn_env#0}", Some(vec!["u32"]))
    );
    assert_eq!(
        parts("main.Pair[string,main.Point]", Go),
        (vec!["main"], "Pair", Some(vec!["string", "main.Point"]))
    );
    assert_eq!(
        parts("github.com/acme/pkg.Thing", Go),
        (vec!["github.com/acme/pkg"], "Thing", None)
    );
    assert_eq!(
        parts("array_list.Aligned(u32,null)", Zig),
        (vec!["array_list"], "Aligned", Some(vec!["u32", "null"]))
    );
    assert_eq!(
        parts("json.Value(.{ .a = 1.5 }).Entry", Zig),
        (vec!["json", "Value(.{ .a = 1.5 })"], "Entry", None)
    );
    assert_eq!(
        parts("container_small_array::Small_Array(N:$$4,T:$int)", Odin),
        (
            vec!["container_small_array"],
            "Small_Array",
            Some(vec!["4", "int"])
        )
    );
    assert_eq!(
        parts("map[string][]main::Point", Odin),
        (vec![], "map", Some(vec!["string", "[]main::Point"]))
    );
    assert_eq!(
        parts("Appender!string", D),
        (vec![], "Appender", Some(vec!["string"]))
    );
    assert_eq!(
        parts("Tuple!(int[], Nullable!int, 3)", D),
        (vec![], "Tuple", Some(vec!["int[]", "Nullable!int", "3"]))
    );

    for (name, syntax) in [
        ("&str", Angle),
        ("*const [i32]", Angle),
        ("unsigned int", Angle),
        ("<lambda(int)>", Angle),
        ("map[string]int", Go),
        ("[]int", Go),
        ("struct { a int }", Go),
        ("[]const u8", Zig),
        ("error{Oops}!u32", Zig),
        ("[dynamic]int", Odin),
        ("proc(x:int)", Odin),
        ("bit_set[0..=int(7)]", Odin),
        ("int[string]", D),
        ("immutable(char)*", D),
        ("Appender!", D),
        ("vector<int", Angle),
    ] {
        assert_eq!(parts(name, syntax), (vec![], name, None), "{name}");
    }
}

#[test]
fn types_in_anonymous_namespaces_are_distinct_in_each_unit() {
    use crate::{ArgumentOrigin, TypeIdentity};

    let image = ModuleImageId::new(0);
    let reference = |index| TypeReference {
        image,
        id: TypeId::new(index),
    };

    let named = |index, scope: &str, base: &str, argument: Option<u32>| TypeInfo {
        reference: reference(index),
        name: base.into(),
        byte_size: Some(4),
        kind: TypeKind::Unspecified,
        identity: Some(Arc::new(TypeIdentity {
            language: SourceLanguage::Cpp,
            path: [Arc::from(scope)].into(),
            inline_namespaces: Arc::default(),
            base: base.into(),
            arguments: argument
                .map(|argument| TypeArgument::Type(reference(argument)))
                .into_iter()
                .collect(),
            origin: ArgumentOrigin::Dwarf,
            pack: None,
            go: None,
        })),
    };

    let types = [
        named(0, "(anonymous namespace)", "Entry", None),
        named(1, "(anonymous namespace)", "Entry", None),
        named(2, "app", "Entry", None),
        named(3, "app", "Entry", None),
        named(4, "std", "vector", Some(0)),
        named(5, "std", "vector", Some(1)),
    ];

    let index = TypeIndex::build(Some(image), types.len(), |index| types.get(index));
    assert!(!index.same_type(reference(0), reference(1)));
    assert!(index.same_type(reference(2), reference(3)));
    assert!(!index.same_type(reference(4), reference(5)));
}

#[test]
fn qualified_arguments_match_in_either_order() {
    struct Lookup<'a>(&'a [TypeInfo]);

    impl TypeLookup for Lookup<'_> {
        fn type_info(&self, reference: TypeReference) -> Option<&TypeInfo> {
            self.0.get(reference.id.index())
        }
    }

    use crate::{ArgumentOrigin, TypeIdentity, TypeModifier};

    let image = ModuleImageId::new(0);
    let reference = |index| TypeReference {
        image,
        id: TypeId::new(index),
    };

    let identity = |base: &str, path: &[&str], arguments: Vec<TypeArgument>| {
        Some(Arc::new(TypeIdentity {
            language: SourceLanguage::Cpp,
            path: path.iter().map(|segment| Arc::from(*segment)).collect(),
            inline_namespaces: Arc::default(),
            base: base.into(),
            arguments: arguments.into(),
            origin: ArgumentOrigin::Dwarf,
            pack: None,
            go: None,
        }))
    };

    let types = [
        TypeInfo {
            reference: reference(0),
            name: "int".into(),
            byte_size: Some(4),
            kind: TypeKind::Unspecified,
            identity: identity("int", &[], Vec::new()),
        },
        TypeInfo {
            reference: reference(1),
            name: "const int".into(),
            byte_size: Some(4),
            kind: TypeKind::Modified {
                modifier: TypeModifier::Const,
                target: reference(0),
            },
            identity: None,
        },
        TypeInfo {
            reference: reference(2),
            name: "pair<int const, int>".into(),
            byte_size: Some(8),
            kind: TypeKind::Unspecified,
            identity: identity(
                "pair",
                &["std"],
                vec![
                    TypeArgument::Type(reference(1)),
                    TypeArgument::Type(reference(0)),
                ],
            ),
        },
    ];

    let index = TypeIndex::build(Some(image), types.len(), |index| types.get(index));
    let lookup = Lookup(&types);

    for name in [
        "std::pair<int const, int>",
        "std::pair<const int, int>",
        "pair<const int>",
    ] {
        assert_eq!(index.named(name, false, &lookup), [reference(2)], "{name}");
    }

    assert!(
        index
            .named("std::pair<int, int>", false, &lookup)
            .is_empty()
    );
    assert!(
        index
            .named("std::pair<volatile int, int>", false, &lookup)
            .is_empty()
    );
}

#[test]
fn integer_arguments_parse_with_their_suffixes_and_compare_by_value() {
    assert_eq!(parse_integer("4UL"), Some(IntegerValue::Unsigned(4)));
    assert_eq!(parse_integer("-3"), Some(IntegerValue::Signed(-3)));
    assert_eq!(parse_integer("0x10usize"), Some(IntegerValue::Unsigned(16)));
    assert_eq!(parse_integer("(char)97"), None);
    assert_eq!(parse_integer("3x"), None);

    assert_eq!(parse_integer("false"), Some(IntegerValue::Unsigned(0)));
    assert_eq!(parse_integer("true"), Some(IntegerValue::Unsigned(1)));
    assert!(same_integer(
        IntegerValue::Signed(3),
        IntegerValue::Unsigned(3)
    ));
    assert!(!same_integer(
        IntegerValue::Signed(-1),
        IntegerValue::Unsigned(u128::MAX)
    ));
}
