use std::collections::HashSet;
use std::path::Path;

use crate::{NameMatch, NamedProcess, ProcessId, Result};

/// Wrapper/launcher commands whose positional arguments name another command
/// rather than a script executed by an interpreter.
const LAUNCHER_WRAPPERS: &[&str] = &[
    "chrt",
    "doas",
    "env",
    "ionice",
    "microscope",
    "nice",
    "nohup",
    "numactl",
    "setsid",
    "stdbuf",
    "strace",
    "su",
    "sudo",
    "taskset",
    "timeout",
];

pub fn processes_named(name: &str) -> Result<Vec<NamedProcess>> {
    let skip = ancestor_pids_with(std::process::id(), parent_pid);
    let mut found = Vec::new();
    let entries = std::fs::read_dir("/proc")?;
    for entry in entries.filter_map(std::result::Result::ok) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };

        if skip.contains(&pid) {
            continue;
        }

        let command = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        let command_line = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let arguments = arguments(&command_line);

        if let Some(matched) = name_match(name, command.trim_end_matches('\n'), &arguments) {
            found.push(NamedProcess {
                process_id: ProcessId::new(u64::from(pid)),
                command_line: arguments.join(" ").into(),
                matched,
            });
        }
    }

    found.sort_unstable_by_key(|process| process.process_id.get());
    Ok(found)
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_parent_pid(&stat)
}

/// Parses the parent PID (field 4) from `/proc/<pid>/stat`, skipping past the
/// last `)` because `comm` may contain spaces or parentheses.
fn parse_parent_pid(stat: &str) -> Option<u32> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    rest.split_ascii_whitespace().nth(1)?.parse::<u32>().ok()
}

fn ancestor_pids_with(own: u32, mut parent_of: impl FnMut(u32) -> Option<u32>) -> HashSet<u32> {
    let mut ancestors = HashSet::new();
    let mut current = own;
    while ancestors.insert(current) {
        let Some(parent) = parent_of(current).filter(|&parent| parent != 0) else {
            break;
        };
        current = parent;
    }
    ancestors
}

fn arguments(command_line: &[u8]) -> Vec<String> {
    command_line
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect()
}

/// Leading interpreter options whose next argument is a flag value rather than
/// the script being executed (e.g. `node -r ./otel.cjs server.cjs` or
/// `python3 -W ignore server.py`).
const VALUE_TAKING_FLAGS: &[&str] = &[
    "-C",
    "-W",
    "-X",
    "-r",
    "--conditions",
    "--env-file",
    "--env-file-if-exists",
    "--experimental-loader",
    "--import",
    "--inspect-port",
    "--loader",
    "--require",
];

fn script_argument(arguments: &[String]) -> Option<&str> {
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if argument == "--" {
            return iter.next().map(String::as_str);
        }
        if VALUE_TAKING_FLAGS.contains(&argument.as_str()) {
            let _ = iter.next();
            continue;
        }
        if !argument.starts_with('-') {
            return Some(argument.as_str());
        }
    }
    None
}

fn name_match(name: &str, command: &str, arguments: &[String]) -> Option<NameMatch> {
    if name.is_empty() {
        return None;
    }

    if command == name {
        return Some(NameMatch::Command);
    }

    let (first, rest) = arguments.split_first()?;

    if first.contains(char::is_whitespace) {
        let first_word = first.split_whitespace().next().map(file_name);
        return (first == name || first_word.as_deref() == Some(name)).then_some(NameMatch::Title);
    }

    let program = file_name(first);
    if program == name {
        return Some(NameMatch::Program);
    }

    if LAUNCHER_WRAPPERS.contains(&program.as_str()) {
        return None;
    }

    script_argument(rest)
        .is_some_and(|argument| file_name(argument) == name)
        .then_some(NameMatch::Script)
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|&argument| argument.to_owned()).collect()
    }

    #[test]
    fn names_match_by_command_program_title_and_script() {
        let node = args(&["/usr/bin/node", "--enable-source-maps", "src/server.js"]);
        let node_with_extra = args(&[
            "/usr/bin/node",
            "--enable-source-maps",
            "src/server.js",
            "worker.js",
        ]);
        let node_double_dash = args(&["/usr/bin/node", "--", "src/server.js", "worker.js"]);
        for (name, command, arguments, expected) in [
            ("node", "node", &node, Some(NameMatch::Command)),
            ("node", "MainThread", &node, Some(NameMatch::Program)),
            ("server.js", "MainThread", &node, Some(NameMatch::Script)),
            (
                "server.js",
                "MainThread",
                &node_with_extra,
                Some(NameMatch::Script),
            ),
            ("worker.js", "MainThread", &node_with_extra, None),
            (
                "server.js",
                "MainThread",
                &node_double_dash,
                Some(NameMatch::Script),
            ),
            ("worker.js", "MainThread", &node_double_dash, None),
            ("--enable-source-maps", "MainThread", &node, None),
            ("server", "MainThread", &node, None),
            ("src", "MainThread", &node, None),
            (
                "npm",
                "npm start",
                &args(&["npm start"]),
                Some(NameMatch::Title),
            ),
            (
                "npm start",
                "npm start",
                &args(&["npm start"]),
                Some(NameMatch::Command),
            ),
            ("start", "npm start", &args(&["npm start"]), None),
            ("node", "bash", &args(&[]), None),
            ("", "", &args(&["x"]), None),
        ] {
            assert_eq!(
                name_match(name, command, arguments),
                expected,
                "{name:?} against {command:?} {arguments:?}"
            );
        }
    }

    #[test]
    fn names_skip_launcher_wrappers_and_value_taking_interpreter_flags() {
        let node_require = args(&["/usr/bin/node", "-r", "./otel.cjs", "server.cjs"]);
        let node_long_require = args(&["/usr/bin/node", "--require", "./otel.cjs", "server.cjs"]);
        let node_import = args(&["/usr/bin/node", "--import", "./otel.mjs", "server.mjs"]);
        let python_warn = args(&["/usr/bin/python3", "-W", "ignore", "server.py"]);
        let timeout_wrap = args(&[
            "timeout",
            "9",
            "microscope",
            "record",
            "-p",
            "nosuchprog",
            "--duration",
            "1s",
        ]);
        let sudo_wrap = args(&["sudo", "microscope", "record", "-p", "nosuchprog"]);
        let microscope_cmd = args(&["microscope", "-p", "nosuchprog"]);
        for (name, command, arguments, expected) in [
            (
                "server.cjs",
                "MainThread",
                &node_require,
                Some(NameMatch::Script),
            ),
            ("otel.cjs", "MainThread", &node_require, None),
            (
                "server.cjs",
                "MainThread",
                &node_long_require,
                Some(NameMatch::Script),
            ),
            ("otel.cjs", "MainThread", &node_long_require, None),
            (
                "server.mjs",
                "MainThread",
                &node_import,
                Some(NameMatch::Script),
            ),
            ("otel.mjs", "MainThread", &node_import, None),
            (
                "server.py",
                "python3",
                &python_warn,
                Some(NameMatch::Script),
            ),
            ("ignore", "python3", &python_warn, None),
            ("nosuchprog", "timeout", &timeout_wrap, None),
            ("microscope", "timeout", &timeout_wrap, None),
            (
                "timeout",
                "timeout",
                &timeout_wrap,
                Some(NameMatch::Command),
            ),
            ("nosuchprog", "sudo", &sudo_wrap, None),
            ("microscope", "sudo", &sudo_wrap, None),
            ("nosuchprog", "microscope", &microscope_cmd, None),
        ] {
            assert_eq!(
                name_match(name, command, arguments),
                expected,
                "{name:?} against {command:?} {arguments:?}"
            );
        }
    }

    #[test]
    fn a_rewritten_title_leaves_no_empty_arguments() {
        assert_eq!(arguments(b"npm start\0\0\0\0"), args(&["npm start"]));
        assert_eq!(arguments(b"node\0app.js\0"), args(&["node", "app.js"]));
    }

    #[test]
    fn parse_parent_pid_handles_comm_with_spaces_and_parentheses() {
        assert_eq!(parse_parent_pid("42 (timeout) S 17 42 17 0 -1"), Some(17));
        assert_eq!(
            parse_parent_pid("42 (a (weird) name) R 999 42 1 0 -1"),
            Some(999)
        );
        assert_eq!(parse_parent_pid("malformed"), None);
    }

    #[test]
    fn ancestor_chain_walks_parents_and_stops_on_root_or_cycle() {
        let chain = ancestor_pids_with(400, |pid| match pid {
            400 => Some(300),
            300 => Some(200),
            200 => Some(1),
            1 => Some(0),
            _ => None,
        });
        assert_eq!(chain, HashSet::from([400, 300, 200, 1]));

        let cyclic = ancestor_pids_with(10, |pid| match pid {
            10 => Some(20),
            20 => Some(10),
            _ => None,
        });
        assert_eq!(cyclic, HashSet::from([10, 20]));
    }
}
