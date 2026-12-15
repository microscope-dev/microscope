use microscope::{ExpressionErrorKind, ValueChild, ValueChildRelationship, VariableState};

use crate::expressions::{Outcome, all_children, local, outcome};
use crate::locals::{Stop, presented, reported_locals};
use crate::session::{PythonSession, VERSIONS};

const LONG_QUEUE: &str = "deque([-1, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, \
    24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, \
    47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 0, 1, 2, 3, 4, 5, 6, 7, 8])";

const EXPECTED_LOCALS: &[(&str, &str)] = &[
    ("queue", "deque([1, 'two', None])"),
    ("bounded", "deque([0, 1, 2], maxlen=5)"),
    ("empty_queue", "deque([])"),
    ("long_queue", LONG_QUEUE),
    ("nested_queue", "deque([[1, 2], deque([3])])"),
    ("queue_sub", "Queue([1, 2])"),
    (
        "grouped",
        "defaultdict(<class 'list'>, {'a': [1], 'b': []})",
    ),
    ("no_factory", "defaultdict(None, {})"),
    ("ordered", "OrderedDict({'c': 3, 'a': 1, 'd': 4})"),
    ("empty_ordered", "OrderedDict()"),
    ("ordered_sub", "Ordered({'x': 1})"),
    ("day", "datetime.date(2024, 2, 29)"),
    ("clock", "datetime.time(13, 5)"),
    ("precise_clock", "datetime.time(1, 2, 3, 456789)"),
    (
        "zoned_clock",
        "datetime.time(1, 2, tzinfo=datetime.timezone.utc, fold=1)",
    ),
    ("moment", "datetime.datetime(2024, 1, 2, 3, 4, 5, 6)"),
    (
        "est",
        "datetime.timezone(datetime.timedelta(days=-1, seconds=68400), 'EST')",
    ),
    (
        "zoned",
        "datetime.datetime(2024, 1, 2, 3, 4, fold=1, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400), 'EST'))",
    ),
    (
        "utc_moment",
        "datetime.datetime(2000, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)",
    ),
    ("stamp", "Stamp(2024, 1, 1, 0, 0, 30)"),
    ("span", "datetime.timedelta(days=-1, seconds=5)"),
    ("no_span", "datetime.timedelta(0)"),
    ("tiny_span", "datetime.timedelta(microseconds=7)"),
    ("utc", "datetime.timezone.utc"),
    (
        "india",
        "datetime.timezone(datetime.timedelta(seconds=19800))",
    ),
    ("named_utc", "datetime.timezone(datetime.timedelta(0), 'Z')"),
    ("price", "Decimal('12.50')"),
    ("negative_price", "Decimal('-0.001')"),
    ("small", "Decimal('1E-7')"),
    ("large", "Decimal('1.23E+30')"),
    ("integral", "Decimal('10000000000000000000000001')"),
    ("negative_zero", "Decimal('-0')"),
    ("infinite", "Decimal('-Infinity')"),
    ("not_a_number", "Decimal('NaN')"),
    ("signaling", "Decimal('sNaN12')"),
    ("color", "{name: 'RED', value: 1}"),
    ("green", "{name: 'GREEN', value: 'green'}"),
    ("level", "{name: 'LOW', value: 1}"),
    ("half", "1/2"),
    ("whole", "2"),
    ("negative_third", "-1/3"),
    ("path", "'/tmp/a.txt'"),
    ("home", "'/home'"),
    (
        "mixed",
        "[datetime.date(2024, 2, 29), Decimal('12.50'), OrderedDict({'c': 3, 'a': 1, 'd': 4})]",
    ),
];

enum ExpectedOutcome {
    Value(&'static str),
    Error(ExpressionErrorKind),
}

const CASES: &[(&str, ExpectedOutcome)] = &[
    ("len(queue)", ExpectedOutcome::Value("3")),
    ("queue[0]", ExpectedOutcome::Value("1")),
    ("queue[-1]", ExpectedOutcome::Value("None")),
    (
        "queue[3]",
        ExpectedOutcome::Error(ExpressionErrorKind::Bounds),
    ),
    (
        "queue[\"a\"]",
        ExpectedOutcome::Error(ExpressionErrorKind::Type),
    ),
    ("long_queue[0]", ExpectedOutcome::Value("-1")),
    ("long_queue[1]", ExpectedOutcome::Value("9")),
    ("long_queue[59]", ExpectedOutcome::Value("7")),
    ("long_queue[-1]", ExpectedOutcome::Value("8")),
    ("len(long_queue)", ExpectedOutcome::Value("61")),
    ("nested_queue[1][0]", ExpectedOutcome::Value("3")),
    ("queue_sub[1]", ExpectedOutcome::Value("2")),
    ("len(queue_sub)", ExpectedOutcome::Value("2")),
    ("queue_sub.label", ExpectedOutcome::Value("'q'")),
    ("grouped[\"a\"]", ExpectedOutcome::Value("[1]")),
    ("len(grouped)", ExpectedOutcome::Value("2")),
    ("ordered[\"d\"]", ExpectedOutcome::Value("4")),
    (
        "ordered[\"b\"]",
        ExpectedOutcome::Error(ExpressionErrorKind::MissingKey),
    ),
    ("len(ordered)", ExpectedOutcome::Value("3")),
    ("len(empty_ordered)", ExpectedOutcome::Value("0")),
    ("ordered_sub[\"x\"]", ExpectedOutcome::Value("1")),
    (
        "no_factory[\"zz\"]",
        ExpectedOutcome::Error(ExpressionErrorKind::Unsupported),
    ),
    ("day", ExpectedOutcome::Value("datetime.date(2024, 2, 29)")),
    (
        "zoned",
        ExpectedOutcome::Value(
            "datetime.datetime(2024, 1, 2, 3, 4, fold=1, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400), 'EST'))",
        ),
    ),
    ("price", ExpectedOutcome::Value("Decimal('12.50')")),
    (
        "len(day)",
        ExpectedOutcome::Error(ExpressionErrorKind::Type),
    ),
    (
        "price[0]",
        ExpectedOutcome::Error(ExpressionErrorKind::Type),
    ),
    (
        "day.year",
        ExpectedOutcome::Error(ExpressionErrorKind::Unsupported),
    ),
    (
        "queue.maxlen",
        ExpectedOutcome::Error(ExpressionErrorKind::Unsupported),
    ),
    ("color", ExpectedOutcome::Value("{name: 'RED', value: 1}")),
    ("color._value_", ExpectedOutcome::Value("1")),
    ("half._numerator", ExpectedOutcome::Value("1")),
    (
        "mixed[2]",
        ExpectedOutcome::Value("OrderedDict({'c': 3, 'a': 1, 'd': 4})"),
    ),
];

fn expected_children() -> Vec<(&'static str, Vec<(String, String)>)> {
    let elements = |items: &[&str]| -> Vec<(String, String)> {
        items
            .iter()
            .map(|item| ("-".to_owned(), (*item).to_owned()))
            .collect()
    };
    let entries = |items: &[(&str, &str)]| -> Vec<(String, String)> {
        items
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    };
    let long: Vec<(String, String)> = std::iter::once(-1_i32)
        .chain(9..60)
        .chain(0..9)
        .map(|value| ("-".to_owned(), value.to_string()))
        .collect();
    vec![
        ("queue", elements(&["1", "'two'", "None"])),
        ("bounded", elements(&["0", "1", "2"])),
        ("empty_queue", Vec::new()),
        ("long_queue", long),
        ("nested_queue", elements(&["[1, 2]", "deque([3])"])),
        ("queue_sub", elements(&["1", "2"])),
        ("grouped", entries(&[("'a'", "[1]"), ("'b'", "[]")])),
        ("no_factory", Vec::new()),
        (
            "ordered",
            entries(&[("'c'", "3"), ("'a'", "1"), ("'d'", "4")]),
        ),
        ("empty_ordered", Vec::new()),
        ("ordered_sub", entries(&[("'x'", "1")])),
    ]
}

fn shown_items(children: &[ValueChild]) -> Vec<(String, String)> {
    let text = |state: &VariableState| {
        presented(state).map_or_else(|| format!("{state:?}"), str::to_owned)
    };
    children
        .iter()
        .filter_map(|child| match &child.relationship {
            ValueChildRelationship::Element { .. } => Some(("-".to_owned(), text(&child.state))),
            ValueChildRelationship::Entry { key, .. } => {
                Some((text(&key.state), text(&child.state)))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn each_library_value_is_shown_as_its_own_repr_writes_it() {
    let children = expected_children();
    for interpreter in VERSIONS {
        let mut session = PythonSession::launch(interpreter, "views.py", &[]).await;
        let truth = session.stop_at("parked").await;
        let printer = truth
            .iter()
            .find(|fields| fields[0] == "thread" && fields[3] == "printer")
            .and_then(|fields| fields[1].parse().ok())
            .expect("the printer's thread");
        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        let mut lies = Vec::new();

        let variables = stop.variables(printer, "values").await;
        let locals = reported_locals(&truth);
        let reported = locals
            .get(&(printer, "values".to_owned()))
            .filter(|reported| !reported.is_empty())
            .unwrap_or_else(|| panic!("{}: CPython reported no values frame", stop.context));
        for &(name, expected) in EXPECTED_LOCALS {
            let variable = local(&variables, name, &stop);
            if presented(&variable.state) != Some(expected) {
                lies.push(format!(
                    "{name} is {:?}, expected {expected}",
                    variable.state
                ));
            }
        }
        let (_, impostor_text) = reported
            .iter()
            .find(|(name, _)| name == "impostor")
            .unwrap_or_else(|| panic!("{}: CPython reported no impostor", stop.context));
        let impostor = local(&variables, "impostor", &stop);
        if presented(&impostor.state) != Some(impostor_text.as_str()) {
            lies.push(format!(
                "impostor is {:?}, expected {impostor_text}",
                impostor.state
            ));
        }
        assert_eq!(
            reported.len(),
            EXPECTED_LOCALS.len() + 1,
            "{}: every local in views.py is checked",
            stop.context
        );

        for (name, expected) in &children {
            let variable = local(&variables, name, &stop);
            let shown = shown_items(&all_children(&stop, &variable.state).await);
            if shown != *expected {
                lies.push(format!("{name}: children {shown:?}, expected {expected:?}"));
            }
        }

        let at = stop.frame(printer, "values").await;
        for (expression, expected) in CASES {
            let actual = outcome(&stop, at, expression).await;
            let expected = match expected {
                ExpectedOutcome::Value(text) => Outcome::Value((*text).to_owned()),
                ExpectedOutcome::Error(kind) => Outcome::Error(*kind),
            };
            if actual != expected {
                lies.push(format!(
                    "`{expression}` gave {actual:?}, expected {expected:?}"
                ));
            }
        }

        assert!(lies.is_empty(), "{}:\n{}", stop.context, lies.join("\n"));
        session.shutdown().await;
    }
}
