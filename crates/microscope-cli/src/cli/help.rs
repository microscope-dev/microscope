use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;

use clap::builder::styling::{AnsiColor, Color, Style, Styles};
use clap::{ColorChoice, Command, ValueEnum as _};

use super::terminal::ColorChoice as OutputColorChoice;

const MAX_WIDTH: usize = 100;

const STYLES: Styles = Styles::styled()
    .header(foreground(AnsiColor::BrightBlue).bold())
    .usage(foreground(AnsiColor::BrightBlue).bold())
    .literal(foreground(AnsiColor::BrightCyan).bold())
    .placeholder(foreground(AnsiColor::Cyan))
    .context(Style::new().dimmed())
    .context_value(foreground(AnsiColor::BrightGreen))
    .error(foreground(AnsiColor::BrightRed).bold())
    .valid(foreground(AnsiColor::BrightGreen))
    .invalid(foreground(AnsiColor::BrightYellow));

const fn foreground(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(Color::Ansi(color)))
}

pub fn configure(command: Command, color: ColorChoice) -> Command {
    command
        .color(color)
        .styles(STYLES)
        .max_term_width(MAX_WIDTH)
        .disable_help_subcommand(true)
}

/// The root's help: the commands under the job each does, rather than in
/// one list.
pub fn root_template(command: &Command, groups: &[(&str, &[&str])]) -> String {
    let header = STYLES.get_header();
    let literal = STYLES.get_literal();
    let width = groups
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);

    let mut listed = String::new();
    for (group, names) in groups {
        let _ = writeln!(listed, "{header}{group}:{header:#}");

        for name in *names {
            let about = command
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(listed, "  {literal}{name:<width$}{literal:#}  {about}");
        }

        listed.push('\n');
    }

    format!(
        "{{about}}\n\n{{usage-heading}} {{usage}}\n\n{listed}{header}Options:{header:#}\n{{options}}{{after-help}}"
    )
}

/// A command, its options, and its subcommands as JSON, for a reader that
/// wants the whole command line in one call. The command must be built.
#[allow(
    dead_code,
    reason = "kept as compatibility wrapper over describe_with_depth"
)]
pub fn describe(command: &Command) -> serde_json::Value {
    describe_with_depth(command, None)
}

/// Like [`describe`], optionally limiting nesting depth for compact command discovery.
///
/// With `max_depth = Some(1)`, returns a compact command index (schema version,
/// CLI version, build ID, command names, short descriptions, and the syntax to
/// request full details) while omitting nested option trees.
pub fn describe_with_depth(command: &Command, max_depth: Option<usize>) -> serde_json::Value {
    let mut described = max_depth.map_or_else(
        || describe_command(command, &[]),
        |depth| describe_compact(command, depth),
    );
    if let Some(object) = described.as_object_mut() {
        object.insert("schema_version".to_owned(), 1.into());
        object.insert("version".to_owned(), microscope_engine::VERSION.into());
        object.insert("build_id".to_owned(), microscope_engine::BUILD_ID.into());
        if let Some(depth) = max_depth {
            object.insert("depth".to_owned(), depth.into());
            object.insert(
                "detail_syntax".to_owned(),
                "microscope help <COMMAND> --json".into(),
            );
        }
    }

    described
}

fn detail_command(command: &Command) -> String {
    let full = command.get_bin_name().unwrap_or_else(|| command.get_name());
    let path = full.strip_prefix("microscope").map_or(full, str::trim);
    if path.is_empty() {
        "microscope help --json".to_owned()
    } else {
        format!("microscope help {path} --json")
    }
}

fn describe_compact(command: &Command, remaining_depth: usize) -> serde_json::Value {
    let text = |styled: Option<&clap::builder::StyledStr>| {
        styled.map(ToString::to_string).unwrap_or_default()
    };
    let subcommands: Vec<&Command> = command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .collect();
    let mut map = serde_json::Map::new();
    map.insert("name".to_owned(), command.get_name().into());
    map.insert(
        "command".to_owned(),
        command
            .get_bin_name()
            .unwrap_or_else(|| command.get_name())
            .into(),
    );
    map.insert("about".to_owned(), text(command.get_about()).into());
    map.insert("detail_command".to_owned(), detail_command(command).into());
    if remaining_depth > 0 && !subcommands.is_empty() {
        map.insert(
            "commands".to_owned(),
            serde_json::Value::Array(
                subcommands
                    .into_iter()
                    .map(|sub| describe_compact(sub, remaining_depth - 1))
                    .collect(),
            ),
        );
    } else if !subcommands.is_empty() {
        map.insert("has_subcommands".to_owned(), true.into());
    }
    serde_json::Value::Object(map)
}

fn describe_command(command: &Command, inherited: &[&clap::Id]) -> serde_json::Value {
    let text = |styled: Option<&clap::builder::StyledStr>| {
        styled.map(ToString::to_string).unwrap_or_default()
    };

    let own = |argument: &&clap::Arg| {
        !inherited.contains(&argument.get_id())
            && !argument.is_hide_set()
            && !matches!(argument.get_id().as_str(), "help" | "version")
    };

    let mut globals = inherited.to_vec();
    globals.extend(
        command
            .get_arguments()
            .filter(|argument| argument.is_global_set())
            .map(clap::Arg::get_id),
    );

    let examples: Vec<String> = command
        .get_after_help()
        .map(ToString::to_string)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("microscope "))
        .map(|line| line.split("  ").next().unwrap_or(line).to_owned())
        .collect();

    serde_json::json!({
        "name": command.get_name(),
        "command": command.get_bin_name().unwrap_or_else(|| command.get_name()),
        "about": text(command.get_about()),
        "usage": command.clone().render_usage().to_string().trim_start_matches("Usage: "),
        "arguments": command
            .get_positionals()
            .filter(own)
            .map(describe_argument)
            .collect::<Vec<_>>(),
        "options": command
            .get_arguments()
            .filter(|argument| !argument.is_positional())
            .filter(own)
            .map(describe_argument)
            .collect::<Vec<_>>(),
        "examples": examples,
        "commands": command
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(|sub| describe_command(sub, &globals))
            .collect::<Vec<_>>(),
    })
}

fn describe_argument(argument: &clap::Arg) -> serde_json::Value {
    let mut described = serde_json::Map::new();
    let mut set = |key: &str, value: serde_json::Value| {
        described.insert(key.to_owned(), value);
    };

    if argument.is_positional() {
        let name = argument
            .get_value_names()
            .and_then(|names| names.first())
            .map_or_else(|| argument.get_id().to_string(), ToString::to_string);
        set("name", name.into());
    } else {
        if let Some(long) = argument.get_long() {
            set("name", format!("--{long}").into());
        }

        if let Some(short) = argument.get_short() {
            set("short", format!("-{short}").into());
        }

        if argument.get_action().takes_values() {
            let names: Vec<String> = argument
                .get_value_names()
                .unwrap_or_default()
                .iter()
                .map(ToString::to_string)
                .collect();
            set("value", names.join(" ").into());
        }
    }

    let help = argument
        .get_long_help()
        .or_else(|| argument.get_help())
        .map(ToString::to_string)
        .unwrap_or_default();
    set(
        "help",
        help.split_whitespace().collect::<Vec<_>>().join(" ").into(),
    );

    let values: Vec<String> = argument
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| value.get_name().to_owned())
        .collect();
    if !values.is_empty() && argument.get_action().takes_values() {
        set("values", values.into());
    }

    let defaults: Vec<String> = argument
        .get_default_values()
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    if !defaults.is_empty() && argument.get_action().takes_values() {
        set("default", defaults.join(" ").into());
    }

    if argument.is_required_set() {
        set("required", true.into());
    }

    if matches!(argument.get_action(), clap::ArgAction::Append)
        || argument
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1)
    {
        set("repeatable", true.into());
    }

    if argument.is_global_set() {
        set("global", true.into());
    }

    serde_json::Value::Object(described)
}

pub fn color_choice(arguments: &[OsString]) -> ColorChoice {
    let mut arguments = arguments.iter().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }

        if argument == "--color" {
            return arguments
                .next()
                .and_then(|value| parse_color(value))
                .unwrap_or(ColorChoice::Auto);
        }

        if let Some(value) = argument
            .to_str()
            .and_then(|argument| argument.strip_prefix("--color="))
        {
            return parse_color(OsStr::new(value)).unwrap_or(ColorChoice::Auto);
        }
    }

    ColorChoice::Auto
}

fn parse_color(value: &OsStr) -> Option<ColorChoice> {
    OutputColorChoice::from_str(value.to_str()?, false)
        .ok()
        .map(Into::into)
}

#[cfg(test)]
mod shown;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_choice_stops_at_the_argument_escape() {
        let arguments = ["microscope", "--color=always", "program"].map(OsString::from);
        assert_eq!(color_choice(&arguments), ColorChoice::Always);

        let escaped = ["microscope", "program", "--", "--color", "always"].map(OsString::from);
        assert_eq!(color_choice(&escaped), ColorChoice::Auto);
    }

    #[test]
    fn compact_json_help_depth_1_fits_in_8_kib_and_omits_option_trees() {
        let mut root = crate::args::command(ColorChoice::Never);
        root.build();
        let compact = describe_with_depth(&root, Some(1));
        let rendered = serde_json::to_string_pretty(&compact).expect("serialize compact help");
        assert!(
            rendered.len() <= 8192,
            "compact help --depth 1 was {} bytes (limit 8192)",
            rendered.len()
        );
        assert_eq!(compact["schema_version"], 1);
        assert_eq!(compact["version"], microscope_engine::VERSION);
        assert_eq!(compact["build_id"], microscope_engine::BUILD_ID);
        assert_eq!(compact["detail_syntax"], "microscope help <COMMAND> --json");
        assert!(compact.get("options").is_none());
        let commands = compact["commands"].as_array().expect("commands array");
        assert!(commands.iter().any(|c| c["name"] == "record"));
        assert!(commands.iter().any(|c| c["name"] == "bench"));
        assert!(commands.iter().any(|c| c["name"] == "profile"));
        for cmd in commands {
            assert!(
                cmd.get("options").is_none(),
                "nested options omitted: {cmd}"
            );
            assert!(cmd.get("detail_command").is_some());
        }

        // Full help remains compatible and exposes --summary prerequisite text.
        let full = describe(&root);
        let profile = full["commands"]
            .as_array()
            .expect("full commands")
            .iter()
            .find(|c| c["name"] == "profile")
            .expect("profile command");
        let summary_opt = profile["options"]
            .as_array()
            .expect("profile options")
            .iter()
            .find(|o| o["name"] == "--summary")
            .expect("--summary option");
        assert!(
            summary_opt["help"]
                .as_str()
                .is_some_and(|h| h.contains("--syscalls")),
            "expected --summary help to state --syscalls prerequisite: {summary_opt}"
        );
    }

    fn split_shell_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        for ch in line.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None if ch.is_whitespace() => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                Some(_) | None => cur.push(ch),
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        words
    }

    #[test]
    fn docs_cli_examples_parse() {
        let docs_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
        let mut files: Vec<_> = std::fs::read_dir(&docs_dir)
            .expect("read docs/")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(OsStr::to_str) == Some("md"))
            .collect();
        files.sort();

        let root = crate::args::command(ColorChoice::Never);
        let mut checked = 0usize;
        let mut failures = Vec::new();

        for path in files {
            let text = std::fs::read_to_string(&path).expect("read doc");
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("?");
            let mut in_sh = false;
            for (idx, raw) in text.lines().enumerate() {
                let line = raw.trim();
                if line == "```sh" {
                    in_sh = true;
                    continue;
                }
                if line == "```" {
                    in_sh = false;
                    continue;
                }
                if !in_sh || !line.starts_with("microscope ") {
                    continue;
                }
                let argv = split_shell_words(line);
                checked += 1;
                if let Err(err) = root.clone().try_get_matches_from(&argv)
                    && !matches!(
                        err.kind(),
                        clap::error::ErrorKind::DisplayHelp
                            | clap::error::ErrorKind::DisplayVersion
                    )
                {
                    failures.push(format!("docs/{name}:{}: `{line}`\n{err}", idx + 1));
                }
            }
        }

        assert!(
            checked >= 20,
            "expected >= 20 doc CLI examples, got {checked}"
        );
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
