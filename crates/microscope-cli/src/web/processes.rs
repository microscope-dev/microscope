//! Live processes eligible for `microscope web` attachment, delegated to
//! [`microscope_engine::backend::list_attachable_processes`].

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

/// Lists this user's processes other than microscope itself, busiest first.
pub fn list() -> std::io::Result<Vec<Process>> {
    let found = microscope_engine::backend::list_attachable_processes()?;
    Ok(found
        .into_iter()
        .map(|p| Process {
            pid: p.pid,
            name: p.name,
            command: p.command,
            threads: p.threads,
            rss_bytes: p.rss_bytes,
            cpu_percent: p.cpu_percent,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_join_on_nul() {
        assert_eq!(
            microscope_engine::backend::command_line_from_nul_bytes(
                b"/bin/app\0--flag\0two words\0"
            ),
            "/bin/app --flag two words"
        );
    }

    #[test]
    fn lists_a_child_this_process_started_and_never_itself() {
        let mut child = std::process::Command::new("cat")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("cat starts");
        let pid = child.id();

        let processes = list().expect("lists processes");
        let _ = child.kill();
        let _ = child.wait();

        assert!(!processes.iter().any(|p| p.pid == std::process::id()));
        let ours = processes
            .iter()
            .find(|p| p.pid == pid)
            .expect("our cat is listed");
        assert!(ours.name.contains("cat"), "unexpected name: {}", ours.name);
        assert!(ours.command.contains("cat"));
        assert!(ours.threads >= 1);
        assert!(ours.rss_bytes > 0);
    }
}
