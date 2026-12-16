use microscope_engine::{BreakpointId, BreakpointSpec, WatchpointId, WatchpointSpec};

use super::parse::*;
use super::*;
use proptest::prelude::*;

fn spec(command: Command) -> &'static CommandSpec {
    COMMANDS
        .iter()
        .find(|spec| spec.command == command)
        .expect("registered command")
}

#[test]
fn command_names_are_unique_and_each_usage_begins_with_its_name() {
    let mut names = std::collections::BTreeSet::new();

    for command in COMMANDS {
        for name in std::iter::once(command.name).chain(aliases(command)) {
            assert!(names.insert(name), "duplicate command name {name}");
            assert_eq!(
                command_named(name).map(|found| found.name),
                Some(command.name)
            );
        }

        assert!(
            command
                .usage
                .strip_prefix(command.name)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(' ')),
            "usage must begin with command name: {}",
            command.usage
        );
    }
}

#[test]
fn break_options_end_at_option_words_outside_strings_and_brackets() {
    let spec = spec(Command::Break);
    let parsed = parse_break(
        r#"parse.c:12 if name == "log" && (a log b) hits >=2 log "said \"{name}\"""#,
        spec,
    )
    .expect("parses");
    assert_eq!(
        parsed,
        BreakLine {
            location: Some("parse.c:12".into()),
            condition: Some(r#"name == "log" && (a log b)"#),
            hits: Some(">=2"),
            log: Some(r#"said "{name}""#.to_owned()),
            disabled: false,
        }
    );
    assert_eq!(
        parse_break("counted ==3", spec).expect("parses").hits,
        Some("==3")
    );
    assert_eq!(parse_break("if x", spec).expect("parses").location, None);
    assert!(parse_break("f if x if y", spec).is_err());
    assert!(parse_break("f g h", spec).is_err());
    assert!(parse_break(r#"f log "open"#, spec).is_err());
}

#[test]
fn addresses_require_a_hexadecimal_prefix() {
    let parse = |argument| parse_breakpoint_location(argument).ok().flatten();
    assert_eq!(
        parse("0x10").expect("address"),
        BreakpointSpec::Address(VirtualAddress::new(0x10))
    );

    for name in ["add", "face", "f", "42"] {
        assert_eq!(
            parse(name).expect("function"),
            BreakpointSpec::Function(name.to_owned())
        );
    }

    assert!(parse("0xzz").is_none());
    assert!(matches!(
        parse("main.c:12").expect("source"),
        BreakpointSpec::Source { line, .. } if line.get() == 12
    ));
    assert!(matches!(
        parse("main.c:helper").expect("file function"),
        BreakpointSpec::FileFunction { function, .. } if function == "helper"
    ));
    assert!(parse("main.c:0").is_none());
    assert!(parse(":12").is_none());

    assert_eq!(
        parse("ns::Type::run").expect("qualified function"),
        BreakpointSpec::Function("ns::Type::run".to_owned())
    );
    assert!(matches!(
        parse("main.cpp:ns::run").expect("qualified file function"),
        BreakpointSpec::FileFunction { path, function }
            if path == std::path::Path::new("main.cpp") && function == "ns::run"
    ));

    for (location, python) in [
        ("app.py:12", true),
        ("pkg/app.py:12", true),
        ("py:main", true),
        ("py:Shape.area", true),
        ("py::run", false),
        ("main", false),
        ("main.c:12", false),
        ("app.pyc:12", false),
        ("0x10", false),
    ] {
        let spec = parse(location).expect("a location");
        assert_eq!(is_python(&spec), python, "{location}");
    }

    for (location, javascript) in [
        ("app.ts:3", true),
        ("js:handler", true),
        ("js::run", false),
        ("py:main", false),
    ] {
        let spec = parse(location).expect("a location");
        assert_eq!(is_javascript(&spec), javascript, "{location}");
    }

    for name in [
        "py:main",
        "py:Shape.area",
        "py:outer.<locals>.area",
        "py:",
        "js:handler",
    ] {
        assert_eq!(
            parse(name).expect("Python function"),
            BreakpointSpec::Function(name.to_owned())
        );
    }

    assert_eq!(
        parse("py::run").expect("native function"),
        BreakpointSpec::Function("py::run".to_owned())
    );
    assert!(matches!(
        parse("py.py:12").expect("source"),
        BreakpointSpec::Source { line, .. } if line.get() == 12
    ));
}

#[test]
fn watch_locations_need_a_prefix_and_leave_qualified_names_to_expressions() {
    let spec = spec(Command::Watch);
    assert_eq!(
        parse_watch_location("0x10:8", spec).expect("location"),
        Some(WatchpointSpec::Location {
            address: VirtualAddress::new(0x10),
            byte_size: 8
        })
    );
    for expression in ["counter", "one.c::duplicate", "ns::value"] {
        assert_eq!(parse_watch_location(expression, spec).expect("name"), None);
    }

    for invalid in ["0x10:", "0x10", "0x10:-1", "0xzz:8", "0x10:many"] {
        assert!(parse_watch_location(invalid, spec).is_err(), "{invalid}");
    }
}

#[test]
fn memory_byte_counts_are_bounded_and_accept_decimal_or_hexadecimal() {
    let spec = spec(Command::Examine);
    assert_eq!(
        parse_memory_byte_count(None, spec).expect("default count"),
        DEFAULT_HEX_DUMP_BYTES
    );
    assert_eq!(
        parse_memory_byte_count(Some("128"), spec).expect("decimal"),
        128
    );
    assert_eq!(
        parse_memory_byte_count(Some("0x80"), spec).expect("hex"),
        128
    );
    for count in ["0", "0x0", "8193", "0x2001", "invalid"] {
        assert!(
            parse_memory_byte_count(Some(count), spec).is_err(),
            "accepted invalid byte count {count:?}"
        );
    }
}

fn id() -> impl Strategy<Value = u64> {
    prop_oneof![
        prop::sample::select(vec![0, 1, 2, 3, 4, 5, u64::MAX - 2, u64::MAX - 1, u64::MAX]),
        any::<u64>(),
    ]
}

#[derive(Debug, Clone)]
struct Word {
    watch: bool,
    first: u64,
    last: u64,
    range: bool,
}

impl Word {
    fn text(&self) -> String {
        let mark = if self.watch { "w" } else { "" };
        if self.range {
            format!("{mark}{}-{}", self.first, self.last)
        } else {
            format!("{mark}{}", self.first)
        }
    }
}

fn expected_ids(
    words: &[Word],
    watches: bool,
    known: &std::collections::BTreeSet<CountedId>,
) -> Result<Vec<CountedId>, String> {
    let words = words
        .iter()
        .map(|word| {
            let last = if word.range { word.last } else { word.first };
            if word.first > last {
                return Err(format!("range {} is empty", word.text()));
            }

            let id = |id| {
                if word.watch || watches {
                    CountedId::Watchpoint(WatchpointId::new(id))
                } else {
                    CountedId::Breakpoint(BreakpointId::new(id))
                }
            };
            Ok((id(word.first), id(last)))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut ids = Vec::new();
    for (first, last) in words {
        let mut next = Some(first);
        for &id in known.range(first..=last) {
            if Some(id) != next {
                break;
            }

            if !ids.contains(&id) {
                ids.push(id);
            }

            next = match id {
                CountedId::Breakpoint(id) => id
                    .get()
                    .checked_add(1)
                    .map(|id| CountedId::Breakpoint(BreakpointId::new(id))),
                CountedId::Watchpoint(id) => id
                    .get()
                    .checked_add(1)
                    .map(|id| CountedId::Watchpoint(WatchpointId::new(id))),
            };
        }

        if let Some(missing) = next.filter(|&next| next <= last) {
            return Err(format!(
                "{} was not found",
                missing.describe(Renderer::new(false))
            ));
        }
    }

    Ok(ids)
}

proptest! {
    #![proptest_config(ProptestConfig {
        fork: true,
        timeout: 5_000,
        ..ProptestConfig::default()
    })]

    /// `delete` and the commands like it accept ids exactly when each
    /// exists, and otherwise name the first that does not.
    #[test]
    fn id_ranges_name_the_first_missing_id(
        known in prop::collection::btree_set((any::<bool>(), id()), 0..8),
        words in prop::collection::vec(
            (any::<bool>(), id(), id(), any::<bool>())
                .prop_map(|(watch, first, last, range)| Word { watch, first, last, range }),
            1..4,
        ),
        watches in any::<bool>(),
    ) {
        let known = known
            .into_iter()
            .map(|(watch, id)| if watch {
                CountedId::Watchpoint(WatchpointId::new(id))
            } else {
                CountedId::Breakpoint(BreakpointId::new(id))
            })
            .collect();
        let texts = words.iter().map(Word::text).collect::<Vec<_>>();
        let texts = texts.iter().map(String::as_str).collect::<Vec<_>>();

        let ids = known_ids(&texts, watches, &known, spec(Command::Delete))
            .map(Option::unwrap_or_default)
            .map_err(|error| error.to_string());
        prop_assert_eq!(ids, expected_ids(&words, watches, &known));
    }
}

#[test]
fn a_wide_range_of_ids_is_parsed_at_once() {
    let (sender, receiver) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let _ = sender.send(
            parse_ids(&["1-4000000000"], false, 1, spec(Command::Delete))
                .map(|ids| ids.map_or(0, |ids| ids.len())),
        );
    });

    let parsed = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("parsing a wide range finishes");
    assert!(parsed.as_ref().is_ok_and(|&count| count <= 2), "{parsed:?}");
}
