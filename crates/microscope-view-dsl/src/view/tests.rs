use std::sync::Arc;

use proptest::test_runner::TestCaseError;

use super::bind::BoundView;
use super::run::{Child, Failure, Presented, children, present};
use super::scan::Checkpoints;
use super::syntax::{self, Language};
use super::{ViewSet, choose};
use microscope_core::{
    BaseTypeEncoding as E, IntegerValue, SourceLanguage, TextCompletion, TypeArgument,
    TypeReference, VariableValue,
};
use microscope_expr::eval::fake::{Place, Step, World};

fn bytes(values: &[u64]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn ints(values: impl IntoIterator<Item = i32>) -> Vec<u8> {
    values.into_iter().flat_map(i32::to_le_bytes).collect()
}

fn world() -> World {
    let mut world = World::new();
    add_containers(&mut world);
    add_others(&mut world);
    add_linked(&mut world);
    add_python(&mut world);
    world
}

fn add_python(world: &mut World) {
    use microscope_expr::eval::fake::Dynamic;

    let x = world.dynamic(Dynamic::Int(3));
    let y = world.dynamic(Dynamic::Int(4));
    let name = world.dynamic(Dynamic::Str("RED"));
    let value = world.dynamic(Dynamic::Int(1));
    let instance = |type_name, bases, attributes| Dynamic::Instance {
        type_name,
        bases,
        attributes,
    };

    for (variable, value) in [
        (
            "point",
            instance("app.Point", Vec::new(), vec![("x", x), ("y", y)]),
        ),
        (
            "red",
            instance(
                "app.Color",
                vec!["enum.Enum"],
                vec![("_name_", name), ("_value_", value)],
            ),
        ),
        ("gone", instance("app.Point", Vec::new(), Vec::new())),
        ("number", Dynamic::Int(7)),
    ] {
        let index = world.dynamic(value);
        world.dynamic_variable(variable, index);
    }
}

fn add_containers(world: &mut World) {
    let int = world.base("int", E::Signed, 4);
    let size = world.base("unsigned long", E::Unsigned, 8);
    let char = world.base("char", E::SignedCharacter, 1);
    let int_pointer = world.pointer(Some(int));
    let char_pointer = world.pointer(Some(char));
    let intvec = world.record(
        "intvec",
        24,
        &[("data", int_pointer, 0), ("n", size, 8), ("cap", size, 16)],
    );
    world.identify(intvec, SourceLanguage::C, &[], "intvec", Vec::new());
    let text = world.record("str_t", 16, &[("p", char_pointer, 0), ("len", size, 8)]);
    world.identify(text, SourceLanguage::C, &[], "str_t", Vec::new());

    let elements = world.allocate(&ints([10, 20, 30, 0]));
    world.variable("v", intvec, &bytes(&[elements, 3, 4]));
    world.variable("bad", intvec, &bytes(&[elements, 9, 4]));
    world.variable("none", intvec, &bytes(&[0, 0, 0]));
    let many = world.allocate(&ints(0..300));
    world.variable("big", intvec, &bytes(&[many, 300, 300]));
    world.variable("dangling", intvec, &bytes(&[0xdead_0000, 2, 2]));

    let mut page = b"hello\0".to_vec();
    page.resize(4096, b'?');
    world.map(0x9_0000, &page);
    world.variable("s", text, &bytes(&[0x9_0000, 5]));

    world.map(0x7_fffd, b"abc");
    world.variable("cut", text, &bytes(&[0x7_fffd, 300]));
}

const VIEWS: &str = "microscope-views 1
view c intvec {
    check n <= cap
    show sequence(n) for i in range(n) => data[i]
    field capacity = cap
}
view c str_t {
    show text(p, len)
}
";

#[test]
fn every_built_in_view_parses() {
    let set = ViewSet::built_in();
    assert!(set.errors().is_empty(), "{:?}", set.errors());
}

fn set(text: &str) -> ViewSet {
    let set = ViewSet::new([("test.views", text)]);
    assert!(set.errors().is_empty(), "{:?}", set.errors());
    set
}

fn place(world: &World, name: &str) -> Place {
    Place::Memory {
        address: world.address_of(name),
        ty: world.type_of(name),
    }
}

fn bound(world: &World, views: &ViewSet, name: &str) -> Arc<BoundView<Step>> {
    choose(views, world.type_of(name), world)
        .bound
        .expect("a view binds")
}

fn failed(failure: Failure) -> String {
    match failure {
        Failure::Problem(problem) => format!("problem: {problem}"),
        Failure::Debugger(error) => format!("debugger: {error}"),
    }
}

fn presented(world: &mut World, views: &ViewSet, name: &str) -> Result<Presented, String> {
    let choice = choose(views, world.type_of(name), world);
    let Some(bound) = choice.bound else {
        return Err(format!("problem: no view binds: {:?}", choice.candidates));
    };

    let this = place(world, name);
    present(&bound, world, this, &mut Checkpoints::default()).map_err(failed)
}

fn summary(world: &mut World, views: &ViewSet, name: &str) -> String {
    presented(world, views, name).map_or_else(|problem| problem, |presented| presented.summary)
}

fn rendered(child: &Child) -> String {
    let value = |value: &microscope_core::InspectedValue| {
        super::summary::value(value.type_info.as_ref(), &value.state)
    };

    match child {
        Child::Element(index, element) => format!("[{index}] = {}", value(element)),
        Child::Entry(_, key, entry) => format!("{}: {}", value(key), value(entry)),
        Child::Field(name, field) => format!("{name} = {}", value(field)),
        Child::Raw => "[raw]".to_owned(),
    }
}

#[test]
fn random_access_children_cost_the_same_at_any_index() {
    let mut world = world();
    let bound = bound(&world, &set(VIEWS), "big");
    let mut costs = Vec::new();

    for index in [0, 150, 299] {
        world.reads.clear();
        let this = place(&world, "big");
        let page = children(
            &bound,
            &mut world,
            this,
            300,
            index,
            1,
            &mut Checkpoints::default(),
        )
        .expect("children");
        assert!(matches!(&page[..], [Child::Element(found, _)] if *found == index));
        costs.push(world.reads.len());
    }

    assert!(costs.windows(2).all(|pair| pair[0] == pair[1]), "{costs:?}");

    assert_eq!(costs[0], 6, "{costs:?}");
}

#[test]
fn the_largest_counts_page_without_overflowing() {
    let mut world = world();
    let intvec = world.type_of("v");
    world.variable("huge", intvec, &bytes(&[0x10, u64::MAX, u64::MAX]));
    let bound = bound(&world, &set(VIEWS), "huge");
    let this = place(&world, "huge");
    let page = children(
        &bound,
        &mut world,
        this,
        u64::MAX,
        u64::MAX - 1,
        4,
        &mut Checkpoints::default(),
    )
    .expect("children");
    assert!(
        matches!(&page[..], [Child::Element(index, _)] if *index == u64::MAX - 1),
        "{page:?}"
    );
}

#[test]
fn text_reads_its_length_or_to_its_terminator_and_says_how_it_ended() {
    let mut world = world();
    let cut = presented(&mut world, &set(VIEWS), "cut").expect("presents");
    let read = cut.text.expect("text");
    assert_eq!(&*read.bytes, b"abc");
    assert!(
        matches!(read.completion, TextCompletion::Unreadable { address } if address.get() == 0x8_0000),
        "{read:?}"
    );
    assert_eq!(cut.summary, "\"abc\"... <unreadable at 0x80000>");

    let terminated = set("microscope-views 1\nview c str_t { show text(p) }\n");
    assert_eq!(summary(&mut world, &terminated, "s"), "\"hello\"");
}

#[test]
fn an_alternative_that_does_not_bind_falls_through_and_says_why() {
    let views = set("microscope-views 1
view c intvec {
    let size = length
    show sequence(size) for i in range(size) => data[i]
}
view c intvec {
    let size = length or n
    show sequence(size) for i in range(size) => data[i]
}
");
    let world = world();
    let choice = choose(&views, world.type_of("v"), &world);
    assert!(choice.bound.is_some());
    let [rejected, chosen] = choice.candidates.as_slice() else {
        panic!("two candidates: {:?}", choice.candidates);
    };

    assert_eq!(rejected.name.line, 2);
    let reason = rejected.rejection.as_ref().expect("rejected").to_string();
    assert!(
        reason.contains("`length` is neither a member of `intvec` nor a name the view declares"),
        "{reason}"
    );
    assert_eq!(chosen.name.line, 6);
    assert!(chosen.rejection.is_none());
}

#[test]
fn patterns_capture_arguments_and_anchor_at_the_root() {
    let mut world = World::new();
    let int = world.base("int", E::Signed, 4);
    let array = world.array(int, &[3]);
    let pair = world.record(
        "Pair<int, 3>",
        16,
        &[("first", int, 0), ("items", array, 4)],
    );
    world.identify(
        pair,
        SourceLanguage::Cpp,
        &["app", "detail"],
        "Pair",
        vec![
            TypeArgument::Type(int),
            TypeArgument::Value(IntegerValue::Unsigned(3)),
        ],
    );
    world.variable("p", pair, &ints([1, 2, 3, 4]));
    let shown = |world: &mut World, header: &str| {
        let count = if header.contains("N>") { "N" } else { "3" };
        let views = ViewSet::new([(
            "test.views",
            format!(
                "microscope-views 1\nview {header} {{\n    show sequence({count}) for i in range({count}) => *((T*)&items[0] + i)\n}}\n"
            )
            .as_str(),
        )]);
        assert!(views.errors().is_empty(), "{:?}", views.errors());
        summary(world, &views, "p")
    };

    assert_eq!(
        shown(&mut world, "c++ app::detail::Pair<T, N>"),
        "len=3 [2, 3, 4]"
    );
    assert_eq!(shown(&mut world, "any **::Pair<T, 3>"), "len=3 [2, 3, 4]");

    for header in [
        "c app::detail::Pair<T, N>",
        "c++ app::detail::Pair<T, N, M>",
        "c++ app::detail::Pair<long, N>",
    ] {
        assert!(
            shown(&mut world, header).starts_with("problem: no view binds"),
            "{header}"
        );
    }

    world.pack(pair, 0);
    assert_eq!(
        shown(&mut world, "c++ app::detail::Pair<T, N>"),
        "len=3 [2, 3, 4]"
    );
    let views = ViewSet::new([(
        "test.views",
        "microscope-views 1\nview c++ app::detail::Pair<T> {\n    show empty(\"one\")\n}\nview c++ app::detail::Pair {\n    show empty(\"any\")\n}\n",
    )]);
    assert_eq!(summary(&mut world, &views, "p"), "any");

    let closure = world.record("{closure_env#0}", 4, &[("x", int, 0)]);
    world.identify(
        closure,
        SourceLanguage::Rust,
        &["app", "run", "{async_fn#0}"],
        "{closure_env#0}",
        Vec::new(),
    );
    world.variable("f", closure, &ints([7]));
    let views = ViewSet::new([(
        "test.views",
        "microscope-views 1\nview rust app::**::`{async_fn#0}`::`{closure_env#0}` {\n    show value(x)\n}\n",
    )]);
    assert!(views.errors().is_empty(), "{:?}", views.errors());
    assert_eq!(summary(&mut world, &views, "f"), "7");
}

fn errors(text: &str) -> Vec<String> {
    syntax::parse("bad.views", text)
        .errors
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn view_file_errors_point_at_their_line_and_column_and_skip_one_view() {
    assert_eq!(
        errors("view c x { show empty(\"\") }"),
        ["bad.views:1:1: a view file begins with `microscope-views 1`"]
    );
    assert_eq!(
        errors("microscope-views 2\n"),
        ["bad.views:1:1: this microscope reads views of version 1"]
    );

    let file = syntax::parse(
        "bad.views",
        "microscope-views 1
view c first {
    let x = n +
    show empty(\"\")
}
view c second {
    show empty(\"ok\")
}
extend c third {
    show empty(\"\")
}
view c fourth {
    show text(p)
    show text(p)
}
view c fifth {
    format x as octal
}
view c sixth {
    show sequence(n) for i in list(head) => i
}
view kotlin seventh {
    show empty(\"\")
}
",
    );
    let messages = file
        .errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    assert_eq!(file.views.len(), 1, "{messages:?}");
    assert_eq!(file.views[0].pattern.base, "second");
    assert_eq!(file.views[0].language, Language::C);
    assert_eq!(messages.len(), 6, "{messages:?}");
    assert!(
        messages[0].starts_with("bad.views:3:16: "),
        "{}",
        messages[0]
    );
    assert!(
        messages[1].starts_with(
            "bad.views:10:5: an `extend` adds to the view that shows the value; it does not `show`"
        ),
        "{}",
        messages[1]
    );
    assert!(
        messages[2].starts_with("bad.views:14:5: a view shows its value once"),
        "{}",
        messages[2]
    );
    assert!(
        messages[3].contains("`octal` is not a format"),
        "{}",
        messages[3]
    );
    assert!(
        messages[4].contains("expected `,` before the next argument"),
        "{}",
        messages[4]
    );
    assert!(
        messages[5].contains("expected a language"),
        "{}",
        messages[5]
    );
}

#[test]
fn recovery_from_an_error_steps_over_whole_characters() {
    let file = syntax::parse(
        "bad.views",
        "microscope-views 1\n\u{2603}é view c x {\nview c second {\n    show empty(\"ok\")\n}\n",
    );
    assert_eq!(file.views.len(), 1, "{:?}", file.errors);
    assert_eq!(file.views[0].pattern.base, "second");
}

#[test]
fn expressions_end_where_their_statement_or_shape_does() {
    let file = syntax::parse(
        "ok.views",
        "microscope-views 1 # the version
view c++ app::Thing<T, _> {   # a comment
    let begin = first
        or `or`.second       # an alternative on the next line
    check begin <= end &&
        end <= limit
    show if len(x) == 0 { empty(\"empty\") }
         else { sequence(end - begin) for i in range(end - begin)
                => begin[i] }
    field total = (a
        + b)
    summary \"{size} \\{braces\\}\"
}
",
    );
    assert!(file.errors.is_empty(), "{:?}", file.errors);
    let statements = &file.views[0].statements;
    let syntax::Statement::Let { alternatives, .. } = &statements[0] else {
        panic!("a let");
    };

    let texts = alternatives
        .iter()
        .map(syntax::Expr::text)
        .collect::<Vec<_>>();
    assert_eq!(texts, ["first", "`or`.second"]);
    let syntax::Statement::Check(check) = &statements[1] else {
        panic!("a check");
    };

    assert_eq!(check.expression.to_string(), "begin <= end && end <= limit");
    let syntax::Statement::Show(syntax::Shape::If { otherwise, .. }) = &statements[2] else {
        panic!("an if");
    };

    let syntax::Shape::Sequence {
        element, clauses, ..
    } = otherwise.as_ref()
    else {
        panic!("a sequence");
    };

    let [
        syntax::Clause {
            generator: syntax::Generator::Range(length),
            ..
        },
    ] = clauses.as_slice()
    else {
        panic!("one range: {clauses:?}");
    };

    assert_eq!((length.text(), element.text()), ("end - begin", "begin[i]"));
    let syntax::Statement::Summary(pieces) = &statements[4] else {
        panic!("a summary");
    };

    assert!(
        matches!(&pieces[..], [syntax::Piece::Hole { .. }, syntax::Piece::Literal(text)] if text == " {braces}")
    );
}

#[test]
fn bound_views_reject_what_does_not_type_check() {
    let world = world();

    for (body, reason) in [
        (
            "show sequence(n) for i in range(n) => data[i].x",
            Some("`data[i]` has no members"),
        ),
        ("show text(n)", Some("`text` takes a pointer to characters")),
        (
            "show sequence(data) for i in range(n) => i",
            Some("is not an integer"),
        ),
        ("check n\n    show empty(\"\")", None),
        (
            "type T = int*\n    show empty(\"\")",
            Some("write the pointer where it is used"),
        ),
        ("type T = typeof(n)\n    show empty(\"\")", None),
        ("show value(self.missing)", Some("has no member")),
    ] {
        let views = set(&format!(
            "microscope-views 1\nview c intvec {{\n    {body}\n}}\n"
        ));
        let choice = choose(&views, world.type_of("v"), &world);

        match (&choice.bound, reason) {
            (Some(_), None) => {}
            (Some(_), Some(_)) => panic!("`{body}` bound"),
            (None, reason) => {
                let rejection = choice.candidates[0].rejection.as_ref().expect("rejected");
                let reason = reason.unwrap_or_else(|| panic!("`{body}` was rejected: {rejection}"));
                assert!(
                    rejection.to_string().contains(reason),
                    "`{body}`: {rejection}"
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Contents {
    elements: Vec<i32>,
    entries: std::collections::BTreeMap<i32, i32>,
    bytes: Vec<u8>,
    text: String,

    spare: u64,
}

struct Library {
    vector: TypeReference,
    string: TypeReference,
    map: TypeReference,
    rust_vector: TypeReference,
    rust_string: TypeReference,
}

#[expect(clippy::too_many_lines, reason = "one type graph per library")]
fn library(world: &mut World) -> Library {
    let int = world.base("int", E::Signed, 4);
    let char = world.base("char", E::SignedCharacter, 1);
    let size = world.base("unsigned long", E::Unsigned, 8);
    let i32 = world.base("i32", E::Signed, 4);
    let u8 = world.base("u8", E::Unsigned, 1);
    let usize = world.base("usize", E::Unsigned, 8);
    let int_pointer = world.pointer(Some(int));
    let char_pointer = world.pointer(Some(char));
    let byte_pointer = world.pointer(Some(u8));
    let unknown = |text: &str| TypeArgument::Unknown(text.into());

    let implementation = world.record(
        "_Vector_impl",
        24,
        &[
            ("_M_start", int_pointer, 0),
            ("_M_finish", int_pointer, 8),
            ("_M_end_of_storage", int_pointer, 16),
        ],
    );
    let vector = world.record("vector<int>", 24, &[("_M_impl", implementation, 0)]);
    let arguments = vec![TypeArgument::Type(int), unknown("allocator")];
    world.identify(vector, SourceLanguage::Cpp, &["std"], "vector", arguments);

    let hider = world.record("_Alloc_hider", 8, &[("_M_p", char_pointer, 0)]);
    let buffer = world.array(char, &[16]);
    let string = world.record(
        "string",
        32,
        &[
            ("_M_dataplus", hider, 0),
            ("_M_string_length", size, 8),
            ("_M_local_buf", buffer, 16),
            ("_M_allocated_capacity", size, 16),
        ],
    );
    let arguments = vec![
        TypeArgument::Type(char),
        unknown("traits"),
        unknown("allocator"),
    ];
    world.identify(
        string,
        SourceLanguage::Cpp,
        &["std"],
        "basic_string",
        arguments,
    );

    let node_base = world.record("_Rb_tree_node_base", 32, &[]);
    let base_pointer = world.pointer(Some(node_base));
    let links = [
        ("_M_color", int, 0),
        ("_M_parent", base_pointer, 8),
        ("_M_left", base_pointer, 16),
        ("_M_right", base_pointer, 24),
    ];
    world.set_members(node_base, &links);
    let pair = world.record(
        "pair<int const, int>",
        8,
        &[("first", int, 0), ("second", int, 4)],
    );
    let arguments = vec![TypeArgument::Type(int), TypeArgument::Type(int)];
    world.identify(pair, SourceLanguage::Cpp, &["std"], "pair", arguments);
    let tree_impl = world.record(
        "_Rb_tree_impl",
        40,
        &[("_M_header", node_base, 0), ("_M_node_count", size, 32)],
    );
    let tree = world.record("_Rb_tree<int, pair>", 40, &[("_M_impl", tree_impl, 0)]);
    let arguments = vec![TypeArgument::Type(int), TypeArgument::Type(pair)];
    world.identify(tree, SourceLanguage::Cpp, &["std"], "_Rb_tree", arguments);
    let map = world.record("map<int, int>", 40, &[("_M_t", tree, 0)]);
    let arguments = vec![
        TypeArgument::Type(int),
        TypeArgument::Type(int),
        unknown("less"),
        unknown("allocator"),
    ];
    world.identify(map, SourceLanguage::Cpp, &["std"], "map", arguments);
    let mut node_members = links.to_vec();
    node_members.push(("_M_storage", pair, 32));
    let node = world.record("_Rb_tree_node<pair>", 40, &node_members);
    let arguments = vec![TypeArgument::Type(pair)];
    world.identify(
        node,
        SourceLanguage::Cpp,
        &["std"],
        "_Rb_tree_node",
        arguments,
    );

    let marker = world.record("PhantomData", 0, &[]);
    let global = world.record("Global", 0, &[]);
    let non_null = world.record("NonNull<u8>", 8, &[("pointer", byte_pointer, 0)]);
    let unique = world.record(
        "Unique<u8>",
        8,
        &[("pointer", non_null, 0), ("_marker", marker, 0)],
    );
    let cap = world.record("Cap", 8, &[("__0", usize, 0)]);
    let raw_inner = world.record(
        "RawVecInner",
        16,
        &[("ptr", unique, 0), ("cap", cap, 8), ("alloc", global, 0)],
    );
    let raw = world.record(
        "RawVec",
        16,
        &[("inner", raw_inner, 0), ("_marker", marker, 0)],
    );
    let mut rust_vector = |element| {
        let vector = world.record("Vec", 24, &[("buf", raw, 0), ("len", usize, 16)]);
        let arguments = vec![TypeArgument::Type(element), TypeArgument::Type(global)];
        world.identify(
            vector,
            SourceLanguage::Rust,
            &["alloc", "vec"],
            "Vec",
            arguments,
        );
        vector
    };
    let ints = rust_vector(i32);
    let bytes = rust_vector(u8);
    let rust_string = world.record("String", 24, &[("vec", bytes, 0)]);
    world.identify(
        rust_string,
        SourceLanguage::Rust,
        &["alloc", "string"],
        "String",
        Vec::new(),
    );

    Library {
        vector,
        string,
        map,
        rust_vector: ints,
        rust_string,
    }
}

fn tree(world: &mut World, entries: &[(i32, i32)]) -> u64 {
    if entries.is_empty() {
        return 0;
    }

    let middle = entries.len() / 2;
    let left = tree(world, &entries[..middle]);
    let right = tree(world, &entries[middle + 1..]);
    let mut node = bytes(&[0, 0, left, right]);
    node.extend(ints(<[i32; 2]>::from(entries[middle])));
    world.allocate(&node)
}

fn laid_out(contents: &Contents) -> World {
    let mut world = World::new();
    let library = library(&mut world);
    let count = |items: usize| u64::try_from(items).expect("small");
    let spare = contents.spare;

    let n = count(contents.elements.len());
    let start = if n + spare == 0 {
        0
    } else {
        let mut storage = ints(contents.elements.iter().copied());
        storage.resize(
            storage.len() + usize::try_from(spare * 4).expect("small"),
            0xee,
        );
        world.allocate(&storage)
    };
    let end = |items: u64| if start == 0 { 0 } else { start + 4 * items };
    world.variable(
        "vector",
        library.vector,
        &bytes(&[start, end(n), end(n + spare)]),
    );

    let data = if n + spare == 0 { 4 } else { start };
    world.variable(
        "rust_vector",
        library.rust_vector,
        &bytes(&[data, n + spare, n]),
    );

    let length = count(contents.bytes.len());
    let address = world.variable("string", library.string, &[0; 32]);
    let mut object = if length < 16 && spare.is_multiple_of(2) {
        let mut object = bytes(&[address + 16, length]);
        object.extend(&contents.bytes);
        object
    } else {
        let mut text = contents.bytes.clone();
        text.push(0);
        bytes(&[world.allocate(&text), length, length + spare])
    };
    object.resize(32, 0);
    world.map(address, &object);

    let text = count(contents.text.len());
    let pointer = if text == 0 {
        1
    } else {
        world.allocate(contents.text.as_bytes())
    };
    world.variable(
        "rust_string",
        library.rust_string,
        &bytes(&[pointer, text, text]),
    );

    let entries: Vec<(i32, i32)> = contents.entries.iter().map(|(&k, &v)| (k, v)).collect();
    let root = tree(&mut world, &entries);
    let header = bytes(&[0, root, 0, 0, count(entries.len())]);
    world.variable("map", library.map, &header);

    world
}

fn contents() -> impl proptest::strategy::Strategy<Value = Contents> {
    use proptest::prelude::*;

    let int = prop_oneof![-3..3_i32, any::<i32>()];
    (
        prop::collection::vec(int.clone(), 0..24),
        prop::collection::btree_map(int.clone(), int, 0..16),
        prop::collection::vec(any::<u8>(), 0..40),
        "\\PC{0,24}",
        0_u64..4,
    )
        .prop_map(|(elements, entries, bytes, text, spare)| Contents {
            elements,
            entries,
            bytes,
            text,
            spare,
        })
}

proptest::proptest! {
    /// Containers laid out from a model list, as their libraries lay them
    /// out, present the list through the built-in views: its count, its
    /// elements or entries in order in pages of any size, and its text.
    #[test]
    fn built_in_views_present_what_containers_hold(
        contents in contents(),
        page in 1_u64..6,
    ) {
        let views = ViewSet::built_in();
        let mut world = laid_out(&contents);
        let count = |items: usize| Some(microscope_core::PresentedCount::Exact(u64::try_from(items).expect("small")));

        let elements: Vec<String> = contents
            .elements
            .iter()
            .enumerate()
            .map(|(index, value)| format!("[{index}] = {value}"))
            .collect();
        for name in ["vector", "rust_vector"] {
            let shown = presented(&mut world, &views, name).map_err(TestCaseError::fail)?;
            proptest::prop_assert_eq!(shown.count, count(elements.len()), "{}", name);
            proptest::prop_assert_eq!(&paged(&mut world, &views, name, page), &elements, "{}", name);
        }

        let entries: Vec<String> = contents.entries.iter().map(|(key, value)| format!("{key}: {value}")).collect();
        let shown = presented(&mut world, &views, "map").map_err(TestCaseError::fail)?;
        proptest::prop_assert_eq!(shown.count, count(entries.len()));
        proptest::prop_assert_eq!(paged(&mut world, &views, "map", page), entries);

        for (name, expected) in [("string", &contents.bytes[..]), ("rust_string", contents.text.as_bytes())] {
            let shown = presented(&mut world, &views, name).map_err(TestCaseError::fail)?;
            let text = shown.text.ok_or_else(|| TestCaseError::fail(format!("{name} shows no text")))?;
            proptest::prop_assert_eq!(&text.bytes[..], expected, "{}", name);
            proptest::prop_assert_eq!(text.completion, TextCompletion::Complete, "{}", name);
        }
    }
}

fn add_others(world: &mut World) {
    let int = world.base("int", E::Signed, 4);
    let tagged = world.record("tagged", 8, &[("kind", int, 0), ("value", int, 4)]);
    world.identify(tagged, SourceLanguage::C, &[], "tagged", Vec::new());
    world.variable("nothing", tagged, &ints([0, 0]));
    world.variable("something", tagged, &ints([1, 7]));
    let marker = world.record("PhantomData", 0, &[]);
    let pointer = world.pointer(Some(int));
    let boxed = world.record(
        "Box<i32>",
        8,
        &[("_marker", marker, 0), ("ptr", pointer, 0)],
    );
    world.identify(
        boxed,
        SourceLanguage::Rust,
        &["alloc", "boxed"],
        "Box",
        vec![TypeArgument::Type(int)],
    );
    let target = world.allocate(&ints([42]));
    world.variable("b", boxed, &bytes(&[target]));
    let array = world.array(int, &[3]);
    let pair = world.record(
        "Pair<int, 3>",
        16,
        &[("first", int, 0), ("items", array, 4)],
    );
    world.identify(
        pair,
        SourceLanguage::Cpp,
        &["app", "detail"],
        "Pair",
        vec![
            TypeArgument::Type(int),
            TypeArgument::Value(IntegerValue::Unsigned(3)),
        ],
    );
    world.variable("p", pair, &ints([1, 2, 3, 4]));

    let cell = world.record("Cell<int>", 4, &[("value", int, 0)]);
    world.identify(
        cell,
        SourceLanguage::Cpp,
        &["app"],
        "Cell",
        vec![TypeArgument::Type(int)],
    );
    let void = world.pointer(None);
    let handle = world.record("Handle<int>", 8, &[("cell", void, 0)]);
    world.identify(
        handle,
        SourceLanguage::Cpp,
        &["app"],
        "Handle",
        vec![TypeArgument::Type(int)],
    );
    let stored = world.allocate(&ints([5]));
    world.variable("handle", handle, &bytes(&[stored]));

    let char = world.base("char", E::SignedCharacter, 1);
    let characters = world.pointer(Some(char));
    let either = world.record(
        "Either<int, char*>",
        16,
        &[("storage", characters, 0), ("index", int, 8)],
    );
    world.identify(
        either,
        SourceLanguage::Cpp,
        &["app"],
        "Either",
        vec![TypeArgument::Type(int), TypeArgument::Type(characters)],
    );

    let erased = world.record("Erased", 16, &[("object", void, 0), ("manage", void, 8)]);
    world.identify(erased, SourceLanguage::Cpp, &["app"], "Erased", Vec::new());
    world.function(0x4_0000, &[("T", int)]);
    let held = world.allocate(&ints([5]));
    world.variable("erased", erased, &bytes(&[held, 0x4_0000]));
    world.variable("stray", erased, &bytes(&[held, 0x5_0000]));
    world.variable("number", either, &bytes(&[7, 0]));
    world.variable("pointer", either, &bytes(&[0x9_0000, 1]));
    world.variable("neither", either, &bytes(&[0, 5]));
    formatted_and_linked(world, int, tagged);
}

fn formatted_and_linked(world: &mut World, int: TypeReference, tagged: TypeReference) {
    world.variable("strange", tagged, &ints([5, 0]));

    let short = world.base("unsigned short", E::Unsigned, 2);
    let long = world.base("long", E::Signed, 8);
    world.enumeration(
        "Access",
        int,
        &[("NONE", 0), ("READ", 1), ("WRITE", 2), ("EXEC", 4)],
    );
    world.enumeration("Color", int, &[("RED", 0), ("GREEN", 1), ("BLUE", 2)]);
    let label = world.array(short, &[4]);
    let entry = world.record(
        "entry",
        32,
        &[
            ("mode", int, 0),
            ("color", int, 4),
            ("elapsed", long, 8),
            ("label", label, 16),
            ("letter", int, 24),
        ],
    );
    world.identify(entry, SourceLanguage::C, &[], "entry", Vec::new());
    let mut item = ints([3, 2]);
    item.extend(1500_i64.to_le_bytes());
    item.extend([b'h', 0, b'i', 0, 0, 0, 0, 0]);
    item.extend(ints([65, 0]));
    world.variable("item", entry, &item);

    let unsigned_char = world.base("unsigned char", E::UnsignedCharacter, 1);
    let byte = world.typedef("uint8_t", unsigned_char);
    let text = world.array(byte, &[8]);
    let raw = world.array(byte, &[4]);
    let message = world.record("message", 12, &[("text", text, 0), ("raw", raw, 8)]);
    world.identify(message, SourceLanguage::C, &[], "message", Vec::new());
    let mut note = b"hi there".to_vec();
    note.extend([0xff, 0, 1, 2]);
    world.variable("note", message, &note);
    let octets = world.typedef("octets", raw);
    world.identify(octets, SourceLanguage::C, &[], "octets", Vec::new());
    world.variable("word", octets, b"ok!?");
    world.variable("blob", octets, &[0xff, 0, 1, 2]);

    let size = world.base("unsigned long", E::Unsigned, 8);
    let link = world.record("list_head", 16, &[]);
    let link_pointer = world.pointer(Some(link));
    world.set_members(
        link,
        &[("next", link_pointer, 0), ("prev", link_pointer, 8)],
    );
    let task = world.record("task", 24, &[("pid", int, 0), ("node", link, 8)]);
    world.identify(task, SourceLanguage::C, &[], "task", Vec::new());
    let queue = world.record("run_queue", 24, &[("tasks", link, 0), ("nr", size, 16)]);
    world.identify(queue, SourceLanguage::C, &[], "run_queue", Vec::new());
    let first = world.allocate(&[0; 24]);
    let second = world.allocate(&[0; 24]);
    let sentinel = world.variable("queue", queue, &[0; 24]);
    let mut words = |address, pid: i32, next: u64, prev: u64| {
        let mut object = i64::from(pid).to_le_bytes().to_vec();
        object.extend(next.to_le_bytes());
        object.extend(prev.to_le_bytes());
        world.write(&Place::Memory { address, ty: task }, &object);
    };

    words(first, 10, second + 8, sentinel);
    words(second, 20, sentinel, first + 8);
    world.write(
        &Place::Memory {
            address: sentinel,
            ty: queue,
        },
        &bytes(&[first + 8, second + 8, 2]),
    );

    let arena = world.array(int, &[4]);
    world.variable("arena", arena, &ints([5, 6, 7, 8]));
    let handle = world.record("handle_t", 4, &[("index", int, 0)]);
    world.identify(handle, SourceLanguage::C, &[], "handle_t", Vec::new());
    world.variable("slot", handle, &ints([2]));
}

fn lineage(world: &World, index: usize) -> Vec<microscope_core::TypeIdentity> {
    world
        .lineage(index)
        .iter()
        .map(|class| {
            let (module, name) = class.rsplit_once('.').expect("a qualified class");
            microscope_core::interpreted_identity(SourceLanguage::Python, Some(module), name)
        })
        .collect()
}

fn example_outcome(views: &ViewSet, name: &str, outcome: &str) -> String {
    let mut world = world();
    let (choice, this) = world.dynamic_index(name).map_or_else(
        || {
            (
                choose(views, world.type_of(name), &world),
                place(&world, name),
            )
        },
        |index| {
            (
                super::choose_dynamic(&[views], &lineage(&world, index), &world),
                Place::Dynamic(index),
            )
        },
    );
    let Some(bound) = choice.bound else {
        return choice.candidates.first().map_or_else(
            || "unbound: no view's pattern matches the type".to_owned(),
            |candidate| {
                format!(
                    "unbound: {}",
                    candidate
                        .rejection
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default()
                )
            },
        );
    };

    let listed = super::run::visualizers(&bound);
    if outcome.starts_with("visualizers: ") {
        let drawn = listed
            .iter()
            .filter_map(|(_, visualizer)| {
                let drawing = visualizer.bound.as_ref().ok()?;
                let inputs = drawing
                    .inputs
                    .iter()
                    .map(|input| input.name.as_ref())
                    .collect::<Vec<_>>();
                Some(format!("{}({})", visualizer.name, inputs.join(", ")))
            })
            .collect::<Vec<_>>();
        return format!("visualizers: {}", drawn.join(", "));
    }

    if outcome.starts_with("unbound visualizers: ") {
        let unbound = listed
            .iter()
            .filter_map(|(_, visualizer)| {
                let rejection = visualizer.bound.as_ref().err()?;
                Some(format!("`{}`: {}", visualizer.name, rejection.reason))
            })
            .collect::<Vec<_>>();
        return format!("unbound visualizers: {}", unbound.join("; "));
    }

    let mut checkpoints = Checkpoints::default();
    let presented = match present(&bound, &mut world, this.clone(), &mut checkpoints) {
        Ok(presented) => presented,
        Err(failure) => return failed(failure),
    };

    if !outcome.starts_with("children: ") {
        return presented.summary;
    }

    let elements = presented
        .count
        .map_or(0, microscope_core::PresentedCount::known);

    match children(&bound, &mut world, this, elements, 0, 64, &mut checkpoints) {
        Ok(children) => format!(
            "children: {}",
            children.iter().map(rendered).collect::<Vec<_>>().join(", ")
        ),
        Err(failure) => failed(failure),
    }
}

#[test]
fn every_example_in_the_views_reference_holds() {
    const REFERENCE: &str = include_str!("../../../../docs/views.md");
    let mut failures = Vec::new();
    let mut blocks = 0;
    let mut rows = 0;
    let mut lines = REFERENCE.lines().enumerate();
    while let Some((_, line)) = lines.next() {
        if line.trim() != "```microscope-view-example" {
            continue;
        }

        blocks += 1;
        let mut file = String::new();
        let mut examples = Vec::new();
        let mut in_rows = false;
        for (index, line) in lines.by_ref() {
            match line.trim() {
                "```" => break,
                "---" => in_rows = true,
                row if in_rows && !row.is_empty() => examples.push((index + 1, row.to_owned())),
                _ if !in_rows => {
                    file.push_str(line);
                    file.push('\n');
                }
                _ => {}
            }
        }

        let parsed = syntax::parse("example.views", &file);
        let views = ViewSet::new([("example.views", file.as_str())]);

        for (line, row) in examples {
            rows += 1;
            let (name, expected) = row
                .split_once(" => ")
                .unwrap_or_else(|| panic!("docs/views.md:{line}: `{row}` has no ` => `"));
            let actual = if name == "file" {
                let errors = parsed
                    .errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();

                let wanted = expected.strip_prefix("error: ").unwrap_or(expected);
                match errors.iter().find(|error| error.contains(wanted)) {
                    Some(_) => expected.to_owned(),
                    None => format!("errors {errors:?}"),
                }
            } else {
                let actual = example_outcome(&views, name, expected);

                match expected.strip_prefix("unbound: ") {
                    Some(reason) if actual.contains(reason) => expected.to_owned(),
                    _ => actual,
                }
            };

            if actual != expected {
                failures.push(format!(
                    "docs/views.md:{line}: `{name}`\n    expected {expected}\n    actual   {actual}"
                ));
            }
        }
    }

    assert!(
        blocks >= 8 && rows >= 15,
        "the reference's examples were found"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn nodes(world: &mut World, values: &[i32], links: &[Option<usize>]) -> Vec<u64> {
    let base = world.allocate(&vec![0; values.len() * 16]);
    let address = |index: usize| base + 16 * index as u64;
    let mut bytes = Vec::new();
    for (value, link) in values.iter().zip(links) {
        bytes.extend_from_slice(&i64::from(*value).to_le_bytes());
        bytes.extend_from_slice(&link.map_or(0, address).to_le_bytes());
    }

    world.map(base, &bytes);
    (0..values.len()).map(address).collect()
}

fn chain(world: &mut World, values: &[i32]) -> Vec<u64> {
    let links = (1..=values.len())
        .map(|next| (next < values.len()).then_some(next))
        .collect::<Vec<_>>();

    nodes(world, values, &links)
}

fn tree_nodes(world: &mut World, nodes: &[(i32, i32, Option<usize>, Option<usize>)]) -> Vec<u64> {
    let base = world.allocate(&vec![0; nodes.len() * 24]);
    let address = |index: usize| base + 24 * index as u64;
    let mut bytes = Vec::new();
    for (key, value, left, right) in nodes {
        bytes.extend_from_slice(&ints([*key, *value]));
        bytes.extend_from_slice(&left.map_or(0, address).to_le_bytes());
        bytes.extend_from_slice(&right.map_or(0, address).to_le_bytes());
    }

    world.map(base, &bytes);
    (0..nodes.len()).map(address).collect()
}

fn add_linked(world: &mut World) {
    let int = world.base("int", E::Signed, 4);
    let size = world.base("unsigned long", E::Unsigned, 8);
    let node = world.record("node", 16, &[]);
    let node_pointer = world.pointer(Some(node));
    world.set_members(node, &[("value", int, 0), ("next", node_pointer, 8)]);
    let list = world.record("list", 16, &[("head", node_pointer, 0), ("count", size, 8)]);
    world.identify(list, SourceLanguage::C, &[], "list", Vec::new());
    let tnode = world.record("tnode", 24, &[]);
    let tnode_pointer = world.pointer(Some(tnode));
    world.set_members(
        tnode,
        &[
            ("key", int, 0),
            ("value", int, 4),
            ("left", tnode_pointer, 8),
            ("right", tnode_pointer, 16),
        ],
    );
    let tree = world.record(
        "tree",
        16,
        &[("root", tnode_pointer, 0), ("count", size, 8)],
    );
    world.identify(tree, SourceLanguage::C, &[], "tree", Vec::new());
    let slot = world.record(
        "slot",
        12,
        &[("used", int, 0), ("key", int, 4), ("value", int, 8)],
    );
    let slot_pointer = world.pointer(Some(slot));
    let table = world.record(
        "table",
        24,
        &[
            ("slots", slot_pointer, 0),
            ("cap", size, 8),
            ("n", size, 16),
        ],
    );
    world.identify(table, SourceLanguage::C, &[], "table", Vec::new());
    let buckets = world.pointer(Some(node_pointer));
    let chained = world.record(
        "chained",
        24,
        &[
            ("buckets", buckets, 0),
            ("nbuckets", size, 8),
            ("n", size, 16),
        ],
    );
    world.identify(chained, SourceLanguage::C, &[], "chained", Vec::new());

    let counted = chain(world, &[1, 2, 3]);
    world.variable("three", list, &bytes(&[counted[0], 3]));
    world.variable("empty_list", list, &bytes(&[0, 0]));

    let circle = nodes(world, &[4, 5, 6], &[Some(1), Some(2), Some(0)]);
    world.variable("circle", list, &bytes(&[circle[0], 3]));

    let looped = nodes(world, &[7, 8, 9], &[Some(1), Some(2), Some(1)]);
    world.variable("looped", list, &bytes(&[looped[0], 5]));

    world.variable("short", list, &bytes(&[counted[0], 5]));
    let long = chain(world, &(0..1000).collect::<Vec<_>>());
    world.variable("long", list, &bytes(&[long[0], 1000]));

    let balanced = tree_nodes(
        world,
        &[
            (2, 20, Some(1), Some(2)),
            (1, 10, None, None),
            (3, 30, None, None),
        ],
    );
    world.variable("balanced", tree, &bytes(&[balanced[0], 3]));

    let tangled = tree_nodes(
        world,
        &[
            (2, 20, Some(1), Some(2)),
            (1, 10, None, None),
            (3, 30, None, Some(0)),
        ],
    );
    world.variable("tangled", tree, &bytes(&[tangled[0], 5]));

    let deep = (0..200_usize)
        .map(|index| {
            let key = i32::try_from(index).expect("small");
            (key, key, (index + 1 < 200).then_some(index + 1), None)
        })
        .collect::<Vec<_>>();
    let deep = tree_nodes(world, &deep);
    world.variable("deep", tree, &bytes(&[deep[0], 200]));

    let mut slots = Vec::new();
    for slot in [[0, 0, 0], [1, 5, 50], [0, 9, 90], [1, 6, 60]] {
        slots.extend_from_slice(&ints(slot));
    }

    let slots = world.allocate(&slots);
    world.variable("sparse", table, &bytes(&[slots, 4, 2]));

    let first = chain(world, &[1, 2]);
    let second = chain(world, &[3]);
    let array = world.allocate(&bytes(&[first[0], 0, second[0]]));
    world.variable("buckets", chained, &bytes(&[array, 3, 3]));
}

const LINKED_VIEWS: &str = "microscope-views 1
view c list {
    show sequence(count) for x in list(head, n => n->next) => x->value
}
view c tree {
    show map(count) for x in inorder(root, n => n->left, n => n->right) => x->key : x->value
}
view c table {
    show map(n) for i in range(cap) if slots[i].used != 0 => slots[i].key : slots[i].value
}
view c chained {
    show sequence(n) for b in range(nbuckets) for x in list(buckets[b], p => p->next) => x->value
}
";

fn paged(world: &mut World, views: &ViewSet, name: &str, size: u64) -> Vec<String> {
    let bound = bound(world, views, name);
    let this = place(world, name);
    let mut checkpoints = Checkpoints::default();
    let presented = present(&bound, world, this.clone(), &mut checkpoints).expect("presents");
    let count = presented
        .count
        .map_or(0, microscope_core::PresentedCount::known);
    let mut elements = Vec::new();
    let mut offset = 0;

    while offset < count {
        let page = children(
            &bound,
            world,
            this.clone(),
            count,
            offset,
            size,
            &mut checkpoints,
        )
        .expect("a page");
        elements.extend(
            page.iter()
                .filter(|child| matches!(child, Child::Element(..) | Child::Entry(..)))
                .map(rendered),
        );
        offset += size;
    }

    elements
}

#[test]
fn a_list_without_a_count_is_counted_as_far_as_the_budget_allows() {
    let mut world = world();
    let views = set("microscope-views 1
view c list {
    show sequence(_) for x in list(head, n => n->next) => x->value
}
");
    assert_eq!(
        summary(&mut world, &views, "long"),
        "len=1000 [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, …]"
    );
    world.work = Some(400);
    let shown = presented(&mut world, &views, "long").expect("presents");
    let Some(microscope_core::PresentedCount::AtLeast(count)) = shown.count else {
        panic!("{:?}", shown.count);
    };

    assert!((16..1000).contains(&count), "{count}");
    assert!(
        shown.summary.starts_with(&format!("len>={count} [0, 1, 2")),
        "{}",
        shown.summary
    );
}

#[test]
fn scans_resume_from_checkpoints_and_page_alike_in_any_size() {
    let mut world = world();
    let views = set(LINKED_VIEWS);
    let bound = bound(&world, &views, "long");
    let this = place(&world, "long");
    let mut fresh = Checkpoints::default();
    world.reads.clear();
    let page =
        children(&bound, &mut world, this.clone(), 1000, 900, 4, &mut fresh).expect("a page");
    assert!(
        matches!(page.first(), Some(Child::Element(900, _))),
        "{page:?}"
    );
    let from_start = world.reads.len();
    world.reads.clear();
    let page = children(&bound, &mut world, this, 1000, 904, 4, &mut fresh).expect("a page");
    assert!(
        matches!(page.first(), Some(Child::Element(904, _))),
        "{page:?}"
    );
    let resumed = world.reads.len();
    assert!(
        resumed * 4 < from_start,
        "{resumed} reads resumed, {from_start} from the start"
    );

    for (name, size) in [("long", 7), ("balanced", 1), ("sparse", 1), ("buckets", 2)] {
        assert_eq!(
            paged(&mut world, &views, name, size),
            paged(&mut world, &views, name, 300),
            "{name}"
        );
    }
}

#[test]
fn too_little_work_never_makes_a_presentation_wrong() {
    let views = ViewSet::new([("test.views", VIEWS), ("linked.views", LINKED_VIEWS)]);
    for name in ["v", "three", "balanced", "sparse", "buckets"] {
        let mut unlimited = world();
        unlimited.work = Some(100_000);
        let full = summary(&mut unlimited, &views, name);
        let used = 100_000 - unlimited.work.expect("limited");

        for budget in 0..used {
            let mut limited = world();
            limited.work = Some(budget);
            let limited = summary(&mut limited, &views, name);
            assert!(
                limited == full || limited.contains("limit") || limited.contains("<unavailable>"),
                "{name}: {budget} of {used} units gave `{limited}`"
            );
        }
    }
}

#[test]
fn an_element_a_scan_reaches_is_a_place() {
    let mut world = world();
    let bound = bound(&world, &set(LINKED_VIEWS), "three");
    let this = place(&world, "three");
    let mut checkpoints = Checkpoints::default();
    let second = super::run::element_place(&bound, &mut world, this.clone(), 1, &mut checkpoints)
        .expect("a place");
    assert!(
        matches!(
            microscope_expr::eval::target::Machine::load(&mut world, &second),
            Ok(VariableValue::Scalar(microscope_core::ScalarValue::Signed(
                2
            )))
        ),
        "{second:?}"
    );
    let past = super::run::element_place(&bound, &mut world, this, 3, &mut checkpoints);
    assert!(
        matches!(
            &past,
            Err(Failure::Problem(microscope_core::ViewProblem::Unavailable(
                microscope_core::VariableUnavailableReason::IndexOutOfBounds {
                    index: 3,
                    lower_bound: 0,
                    count: 3
                }
            )))
        ),
        "{past:?}"
    );
}

#[test]
fn types_are_constructed_from_arguments_and_layouts_named() {
    let mut world = World::new();
    let int = world.base("int", E::Signed, 4);
    let long = world.base("long", E::Signed, 8);
    let node = |world: &mut World, element, name: &str, size| {
        let node = world.record(name, size, &[("next", element, 0), ("value", element, 8)]);
        world.identify(
            node,
            SourceLanguage::Cpp,
            &["lib"],
            "node_of",
            vec![TypeArgument::Type(element)],
        );
        node
    };

    let int_node = node(&mut world, int, "node_of<int>", 12);
    let _long_node = node(&mut world, long, "node_of<long int>", 16);

    let copy = node(&mut world, int, "node_of<int>", 12);
    let holder = world.record("holder<int>", 8, &[("first", int, 0), ("second", int, 4)]);
    world.identify(
        holder,
        SourceLanguage::Cpp,
        &["lib"],
        "holder",
        vec![TypeArgument::Type(int)],
    );
    let header = world.record("holder<int>.Header", 4, &[("size", int, 0)]);
    world.variable("h", holder, &ints([3, 4]));
    let _ = (int_node, copy, header);

    let views = |body: &str| {
        ViewSet::new([(
            "test.views",
            format!("microscope-views 1\nview c++ lib::holder<T> {{\n{body}\n}}\n").as_str(),
        )])
    };

    let shown = |world: &mut World, body: &str| {
        let views = views(body);
        assert!(views.errors().is_empty(), "{:?}", views.errors());
        summary(world, &views, "h")
    };

    assert_eq!(
        shown(
            &mut world,
            "    type Node = lib::node_of<T>\n    show value(sizeof(Node) + offsetof(Node, value))"
        ),
        "20"
    );
    assert_eq!(
        shown(
            &mut world,
            "    type Header = typeof(self).Header\n    show value(sizeof(Header))"
        ),
        "4"
    );

    world.base("char", E::SignedCharacter, 1);

    for (body, reason) in [
        (
            "    type Node = lib::node_of<U>\n    show empty(\"\")",
            "`U` is neither an argument the pattern captured nor a type the view names",
        ),
        (
            "    type Node = lib::node_of<_>\n    show empty(\"\")",
            "names several types",
        ),
        (
            "    type Node = lib::node_of<char>\n    show empty(\"\")",
            "no type is `lib::node_of<char>`",
        ),
        (
            "    type Node = lib::node_of<T>\n    show value(offsetof(Node, third))",
            "has no member `third` of its own",
        ),
        (
            "    type Missing = typeof(self).Missing\n    show empty(\"\")",
            "declares no type `Missing`",
        ),
    ] {
        let views = views(body);
        let choice = choose(&views, holder, &world);
        let rejection = choice
            .candidates
            .first()
            .and_then(|candidate| candidate.rejection.as_ref())
            .unwrap_or_else(|| panic!("`{body}` bound"));
        assert!(
            rejection.to_string().contains(reason),
            "`{body}`: {rejection}"
        );
    }
}

#[test]
fn types_are_constructed_from_the_arguments_of_a_function_at_run_time() {
    let mut world = World::new();
    let int = world.base("int", E::Signed, 4);
    let long = world.base("long int", E::Signed, 8);
    for (element, name, size) in [(int, "node_of<int>", 12), (long, "node_of<long int>", 16)] {
        let node = world.record(name, size, &[("next", element, 0), ("value", element, 8)]);
        world.identify(
            node,
            SourceLanguage::Cpp,
            &["lib"],
            "node_of",
            vec![TypeArgument::Type(element)],
        );
    }

    let holder = world.record("holder<int>", 8, &[("first", int, 0), ("second", int, 4)]);
    world.identify(
        holder,
        SourceLanguage::Cpp,
        &["lib"],
        "holder",
        vec![TypeArgument::Type(int)],
    );
    world.variable("h", holder, &ints([3, 4]));
    world.function(0x7000, &[("T", long)]);
    world.function(0x7100, &[("T", holder)]);
    let found = |world: &mut World, code: &str| {
        let views = ViewSet::new([(
            "test.views",
            format!(
                "microscope-views 1\nview c++ lib::holder<T> {{\n    show dynamic(&first, lib::node_of<T> of {code})\n}}\n"
            )
            .as_str(),
        )]);
        assert!(views.errors().is_empty(), "{:?}", views.errors());

        presented(world, &views, "h").map(|presented| {
            presented
                .inner
                .and_then(|inner| inner.type_info)
                .map(|info| info.name.to_string())
                .unwrap_or_default()
        })
    };

    assert_eq!(
        found(&mut world, "0x7000"),
        Ok("node_of<long int>".to_owned())
    );
    for (code, problem) in [
        (
            "0x7100",
            "no type is `lib::node_of<T>` of the function at 0x7100",
        ),
        (
            "0x7200",
            "no function the debug information describes has its code at 0x7200",
        ),
    ] {
        let failure = found(&mut world, code).expect_err(code);
        assert!(failure.contains(problem), "{code}: {failure}");
    }
}

#[test]
fn generators_and_maps_parse_with_their_errors_where_they_are() {
    let file = syntax::parse(
        "ok.views",
        "microscope-views 1
view c a {
    show map(n)
        for x in inorder(root, n => n->left, n => n->right)
            if x->key != 0
        for y in list(x->chain, p => p->next) if y != 0
        => x->flag ? x->key : -1 : std::max::value
}
",
    );
    assert!(file.errors.is_empty(), "{:?}", file.errors);
    let syntax::Statement::Show(syntax::Shape::Map {
        clauses,
        key,
        value,
        ..
    }) = &file.views[0].statements[0]
    else {
        panic!("a map");
    };

    assert_eq!(clauses.len(), 2);
    assert!(matches!(
        clauses[0].items.as_slice(),
        [syntax::Item::Filter(_)]
    ));
    assert_eq!(key.text(), "x->flag ? x->key : -1");
    assert_eq!(value.text(), "std::max::value");

    for (body, error) in [
        (
            "show map(n) for i in range(n) => i",
            "expected `:` between the entry's key and value",
        ),
        (
            "show sequence(n) => i",
            "expected `for` and a generator after the count",
        ),
        (
            "show sequence(n) for i in tree(r) => i",
            "expected a generator",
        ),
        (
            "show sequence(n) for a in range(1) for b in range(1) for c in range(1) for d in range(1) for e in range(1) => a",
            "generators may nest at most 4 deep",
        ),
        (
            "show sequence(n) for x in list(h, => x) => x",
            "expected the node's name",
        ),
    ] {
        let messages = errors(&format!(
            "microscope-views 1\nview c a {{\n    {body}\n}}\n"
        ));
        assert!(
            messages.iter().any(|message| message.contains(error)),
            "`{body}`: {messages:?}"
        );
    }
}

#[test]
fn a_page_keeps_its_elements_when_the_budget_ends_between_them() {
    let mut world = world();
    let mut slots = Vec::new();
    for index in 0..200 {
        let used = i32::from(index % 50 == 0);
        slots.extend_from_slice(&ints([used, index, index * 10]));
    }

    let slots = world.allocate(&slots);
    world.variable("wide", world.type_of("sparse"), &bytes(&[slots, 200, 4]));
    let views = set(LINKED_VIEWS);
    let bound = bound(&world, &views, "wide");
    let this = place(&world, "wide");
    world.work = Some(300);
    let page = children(
        &bound,
        &mut world,
        this,
        4,
        0,
        4,
        &mut Checkpoints::default(),
    );
    let Ok(page) = page else {
        panic!("{page:?}");
    };

    assert!(
        matches!(page.as_slice(), [Child::Entry(0, ..), ..] if page.len() < 4),
        "{page:?}"
    );

    world.work = Some(150);
    assert_eq!(
        summary(&mut world, &views, "wide"),
        "len=4 {0: 0, <unavailable>, …}"
    );
}

#[test]
fn a_cycle_behind_a_checkpoint_is_still_found() {
    let mut world = world();
    let mut links = (1..300).map(Some).collect::<Vec<_>>();
    links.push(Some(10));
    let values = (0..300).collect::<Vec<_>>();
    let looped = nodes(&mut world, &values, &links);
    world.variable(
        "long_loop",
        world.type_of("long"),
        &bytes(&[looped[0], 100_000]),
    );
    let bound = bound(&world, &set(LINKED_VIEWS), "long_loop");
    let this = place(&world, "long_loop");
    let mut checkpoints = Checkpoints::default();
    let first = children(
        &bound,
        &mut world,
        this.clone(),
        100_000,
        0,
        260,
        &mut checkpoints,
    );
    assert!(matches!(&first, Ok(page) if page.len() == 260), "{first:?}");
    let mut offset = 260;

    let found = loop {
        assert!(offset < 5_000, "no cycle found by element {offset}");
        match children(
            &bound,
            &mut world,
            this.clone(),
            100_000,
            offset,
            200,
            &mut checkpoints,
        ) {
            Ok(_) => offset += 200,
            Err(Failure::Problem(problem)) => break problem,
            Err(Failure::Debugger(error)) => panic!("{error}"),
        }
    };

    assert!(
        matches!(found, microscope_core::ViewProblem::Cycle { at } if at > 300),
        "{found:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies both Linux and Darwin std::sync::Mutex and std::time::Instant view schemas in one matrix"
)]
fn rust_std_mutex_and_instant_bind_macos_and_linux_layouts() {
    let mut world = World::new();
    let i32_ty = world.base("i32", E::Signed, 4);
    let i64_ty = world.base("i64", E::Signed, 8);
    let u32_ty = world.base("u32", E::Unsigned, 4);
    let u64_ty = world.base("u64", E::Unsigned, 8);
    let u8_ty = world.base("u8", E::Unsigned, 1);
    let u8_ptr = world.pointer(Some(u8_ty));

    let unsafe_i32 = world.record("UnsafeCell<i32>", 4, &[("value", i32_ty, 0)]);
    let poison_bool = world.record("AtomicBool", 1, &[("v", u8_ty, 0)]);
    let poison_flag = world.record("Flag", 1, &[("failed", poison_bool, 0)]);

    // Darwin `std::sync::Mutex<i32>`: `inner.pal` is an `OnceBox<pthread_mutex_t>` pointer,
    // with the 8-byte owner thread-id word at `+ 24` inside the 64-byte `pthread_mutex_t`.
    let once_box = world.record("OnceBox<pthread_mutex_t>", 8, &[("ptr", u8_ptr, 0)]);
    let darwin_pal = world.record("pthread::Mutex", 8, &[("pal", once_box, 0)]);
    let darwin_mutex = world.record(
        "std::sync::poison::mutex::Mutex<i32>",
        16,
        &[
            ("inner", darwin_pal, 0),
            ("poison", poison_flag, 8),
            ("data", unsafe_i32, 12),
        ],
    );
    world.identify(
        darwin_mutex,
        SourceLanguage::Rust,
        &["std", "sync", "poison", "mutex"],
        "Mutex",
        vec![TypeArgument::Type(i32_ty)],
    );

    let unlocked_box = world.allocate(&bytes(&[0; 8]));
    let mut locked_words = [0_u64; 8];
    locked_words[3] = 0x1234_5678; // +24 bytes: owner tid
    let locked_box = world.allocate(&bytes(&locked_words));

    let make_darwin_mutex = |pal_ptr: u64, val: i32| {
        let mut raw = vec![0_u8; 16];
        raw[..8].copy_from_slice(&pal_ptr.to_le_bytes());
        raw[12..16].copy_from_slice(&val.to_le_bytes());
        raw
    };
    world.variable("uninit_mtx", darwin_mutex, &make_darwin_mutex(0, 9));
    world.variable(
        "unlocked_mtx",
        darwin_mutex,
        &make_darwin_mutex(unlocked_box, 11),
    );
    world.variable(
        "locked_mtx",
        darwin_mutex,
        &make_darwin_mutex(locked_box, 13),
    );

    // Darwin `std::time::Instant { t: u64 }` and Linux `Instant(Timespec { tv_sec, tv_nsec })`.
    let darwin_instant = world.record("std::time::Instant", 8, &[("t", u64_ty, 0)]);
    world.identify(
        darwin_instant,
        SourceLanguage::Rust,
        &["std", "time"],
        "Instant",
        Vec::new(),
    );
    world.variable("darwin_uptime", darwin_instant, &bytes(&[5_000_000_000]));

    let timespec = world.record(
        "Timespec",
        16,
        &[("tv_sec", i64_ty, 0), ("tv_nsec", u32_ty, 8)],
    );
    let linux_instant = world.record("std::time::Instant", 16, &[("__0", timespec, 0)]);
    world.identify(
        linux_instant,
        SourceLanguage::Rust,
        &["std", "time"],
        "Instant",
        Vec::new(),
    );
    world.variable("linux_uptime", linux_instant, &bytes(&[5, 0]));

    let built_in = ViewSet::built_in();
    assert_eq!(summary(&mut world, &built_in, "uninit_mtx"), "9");
    assert_eq!(summary(&mut world, &built_in, "unlocked_mtx"), "11");
    assert_eq!(summary(&mut world, &built_in, "locked_mtx"), "13");

    for (var, expected_locked) in [
        ("uninit_mtx", "locked = false"),
        ("unlocked_mtx", "locked = false"),
        ("locked_mtx", "locked = true"),
    ] {
        let bound_mtx = bound(&world, &built_in, var);
        let this = place(&world, var);
        let kids: Vec<String> = children(
            &bound_mtx,
            &mut world,
            this,
            0,
            0,
            10,
            &mut Checkpoints::default(),
        )
        .expect("mutex children")
        .iter()
        .map(rendered)
        .collect();
        assert!(
            kids.iter().any(|c| c == expected_locked),
            "{var}: expected `{expected_locked}` in {kids:?}"
        );
    }

    assert_eq!(summary(&mut world, &built_in, "darwin_uptime"), "5s");
    assert_eq!(summary(&mut world, &built_in, "linux_uptime"), "5s");
}

#[test]
fn visualize_inputs_accept_array_slices_and_report_bounds_errors() {
    let mut world = World::new();
    let i32_ty = world.base("int", E::Signed, 4);
    let arr_ty = world.array(i32_ty, &[5]);
    let box_ty = world.record(
        "Buf",
        28,
        &[
            ("items", arr_ty, 0),
            ("count", i32_ty, 20),
            ("start", i32_ty, 24),
        ],
    );
    world.identify(box_ty, SourceLanguage::Cpp, &[], "Buf", Vec::new());

    let make = |count: i32, start: i32| {
        let mut raw = ints([10, 20, 30, 40, 50]);
        raw.extend_from_slice(&count.to_le_bytes());
        raw.extend_from_slice(&start.to_le_bytes());
        raw
    };
    world.variable("normal", box_ty, &make(3, 1));
    world.variable("empty", box_ty, &make(0, 0));
    world.variable("over", box_ty, &make(9, 0));
    world.variable("neg", box_ty, &make(-2, 0));

    let src = "\
microscope-views 1
extend c++ Buf {
    visualize \"line-plot\" {
        dotdot = items[0..count]
        prefix = items[:count]
        suffix = items[start:]
        mid = items[start..count]
    }
}
";
    let views = ViewSet::new([("buf.views", src)]);
    assert!(views.errors().is_empty(), "{:?}", views.errors());

    let eval = |world: &mut World, var: &str| {
        let bound = bound(world, &views, var);
        let this = place(world, var);
        super::run::inputs(&bound, 0, world, this).expect("inputs")
    };

    let normal = eval(&mut world, "normal");
    assert_eq!(normal.len(), 4);
    for (idx, (want_name, want_start, want_count, want_path)) in [
        ("dotdot", 0_u64, 3_u64, Some("items")),
        ("prefix", 0, 3, Some("items")),
        ("suffix", 1, 4, Some("items")),
        ("mid", 1, 2, Some("items")),
    ]
    .into_iter()
    .enumerate()
    {
        let (name, input, path) = &normal[idx];
        assert_eq!(name.as_ref(), want_name);
        assert_eq!(path.as_deref(), want_path);
        match input {
            super::run::Input::Range { start, count, .. } => {
                assert_eq!((*start, *count), (want_start, want_count), "{want_name}");
            }
            other => panic!("{want_name}: expected Range, got {other:?}"),
        }
    }

    let empty = eval(&mut world, "empty");
    match &empty[0].1 {
        super::run::Input::Range { start, count, .. } => assert_eq!((*start, *count), (0, 0)),
        other => panic!("empty: expected Range, got {other:?}"),
    }

    let over = eval(&mut world, "over");
    match &over[0].1 {
        super::run::Input::Problem(msg) => {
            assert!(
                msg.contains('9') && msg.contains('5'),
                "bounds error should name both numbers: {msg}"
            );
        }
        other => panic!("over: expected Problem, got {other:?}"),
    }

    let neg = eval(&mut world, "neg");
    match &neg[0].1 {
        super::run::Input::Problem(msg) => {
            assert!(
                msg.contains("-2") && msg.contains('5'),
                "negative bounds error should name both numbers: {msg}"
            );
        }
        other => panic!("neg: expected Problem, got {other:?}"),
    }
}
