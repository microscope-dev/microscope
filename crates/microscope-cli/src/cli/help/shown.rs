//! Checks that every command line the help, the docs, the messages, and the
//! web UI show still parses, so none outlives a change to the command line.

use std::path::{Path, PathBuf};

use clap::error::ErrorKind;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Modes `main` takes before the command line is parsed.
const INTERNAL: &[&str] = &["dap-launcher"];

/// A command line shown somewhere.
struct Shown {
    place: String,
    line: String,

    /// Whether it is given to run as it stands. Prose only names a command,
    /// and may leave out what the command requires.
    whole: bool,
}

/// Splits a command line as a shell would, up to a comment, a pipe, or a
/// redirection. Each word comes with whether it was quoted.
fn split(line: &str) -> Vec<(String, bool)> {
    let mut words = Vec::new();
    let mut word = String::new();
    let (mut quote, mut quoted, mut started) = (None, false, false);
    let mut chars = line.chars();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, quoted, started) = (Some(c), true, true),
            (None, '\\') => {
                if let Some(escaped) = chars.next().filter(|next| *next != '\n') {
                    word.push(escaped);
                    started = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push((std::mem::take(&mut word), quoted));
                    (quoted, started) = (false, false);
                }
            }
            (None, c) => {
                word.push(c);
                started = true;
            }
        }
    }

    if started {
        words.push((word, quoted));
    }

    let ends = |(word, quoted): &(String, bool)| {
        !quoted
            && (matches!(word.as_str(), "|" | "||" | "&&" | ";" | "<")
                || word.starts_with('#')
                || word
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .starts_with('>'))
    };
    let end = words.iter().position(ends).unwrap_or(words.len());
    words.truncate(end);
    words
}

/// The words clap is given: no environment set before the program, `<ID>`
/// as `ID`, and neither `[optional]` words nor `...`.
fn words(line: &str) -> Vec<String> {
    let assigns = |(word, quoted): &(String, bool)| {
        !quoted
            && word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            })
    };

    let mut depth = 0_i32;
    let mut kept = Vec::new();
    for (word, quoted) in split(line).into_iter().skip_while(assigns) {
        if quoted {
            kept.push(word);
            continue;
        }

        let opens = i32::try_from(word.matches('[').count()).unwrap_or(0);
        let closes = i32::try_from(word.matches(']').count()).unwrap_or(0);
        let optional = depth > 0 || word.starts_with('[');
        if optional {
            depth += opens - closes;
            continue;
        }

        let word = word.trim_end_matches("...");
        let word = word
            .strip_prefix('<')
            .and_then(|word| word.strip_suffix('>'))
            .unwrap_or(word);
        if !word.is_empty() {
            kept.push(word.to_owned());
        }
    }

    kept
}

/// An example's command line, without the note that follows it after a gap.
fn before_gap(line: &str) -> &str {
    let mut quote = None;
    let mut last = ' ';
    for (at, c) in line.char_indices() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, ' ') if last == ' ' => return line.get(..at).unwrap_or(line).trim_end(),
            _ => {}
        }

        last = c;
    }

    line
}

fn from_help(command: &clap::Command, shown: &mut Vec<Shown>) {
    let name = command.get_bin_name().unwrap_or_else(|| command.get_name());
    let after = command
        .get_after_help()
        .map(ToString::to_string)
        .unwrap_or_default();

    for example in after
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|line| line.starts_with("microscope "))
    {
        shown.push(Shown {
            place: format!("the help of `{name}`"),
            line: before_gap(example).to_owned(),
            whole: true,
        });
    }

    for sub in command.get_subcommands() {
        from_help(sub, shown);
    }
}

/// The command lines of a Markdown file's shell blocks.
fn from_fences(place: &str, text: &str, shown: &mut Vec<Shown>) {
    let mut shell = false;
    let mut fenced = false;
    let mut joined = String::new();

    for (index, line) in text.lines().enumerate() {
        if let Some(language) = line.trim_start().strip_prefix("```") {
            fenced = !fenced;
            shell = fenced && matches!(language.trim(), "sh" | "bash" | "shell" | "console");
            continue;
        }

        if !shell {
            continue;
        }

        let line = line.trim();
        joined.push_str(line.strip_prefix("$ ").unwrap_or(line));
        if joined.ends_with('\\') {
            joined.pop();
            continue;
        }

        let line = std::mem::take(&mut joined);
        if words(&line)
            .first()
            .is_some_and(|word| word == "microscope")
        {
            shown.push(Shown {
                place: format!("{place}:{}", index + 1),
                line,
                whole: true,
            });
        }
    }
}

/// The command lines prose names between `open` and `close`, as between
/// backticks.
fn from_spans(place: &str, text: &str, open: &str, close: &str, shown: &mut Vec<Shown>) {
    let start = format!("{open}microscope ");
    let mut rest = text;
    let mut consumed = 0;

    while let Some(at) = rest.find(&start) {
        let from = at + open.len();
        let Some(length) = rest.get(from..).and_then(|span| span.find(close)) else {
            break;
        };

        let span = rest.get(from..from + length).unwrap_or_default();
        let line_number = text
            .get(..consumed + at)
            .map_or(0, |before| before.matches('\n').count() + 1);

        // A span runs on to a second line at most, past the comment marker
        // that begins it.
        if span.lines().count() <= 2 {
            let line = span
                .lines()
                .map(|line| line.trim().trim_start_matches(['/', '!', '*']).trim())
                .collect::<Vec<_>>()
                .join(" ");
            shown.push(Shown {
                place: format!("{place}:{line_number}"),
                line,
                whole: false,
            });
        }

        let next = from + length + close.len();
        consumed += next;
        rest = rest.get(next..).unwrap_or_default();
    }
}

fn files(directory: &Path, extensions: &[&str], found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        if path.is_dir() {
            let skipped = name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "node_modules" | "target" | "dist" | "generated"
                );
            if !skipped {
                files(&path, extensions, found);
            }
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extensions.contains(&extension))
        {
            found.push(path);
        }
    }
}

/// What the files under `roots` show, read as their extensions say.
fn from_files(roots: &[&str], extensions: &[&str]) -> Vec<Shown> {
    let root = Path::new(ROOT);
    let mut found = Vec::new();
    for name in roots {
        let path = root.join(name);
        if path.is_dir() {
            files(&path, extensions, &mut found);
        } else {
            found.push(path);
        }
    }

    found.sort();

    let mut shown = Vec::new();
    for path in found {
        let text = std::fs::read_to_string(&path).expect("read a file that shows command lines");
        let place = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();

        match path.extension().and_then(|extension| extension.to_str()) {
            Some("md") => {
                from_fences(&place, &text, &mut shown);
                from_spans(&place, &text, "`", "`", &mut shown);
            }
            Some("ts" | "tsx") => {
                from_spans(&place, &text, "<code>", "</code>", &mut shown);

                // Backticks quote a command only in a comment: in code they
                // open a template string.
                let comments = text
                    .lines()
                    .map(|line| Some(line).filter(|line| line.trim_start().starts_with(['/', '*'])))
                    .map(Option::unwrap_or_default)
                    .collect::<Vec<_>>()
                    .join("\n");
                from_spans(&place, &comments, "`", "`", &mut shown);
            }
            _ => from_spans(&place, &text, "`", "`", &mut shown),
        }
    }

    shown
}

/// Why the command line refuses what is shown, if it does.
fn refusal(command: &mut clap::Command, shown: &Shown) -> Option<String> {
    let words = words(&shown.line);
    if words
        .get(1)
        .is_some_and(|mode| INTERNAL.contains(&mode.as_str()))
    {
        return None;
    }

    let ends_in_option = words
        .last()
        .is_some_and(|word| word.starts_with('-') && !word.trim_start_matches('-').is_empty());
    let error = command.try_get_matches_from_mut(&words).err()?;

    // Prose may name a command without its required arguments, or an option
    // without its value.
    let allowed = match error.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => true,
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        | ErrorKind::MissingRequiredArgument
        | ErrorKind::MissingSubcommand => !shown.whole,
        ErrorKind::InvalidValue => !shown.whole && ends_in_option,
        _ => false,
    };

    (!allowed).then(|| {
        let said = error.to_string();
        let said = said.lines().next().unwrap_or_default();
        format!("{}: `{}`: {said}", shown.place, shown.line)
    })
}

#[test]
fn every_command_line_shown_anywhere_parses() {
    let mut command = crate::args::command(clap::ColorChoice::Never);
    command.build();

    let mut help = Vec::new();
    from_help(&command, &mut help);

    let renamed = crate::args::RENAMED
        .iter()
        .map(|(old, new)| Shown {
            place: format!("the hint for `{old}`"),
            line: format!("microscope {new}"),
            whole: false,
        })
        .collect::<Vec<_>>();

    // Each place must show something, or the search has lost it.
    let places = [
        ("the help", help),
        ("the hints", renamed),
        ("the docs", from_files(&["README.md", "docs"], &["md"])),
        (
            "the source",
            from_files(&["crates", "src"], &["rs", "toml"]),
        ),
        ("the web UI", from_files(&["web/src"], &["ts", "tsx", "md"])),
    ];

    let mut refused = Vec::new();
    for (place, shown) in &places {
        assert!(!shown.is_empty(), "{place} shows no command line");
        refused.extend(
            shown
                .iter()
                .filter_map(|shown| refusal(&mut command, shown)),
        );
    }

    assert!(
        refused.is_empty(),
        "the command line no longer takes what these show:\n{}",
        refused.join("\n")
    );
}

#[test]
fn shown_command_lines_split_as_a_shell_splits_them() {
    let words = |line: &str| words(line).join("|");

    assert_eq!(
        words("FOO=1 microscope debug -e 'break main' ./app  # note"),
        "microscope|debug|-e|break main|./app"
    );
    assert_eq!(words("microscope sql - < query.sql"), "microscope|sql|-");
    assert_eq!(
        words("microscope logs --json | jq ."),
        "microscope|logs|--json"
    );
    assert_eq!(
        words("microscope web A.usprof [B.usprof]"),
        "microscope|web|A.usprof"
    );
    assert_eq!(
        words("microscope debug [PROGRAM] [-- <ARGS>...]"),
        "microscope|debug"
    );
    assert_eq!(
        words("microscope traces <TRACE_ID>"),
        "microscope|traces|TRACE_ID"
    );
    assert_eq!(
        words("microscope web --attach PID|NAME"),
        "microscope|web|--attach|PID|NAME"
    );

    assert_eq!(
        before_gap("microscope web PROGRAM [ARGS...]      debug a program"),
        "microscope web PROGRAM [ARGS...]"
    );
    assert_eq!(
        before_gap("microscope sql 'a  b' --json"),
        "microscope sql 'a  b' --json"
    );
}
