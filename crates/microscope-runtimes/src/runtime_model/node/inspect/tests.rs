use super::{
    Array, Constructor, Element, ErrorDetails, Inspected, JsString, Key, Kind, Layout, NodeRelease,
    Object, ObjectId, Property, Slot, Value, ValueGraph, inspect,
};
use microscope_core::VirtualAddress;

fn s(text: &str) -> Value {
    Value::String(JsString::from(text))
}

fn units(units: &[u16]) -> Value {
    Value::String(JsString::complete(units.to_vec()))
}

const fn n(value: f64) -> Value {
    Value::Number(value)
}

fn named(name: &str) -> Constructor {
    Constructor::Named(JsString::from(name))
}

fn prop(key: &str, value: Value) -> Property {
    Property {
        key: Key::String(JsString::from(key)),
        slot: Slot::Data(value),
    }
}

fn props(entries: Vec<(&str, Value)>) -> Vec<Property> {
    entries
        .into_iter()
        .map(|(key, value)| prop(key, value))
        .collect()
}

fn release(major: u32) -> NodeRelease {
    let (minor, patch) = match major {
        22 => (23, 4),
        24 => (22, 1),
        26 => (12, 1),
        _ => panic!("no expected release for Node {major}"),
    };
    NodeRelease {
        major,
        minor,
        patch,
    }
}

struct Graph {
    graph: ValueGraph,
    next: u64,
}

impl Graph {
    fn new() -> Self {
        Self {
            graph: ValueGraph::new(),
            next: 0x1000,
        }
    }

    fn add(&mut self, constructor: Constructor, kind: Kind, properties: Vec<Property>) -> Value {
        let id = self.reserve();
        self.fill(id, constructor, kind, properties);
        Value::Object(id)
    }

    fn reserve(&mut self) -> ObjectId {
        self.next += 0x20;
        let object = Object {
            address: VirtualAddress::new(self.next),
            constructor: named("Object"),
            tag: None,
            kind: Kind::Ordinary,
            properties: Vec::new(),
        };
        self.graph.push(object).expect("a row")
    }

    fn fill(
        &mut self,
        id: ObjectId,
        constructor: Constructor,
        kind: Kind,
        properties: Vec<Property>,
    ) {
        let object = self.graph.object_mut(id).expect("a reserved row");
        object.constructor = constructor;
        object.kind = kind;
        object.properties = properties;
    }

    fn plain(&mut self, entries: Vec<(&str, Value)>) -> Value {
        self.add(named("Object"), Kind::Ordinary, props(entries))
    }

    fn array(&mut self, items: Vec<Value>) -> Value {
        let length = u32::try_from(items.len()).expect("a short array");
        let elements = items
            .into_iter()
            .zip(0..)
            .map(|(value, index)| Element {
                index,
                slot: Slot::Data(value),
            })
            .collect();
        let kind = Kind::Array(Array {
            length,
            elements,
            listed_below: length,
        });
        self.add(named("Array"), kind, Vec::new())
    }

    fn array_header(&mut self, constructor: &str, length: u32) -> Value {
        let kind = Kind::Array(Array {
            length,
            elements: Vec::new(),
            listed_below: 0,
        });
        self.add(named(constructor), kind, Vec::new())
    }

    fn error(
        &mut self,
        constructor: Constructor,
        stack: Value,
        name: Value,
        message: Value,
    ) -> Value {
        let details = ErrorDetails {
            stack,
            name,
            message,
            hidden: Vec::new(),
        };
        self.add(constructor, Kind::Error(details), Vec::new())
    }

    fn proxy(&mut self, target: Value) -> Value {
        self.add(named("Object"), Kind::Proxy { target }, Vec::new())
    }

    fn inspect(&self, value: &Value, major: u32) -> Inspected {
        inspect(&self.graph, value, release(major), Layout::Default)
    }

    fn line(&self, value: &Value, node: NodeRelease) -> String {
        inspect(&self.graph, value, node, Layout::Line).text
    }
}

#[test]
fn depth_limit_collapses_deep_containers_and_unreadable_leaves() {
    let mut g = Graph::new();
    let c = g.plain(vec![(
        "d",
        Value::Unreadable("beyond the depth".to_owned()),
    )]);
    let b = g.plain(vec![("c", c)]);
    let a = g.plain(vec![("b", b)]);
    let deep_obj = g.plain(vec![("a", a)]);
    assert_eq!(
        g.inspect(&deep_obj, 26).text,
        "{ a: { b: { c: [Object] } } }"
    );

    let empty_c = g.plain(vec![]);
    let b = g.plain(vec![("c", empty_c)]);
    let a = g.plain(vec![("b", b)]);
    let empty_deep = g.plain(vec![("a", a)]);
    assert_eq!(g.inspect(&empty_deep, 26).text, "{ a: { b: { c: {} } } }");

    let inner = g.array_header("Array", 1);
    let two = g.array(vec![inner]);
    let one = g.array(vec![two]);
    let deep_arr = g.array(vec![one]);
    assert_eq!(g.inspect(&deep_arr, 26).text, "[ [ [ [Array] ] ] ]");
}

#[test]
fn cycles_and_shared_references_print_circular_markers() {
    let mut g = Graph::new();
    let self_ref = g.reserve();
    g.fill(
        self_ref,
        named("Object"),
        Kind::Ordinary,
        props(vec![
            ("x", Value::Object(self_ref)),
            ("y", Value::Object(self_ref)),
        ]),
    );
    assert_eq!(
        g.inspect(&Value::Object(self_ref), 26).text,
        "<ref *1> { x: [Circular *1], y: [Circular *1] }"
    );

    let a = g.reserve();
    let b = g.reserve();
    let (va, vb) = (Value::Object(a), Value::Object(b));
    g.fill(
        a,
        named("Object"),
        Kind::Ordinary,
        props(vec![("name", s("a")), ("b", vb.clone())]),
    );
    g.fill(
        b,
        named("Object"),
        Kind::Ordinary,
        props(vec![
            ("name", s("b")),
            ("a", va.clone()),
            ("self", vb.clone()),
        ]),
    );
    let two = g.plain(vec![("a", va), ("b", vb)]);
    assert_eq!(
        g.inspect(&two, 26).text,
        "{\n  a: <ref *1> {\n    name: 'a',\n    b: <ref *2> { name: 'b', a: [Circular *1], self: [Circular *2] }\n  },\n  b: <ref *2> {\n    name: 'b',\n    a: <ref *1> { name: 'a', b: [Circular *2] },\n    self: [Circular *2]\n  }\n}"
    );

    let sib = g.reserve();
    g.fill(
        sib,
        named("Object"),
        Kind::Ordinary,
        props(vec![("me", Value::Object(sib))]),
    );
    let pair = g.array(vec![Value::Object(sib), Value::Object(sib)]);
    assert_eq!(
        g.inspect(&pair, 26).text,
        "[ <ref *1> { me: [Circular *1] }, <ref *1> { me: [Circular *1] } ]"
    );

    let root = g.reserve();
    let inner = g.plain(vec![("back", Value::Object(root))]);
    let level_b = g.plain(vec![("c", inner)]);
    let level_a = g.plain(vec![("b", level_b)]);
    g.fill(
        root,
        named("Object"),
        Kind::Ordinary,
        props(vec![("a", level_a)]),
    );
    assert_eq!(
        g.inspect(&Value::Object(root), 26).text,
        "{ a: { b: { c: [Object] } } }"
    );
}

#[test]
fn non_utf16_lone_surrogates_and_control_chars_escape_safely() {
    let g = Graph::new();
    assert_eq!(
        g.inspect(&s("\u{0}\u{7f}\u{9f}\u{a0}"), 26).text,
        "'\\x00\\x7F\\x9F\u{a0}'"
    );
    assert_eq!(
        g.inspect(&units(&[0xd800, u16::from(b'x')]), 26).text,
        "'\\ud800x'"
    );
    assert_eq!(
        g.inspect(&units(&[u16::from(b'x'), 0xdc00]), 26).text,
        "'x\\udc00'"
    );
}

#[test]
fn error_edge_cases_handle_missing_non_string_and_recursive_stacks() {
    let mut g = Graph::new();
    let empty = g.error(named("Error"), s(""), s("Error"), s("m"));
    let undef = g.error(named("Error"), Value::Undefined, s("Error"), s("m"));
    let num = g.error(named("Error"), n(5.0), s("Error"), s("x"));
    assert_eq!(g.inspect(&empty, 26).text, "[Error: m]");
    assert_eq!(g.inspect(&undef, 26).text, "[Error: m]");
    assert_eq!(g.inspect(&num, 26).text, "[Error: x\n    5]");

    let mut lines = vec!["    at top (/a.js:1:1)"];
    lines.extend(["    at r (/a.js:2:1)"; 12]);
    lines.push("    at main (/a.js:4:1)");
    let recursive = g.error(
        named("Error"),
        s(&format!("Error: deep\n{}", lines.join("\n"))),
        s("Error"),
        s("x"),
    );
    assert_eq!(
        g.inspect(&recursive, 26).text,
        "Error: deep\n    at top (/a.js:1:1)\n    at r (/a.js:2:1)\n    ... collapsed 11 duplicate lines matching above 1 lines 11 times...\n    at main (/a.js:4:1)"
    );
}

#[test]
fn a_proxy_of_a_proxy_is_unsupported_before_node_26() {
    let mut graph = Graph::new();
    let target = graph.plain(vec![("a", n(1.0))]);
    let inner = graph.proxy(target);
    let outer = graph.proxy(inner);
    for major in [22, 24] {
        let text = graph.inspect(&outer, major).text;
        assert_eq!(
            text,
            format!("<unsupported: a proxy of a proxy, whose traps Node {major} runs>")
        );
    }
    assert_eq!(graph.inspect(&outer, 26).text, "Proxy(Proxy({ a: 1 }))");
}

#[test]
fn a_string_past_ten_thousand_units_says_how_many_more() {
    let graph = Graph::new();
    let external = Value::String(JsString::new(vec![u16::from(b'x'); 10_000], 1_100_000));
    let expected = format!("'{}'... 1090000 more characters", "x".repeat(10_000));
    assert_eq!(graph.inspect(&external, 26).text, expected);
}

#[test]
fn what_the_reader_could_not_read_prints_visibly() {
    let mut graph = Graph::new();
    let short = Value::String(JsString::new(vec![u16::from(b'a'); 3], 20));
    let value = graph.plain(vec![
        ("gone", Value::Unreadable("unmapped memory".to_owned())),
        ("short", short),
    ]);
    assert_eq!(
        graph.inspect(&value, 26).text,
        "{\n  gone: <unreadable: unmapped memory>,\n  short: <unreadable: a string whose first units were not read>\n}"
    );

    let unlisted = graph.add(
        named("Array"),
        Kind::Array(Array {
            length: 5,
            elements: vec![Element {
                index: 0,
                slot: Slot::Data(n(1.0)),
            }],
            listed_below: 2,
        }),
        vec![],
    );
    assert_eq!(
        graph.inspect(&unlisted, 26).text,
        "[ 1, <1 empty item>, <unreadable: the elements from index 2 on> ]"
    );
}

#[test]
fn line_layout_handles_error_indentation_cycles_and_array_truncation() {
    const STACK: &str = "RangeError: inner\n    at f (x.js:1:2)\n    at g (x.js:3:4)";
    let mut g = Graph::new();

    let error = g.error(named("RangeError"), s(STACK), s("RangeError"), s("inner"));
    let obj = g.plain(vec![("a", error), ("b", n(2.0))]);
    let stack = STACK.replace('\n', "\n   ");
    assert_eq!(
        g.line(
            &obj,
            NodeRelease {
                major: 24,
                minor: 20,
                patch: 0
            }
        ),
        format!("{{ a: {stack}, b: 2 }}")
    );
    assert_eq!(
        g.line(&obj, release(24)),
        format!("{{ a: {stack},\n  b: 2 }}")
    );

    let id = g.reserve();
    g.fill(
        id,
        named("Object"),
        Kind::Ordinary,
        props(vec![("n", n(1.0)), ("self", Value::Object(id))]),
    );
    assert_eq!(
        g.line(&Value::Object(id), release(26)),
        "<ref *1> { n: 1, self: [Circular *1] }"
    );

    let items: Vec<Value> = (0..120).map(|i| n(f64::from(i))).collect();
    let long_arr = g.array(items);
    let shown: Vec<String> = (0..100).map(|i| i.to_string()).collect();
    assert_eq!(
        g.line(&long_arr, release(26)),
        format!("[ {}, ... 20 more items ]", shown.join(", "))
    );
}
