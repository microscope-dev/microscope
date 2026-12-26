use crate::backend::process_names::{ancestor_pids_with, arguments_from_nul_bytes, name_match};
use crate::{NamedProcess, ProcessId, Result};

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
        let arguments = arguments_from_nul_bytes(&command_line);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_parent_pid_handles_comm_with_spaces_and_parentheses() {
        assert_eq!(parse_parent_pid("42 (timeout) S 17 42 17 0 -1"), Some(17));
        assert_eq!(
            parse_parent_pid("42 (a (weird) name) R 999 42 1 0 -1"),
            Some(999)
        );
        assert_eq!(parse_parent_pid("malformed"), None);
    }
}
