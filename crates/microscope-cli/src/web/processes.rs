//! The processes a page may attach to: this user's, read from /proc.

#[cfg(target_os = "linux")]
use std::path::Path;

use serde::Serialize;

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub threads: u32,
    pub rss_bytes: u64,
    /// Share of one CPU used since the process started, in percent.
    pub cpu_percent: f64,
}

/// What /proc/<pid>/stat says, from the fields after the command name.
#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
struct Stat {
    cpu_ticks: u64,
    threads: u32,
    start_ticks: u64,
    rss_pages: u64,
}

/// Parses /proc/<pid>/stat. The command name is in parentheses and may hold spaces and
/// parentheses itself, so the fields start after the last `)`.
#[cfg(any(test, target_os = "linux"))]
fn parse_stat(text: &str) -> Option<Stat> {
    let rest = text.get(text.rfind(')')? + 1..)?;
    // Field 3 (state) is the first one after the name; utime is field 14.
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |number: usize| fields.get(number.checked_sub(3)?)?.parse::<u64>().ok();
    Some(Stat {
        cpu_ticks: field(14)?.checked_add(field(15)?)?,
        threads: u32::try_from(field(20)?).ok()?,
        start_ticks: field(22)?,
        rss_pages: field(24)?,
    })
}

#[cfg(any(test, target_os = "linux"))]
fn owner(status: &str) -> Option<u32> {
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    // Real, effective, saved, filesystem: ptrace checks them all against ours, so use the real one.
    line.split_whitespace().nth(1)?.parse().ok()
}

fn command_line(bytes: &[u8]) -> String {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Lists this user's processes other than microscope itself, busiest first.
#[cfg_attr(target_os = "macos", allow(clippy::unnecessary_wraps))]
pub fn list() -> std::io::Result<Vec<Process>> {
    #[cfg(target_os = "linux")]
    {
        list_linux()
    }
    #[cfg(target_os = "macos")]
    {
        Ok(list_macos())
    }
}

#[cfg(target_os = "macos")]
fn list_macos() -> Vec<Process> {
    let microscope_pid = std::process::id();
    let mut found = Vec::new();
    for proc in microscope_engine::backend::list_user_processes() {
        if proc.pid == microscope_pid {
            continue;
        }
        let raw_cmdline = microscope_engine::backend::process_cmdline(
            microscope_engine::ProcessId::new(u64::from(proc.pid)),
        );
        let argv0_name = raw_cmdline.as_deref().ok().and_then(|bytes| {
            let first = bytes.split(|&b| b == 0).next()?;
            let text = std::str::from_utf8(first).ok()?;
            std::path::Path::new(text)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
        });
        let command = raw_cmdline
            .as_deref()
            .ok()
            .map(command_line)
            .unwrap_or_default();
        let command = if command.is_empty() {
            proc.path
                .as_ref()
                .map_or_else(|| proc.name.clone(), |p| p.display().to_string())
        } else {
            command
        };
        if command.is_empty() {
            continue;
        }
        let stats = microscope_engine::backend::process_task_stats(proc.pid);
        let threads = stats.map_or_else(
            || {
                u32::try_from(microscope_engine::backend::live_process_threads(proc.pid).len())
                    .unwrap_or(1)
                    .max(1)
            },
            |s| s.threads,
        );
        let rss_bytes = stats.map_or(0, |s| s.rss_bytes);
        found.push(Process {
            pid: proc.pid,
            name: argv0_name.unwrap_or(proc.name),
            command,
            threads,
            rss_bytes,
            cpu_percent: 0.0,
        });
    }
    found.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then(a.pid.cmp(&b.pid))
    });
    found
}

#[cfg(target_os = "linux")]
fn list_linux() -> std::io::Result<Vec<Process>> {
    let microscope_pid = std::process::id();
    let user = rustix::process::getuid().as_raw();
    let ticks = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)
        .unwrap_or(100);
    let page = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .and_then(|bytes| u64::try_from(bytes).ok())
        .unwrap_or(4096);
    let uptime = std::fs::read_to_string("/proc/uptime")?
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")?.filter_map(Result::ok) {
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        if pid == microscope_pid {
            continue;
        }
        // A process can exit between listing /proc and reading it; skip it then.
        if let Some(process) = read(&entry.path(), pid, user, ticks, page, uptime) {
            found.push(process);
        }
    }
    found.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then(a.pid.cmp(&b.pid))
    });
    Ok(found)
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::cast_precision_loss,
    reason = "tick counts fit an f64 well enough for a percentage"
)]
fn read(dir: &Path, pid: u32, user: u32, ticks: u64, page: u64, uptime: f64) -> Option<Process> {
    if owner(&std::fs::read_to_string(dir.join("status")).ok()?)? != user {
        return None;
    }
    let stat = parse_stat(&std::fs::read_to_string(dir.join("stat")).ok()?)?;
    let name = std::fs::read_to_string(dir.join("comm")).ok()?;
    let command = command_line(&std::fs::read(dir.join("cmdline")).ok()?);
    // Kernel threads have no command line and cannot be debugged.
    if command.is_empty() {
        return None;
    }
    let alive = uptime - stat.start_ticks as f64 / ticks as f64;
    let cpu_percent = if alive > 0.0 {
        (stat.cpu_ticks as f64 / ticks as f64 / alive * 100.0 * 10.0).round() / 10.0
    } else {
        0.0
    };
    Some(Process {
        pid,
        name: name.trim_end().to_owned(),
        command,
        threads: stat.threads,
        rss_bytes: stat.rss_pages.saturating_mul(page),
        cpu_percent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_fields_are_read_after_a_name_with_spaces_and_parentheses() {
        // Fields 3..=24 of a real stat line, with a hostile name.
        let text = "4182 (a) (b c)) S 1 4182 4182 0 -1 4194560 300 0 0 0 \
                    150 25 0 0 20 0 7 0 98765 123456789 2048 18446744073709551615";
        assert_eq!(
            parse_stat(text),
            Some(Stat {
                cpu_ticks: 175,
                threads: 7,
                start_ticks: 98765,
                rss_pages: 2048,
            })
        );
        assert_eq!(parse_stat("4182 (no close paren S 1"), None);
        assert_eq!(parse_stat("4182 (short) S 1 2"), None);
    }

    #[test]
    fn the_owner_is_the_real_uid_and_command_lines_join_on_nul() {
        assert_eq!(owner("Name:\tx\nUid:\t1000\t0\t0\t0\n"), Some(1000));
        assert_eq!(owner("Name:\tx\n"), None);
        assert_eq!(
            command_line(b"/bin/app\0--flag\0two words\0"),
            "/bin/app --flag two words"
        );
    }

    #[test]
    fn lists_a_child_this_process_started_and_never_itself() {
        // cat blocks reading its stdin until the test kills it.
        let mut child = std::process::Command::new("cat")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("cat starts");
        let found = list().expect("/proc is readable");
        let _ = child.kill();
        let _ = child.wait();

        let pid = child.id();
        let listed = found.iter().find(|process| process.pid == pid);
        assert!(
            listed.is_some_and(|process| process.name == "cat"
                && process.command == "cat -"
                && process.threads == 1),
            "{listed:?}"
        );
        assert!(
            found
                .iter()
                .all(|process| process.pid != std::process::id())
        );
    }
}
