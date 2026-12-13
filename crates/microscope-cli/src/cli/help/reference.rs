//! Renders `docs/reference/command-line.md` from the command tree, and
//! checks the page in the repository against it.

use std::fmt::Write as _;

use clap::{Arg, Command};

const PAGE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/reference/command-line.md"
);

const UPDATE: &str = "MICROSCOPE_UPDATE_CLI_REFERENCE";

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sentence(text: &str) -> String {
    let text = one_line(text);
    if text.is_empty() || text.ends_with(['.', '?', '!', ':']) {
        text
    } else {
        format!("{text}.")
    }
}

fn anchor(command: &Command) -> String {
    command
        .get_bin_name()
        .unwrap_or_else(|| command.get_name())
        .replace(' ', "-")
}

fn shown(argument: &Arg) -> bool {
    !argument.is_hide_set() && !matches!(argument.get_id().as_str(), "help" | "version")
}

fn signature(argument: &Arg) -> String {
    let value = argument
        .get_value_names()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");

    if argument.is_positional() {
        return format!("`{value}`");
    }

    let mut text = String::new();
    if let Some(short) = argument.get_short() {
        let _ = write!(text, "`-{short}`, ");
    }

    let long = argument.get_long().unwrap_or_default();
    if argument.get_action().takes_values() {
        let _ = write!(text, "`--{long} <{value}>`");
    } else {
        let _ = write!(text, "`--{long}`");
    }

    text
}

fn argument(out: &mut String, argument: &Arg) {
    let help = argument
        .get_long_help()
        .or_else(|| argument.get_help())
        .map(ToString::to_string)
        .unwrap_or_default();
    let _ = write!(out, "- {}: {}", signature(argument), sentence(&help));

    let takes_values = argument.get_action().takes_values();
    let values: Vec<_> = argument
        .get_possible_values()
        .into_iter()
        .filter(|value| !value.is_hide_set())
        .collect();
    let listed = takes_values && !values.is_empty() && !argument.is_hide_possible_values_set();
    let explained = listed && values.iter().any(|value| value.get_help().is_some());

    if listed && !explained {
        let names: Vec<String> = values
            .iter()
            .map(|value| format!("`{}`", value.get_name()))
            .collect();
        let _ = write!(out, " One of {}.", names.join(", "));
    }

    let defaults: Vec<String> = argument
        .get_default_values()
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    if takes_values && !defaults.is_empty() && !argument.is_hide_default_value_set() {
        let _ = write!(out, " Default: `{}`.", defaults.join(" "));
    }

    out.push('\n');

    if explained {
        for value in &values {
            let help = value
                .get_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(out, "  - `{}`: {}", value.get_name(), sentence(&help));
        }
    }
}

/// The text after a command's options: each block of indented lines under
/// a `Title:` line is a code block, and the rest is prose.
fn notes(out: &mut String, text: &str) {
    for block in text.split("\n\n").filter(|block| !block.trim().is_empty()) {
        let mut lines = block.lines();
        let first = lines.next().unwrap_or_default();
        let rest: Vec<&str> = lines.collect();
        let listed = first.ends_with(':')
            && !rest.is_empty()
            && rest.iter().all(|line| line.starts_with("  "));

        if listed {
            let _ = writeln!(out, "{first}\n\n```text");
            for line in rest {
                let _ = writeln!(out, "{}", line.strip_prefix("  ").unwrap_or(line));
            }
            out.push_str("```\n\n");
        } else {
            let _ = writeln!(out, "{}\n", one_line(block));
        }
    }
}

fn section(out: &mut String, command: &Command, inherited: &[&clap::Id], depth: usize) {
    let name = command.get_bin_name().unwrap_or_else(|| command.get_name());
    let about = command
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default();
    let usage = command.clone().render_usage().to_string();
    let usage = usage.trim_start_matches("Usage: ");

    let _ = writeln!(out, "{} {name}\n", "#".repeat(depth));
    let _ = writeln!(out, "{}\n", sentence(&about));
    let _ = writeln!(out, "```text\n{usage}\n```\n");

    let subcommands: Vec<&Command> = command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .collect();
    for sub in &subcommands {
        let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
        let _ = writeln!(
            out,
            "- [`{}`](#{}): {}",
            sub.get_name(),
            anchor(sub),
            sentence(&about)
        );
    }

    if !subcommands.is_empty() {
        out.push('\n');
    }

    let own = |argument: &&Arg| shown(argument) && !inherited.contains(&argument.get_id());
    let positionals: Vec<&Arg> = command.get_positionals().filter(own).collect();
    if !positionals.is_empty() {
        out.push_str("**Arguments**\n\n");
        for positional in positionals {
            argument(out, positional);
        }

        out.push('\n');
    }

    let options: Vec<&Arg> = command
        .get_arguments()
        .filter(|argument| !argument.is_positional())
        .filter(own)
        .collect();
    let mut headings: Vec<&str> = Vec::new();
    for option in &options {
        let heading = option.get_help_heading().unwrap_or("Options");
        if !headings.contains(&heading) {
            headings.push(heading);
        }
    }

    for heading in headings {
        let _ = writeln!(out, "**{heading}**\n");
        for option in options
            .iter()
            .filter(|option| option.get_help_heading().unwrap_or("Options") == heading)
        {
            argument(out, option);
        }

        out.push('\n');
    }

    if let Some(after) = command.get_after_help() {
        notes(out, &after.to_string());
    }

    let mut globals = inherited.to_vec();
    globals.extend(
        command
            .get_arguments()
            .filter(|argument| argument.is_global_set())
            .map(Arg::get_id),
    );

    for sub in subcommands {
        section(out, sub, &globals, depth + 1);
    }
}

fn render(root: &Command, groups: &[(&str, &[&str])]) -> String {
    let mut out = String::from("# Command line\n\n");
    let _ = writeln!(
        out,
        "<!-- Generated from the command line itself. To update it, run\n     {UPDATE}=1 cargo test -p microscope-cli reference -->\n"
    );

    let about = root
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default();
    let _ = writeln!(out, "`microscope`: {}\n", sentence(&about));
    out.push_str(
        "`microscope help COMMAND` prints what this page says about a command, and\n`microscope help --json` prints every command and option as JSON.\n\n",
    );

    for (group, names) in groups {
        let _ = writeln!(out, "**{group}**\n");
        for name in *names {
            if let Some(sub) = root.find_subcommand(name) {
                let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
                let _ = writeln!(out, "- [`{name}`](#{}): {}", anchor(sub), sentence(&about));
            }
        }

        out.push('\n');
    }

    out.push_str("## Options every command takes\n\n");
    for global in root.get_arguments().filter(|argument| shown(argument)) {
        argument(&mut out, global);
    }

    out.push('\n');

    if let Some(after) = root.get_after_help() {
        out.push_str("## Exit codes\n\n");
        let text = after.to_string();
        let codes = text.split("\n\n").next().unwrap_or_default();
        out.push_str("```text\n");
        for line in codes.lines().skip(1) {
            let _ = writeln!(out, "{}", line.trim_start());
        }
        out.push_str("```\n\n");
    }

    let globals: Vec<&clap::Id> = root
        .get_arguments()
        .filter(|argument| argument.is_global_set())
        .map(Arg::get_id)
        .collect();

    for (_, names) in groups {
        for name in *names {
            if let Some(sub) = root.find_subcommand(name) {
                section(&mut out, sub, &globals, 2);
            }
        }
    }

    format!("{}\n", out.trim_end())
}

#[test]
fn the_reference_page_matches_the_command_line() {
    let mut root = crate::args::command(clap::ColorChoice::Never);
    root.build();
    let rendered = render(&root, crate::args::GROUPS);

    if std::env::var_os(UPDATE).is_some() {
        std::fs::write(PAGE, &rendered).expect("write the reference page");
        return;
    }

    let page = std::fs::read_to_string(PAGE).unwrap_or_default();
    assert!(
        page == rendered,
        "docs/reference/command-line.md no longer matches the command line: \
         run {UPDATE}=1 cargo test -p microscope-cli reference"
    );
}
