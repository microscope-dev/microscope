//! Per-process file descriptor table reconstructed from syscall and lifecycle events.
//!
//! Tracks open files, sockets, pipes, `O_CLOEXEC` flags, and `AT_FDCWD` (stored
//! at key `-100`) so later syscalls can be annotated with paths and endpoints.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::model::{Outcome, Pid, SyscallEvent, TraceEvent};
use super::sockaddr::{self, SocketAddress};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    pub text: Arc<str>,

    pub kind: Kind,

    pub cloexec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Socket(Socket),
    Pipe,

    Device(super::model::Device),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Socket {
    pub family: u16,

    pub kind: u32,
    pub local: Option<String>,
    pub remote: Option<String>,
}

impl Socket {
    const fn protocol(&self) -> &'static str {
        const STREAM: u32 = 1;
        const DGRAM: u32 = 2;
        match (self.family, self.kind) {
            (sockaddr::AF_INET, STREAM) => "TCP",
            (sockaddr::AF_INET, DGRAM) => "UDP",
            (sockaddr::AF_INET6, STREAM) => "TCPv6",
            (sockaddr::AF_INET6, DGRAM) => "UDPv6",
            (sockaddr::AF_UNIX, _) => "UNIX",
            (sockaddr::AF_NETLINK, _) => "NETLINK",
            _ => "socket",
        }
    }

    fn text(&self) -> String {
        match (&self.local, &self.remote) {
            (None, None) => format!("{}:[]", self.protocol()),
            (local, remote) => format!(
                "{}:[{}{}{}]",
                self.protocol(),
                local.as_deref().unwrap_or(""),
                if remote.is_some() { "->" } else { "" },
                remote.as_deref().unwrap_or("")
            ),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Process {
    fds: BTreeMap<i64, Description>,

    fresh: BTreeMap<i64, (Description, Option<Description>)>,

    stale: bool,

    read: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FdTable {
    processes: BTreeMap<Pid, Process>,
}

pub const FOLLOWED: &[&str] = &[
    "open",
    "open_nocancel",
    "creat",
    "openat",
    "openat_nocancel",
    "openat2",
    "open_by_handle_at",
    "open_tree",
    "fspick",
    "fsopen",
    "fsmount",
    "close",
    "close_nocancel",
    "close_range",
    "dup",
    "dup2",
    "dup3",
    "fcntl",
    "fcntl_nocancel",
    "socket",
    "connect",
    "connect_nocancel",
    "bind",
    "accept",
    "accept_nocancel",
    "accept4",
    "pipe",
    "pipe2",
    "socketpair",
    "eventfd",
    "eventfd2",
    "epoll_create",
    "epoll_create1",
    "timerfd_create",
    "signalfd",
    "signalfd4",
    "inotify_init",
    "inotify_init1",
    "memfd_create",
    "pidfd_open",
    "io_uring_setup",
    "userfaultfd",
    "perf_event_open",
    "fanotify_init",
    "landlock_create_ruleset",
    "memfd_secret",
    "pidfd_getfd",
    "chdir",
    "fchdir",
    "execve",
    "execveat",
];

#[must_use]
pub fn followed() -> std::collections::BTreeSet<super::model::SyscallId> {
    super::model::Abi::ALL
        .iter()
        .flat_map(|&abi| {
            FOLLOWED
                .iter()
                .filter_map(move |name| super::model::SyscallId::named(abi, name))
        })
        .collect()
}

const O_CLOEXEC: u64 = 0o2_000_000;
const SOCK_CLOEXEC: u64 = 0o2_000_000;
const F_DUPFD: u64 = 0;
const F_DUPFD_CLOEXEC: u64 = 1030;
const F_SETFD: u64 = 2;
const FD_CLOEXEC: u64 = 1;
const CLOSE_RANGE_CLOEXEC: u64 = 4;
const EINPROGRESS: u16 = 115;
const AT_FDCWD: i64 = -100;

fn resolve(process: &Process, dirfd: i64, path: &str) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }

    let Some(base) = process
        .fds
        .get(&dirfd)
        .map(|description| description.text.clone())
        .filter(|text| text.starts_with('/'))
    else {
        return path.to_owned();
    };

    let mut joined = base.trim_end_matches('/').to_owned();

    for part in path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        joined.push('/');
        joined.push_str(part);
    }

    if joined.is_empty() {
        joined.push('/');
    }

    joined
}

impl FdTable {
    pub fn seed(&mut self, process: Pid, fds: impl IntoIterator<Item = (i64, Description)>) {
        self.processes.insert(
            process,
            Process {
                fds: fds.into_iter().collect(),
                read: true,
                ..Process::default()
            },
        );
    }

    pub fn set(&mut self, process: Pid, fd: i64, description: Description) {
        self.processes
            .entry(process)
            .or_default()
            .fds
            .insert(fd, description);
    }

    #[must_use]
    pub fn resolve(&self, process: Pid, dirfd: i64, path: &str) -> String {
        let normalized_dirfd = if dirfd == -2 { AT_FDCWD } else { dirfd };
        self.processes.get(&process).map_or_else(
            || path.to_owned(),
            |known| resolve(known, normalized_dirfd, path),
        )
    }

    #[must_use]
    pub fn describe(&self, process: Pid, fd: i64) -> Option<&Description> {
        self.processes.get(&process)?.fds.get(&fd)
    }

    #[must_use]
    pub fn knows(&self, process: Pid) -> bool {
        self.processes
            .get(&process)
            .is_some_and(|process| process.read && !process.stale)
    }

    #[must_use]
    pub fn describe_before(&self, process: Pid, fd: i64) -> Option<&Description> {
        let process = self.processes.get(&process)?;
        match process.fresh.get(&fd) {
            Some((_, replaced)) => replaced.as_ref(),
            None => process.fds.get(&fd),
        }
    }

    pub fn stale(&self) -> impl Iterator<Item = Pid> + '_ {
        self.processes
            .iter()
            .filter(|(_, process)| process.stale)
            .map(|(&pid, _)| pid)
    }

    pub fn of(&self, process: Pid) -> impl Iterator<Item = (i64, &Description)> {
        self.processes
            .get(&process)
            .into_iter()
            .flat_map(|process| {
                process
                    .fds
                    .range(0..)
                    .map(|(&fd, description)| (fd, description))
            })
    }

    /// Advances descriptor state for `call` and reconciles any `fresh` snapshot that preceded it.
    ///
    /// When a tracer emits a `TraceEvent::Descriptor` with `made: true` right
    /// before the syscall that created the fd, `describe_before` still returns
    /// the previous entry while this method folds the snapshot's resolved path
    /// or device onto the new fd without overwriting richer socket endpoints.
    pub fn apply_call(&mut self, call: &SyscallEvent) {
        let fresh = self
            .processes
            .get_mut(&call.process)
            .map(|process| std::mem::take(&mut process.fresh))
            .unwrap_or_default();
        self.call(call);

        if let Some(process) = self.processes.get_mut(&call.process) {
            for (fd, (read, _)) in fresh {
                let Some(made) = process.fds.get_mut(&fd) else {
                    continue;
                };

                if matches!(made.kind, Kind::Socket(_)) {
                    continue;
                }

                if read.text.is_empty() {
                    made.cloexec = read.cloexec;
                    if let Kind::Device(device) = read.kind {
                        made.kind = Kind::Device(device);
                    }
                } else {
                    *made = read;
                }
            }
        }
    }

    pub fn apply(&mut self, event: &TraceEvent) {
        match event {
            TraceEvent::Call(call) => self.apply_call(call),
            TraceEvent::Spawn {
                parent,
                child,
                thread: false,
                ..
            } => {
                let copy = self.processes.get(parent).cloned().unwrap_or_default();
                self.processes.insert(Pid::led_by(*child), copy);
            }
            TraceEvent::Exec { process, .. } => {
                if let Some(table) = self.processes.get_mut(process) {
                    table.fds.retain(|_, description| !description.cloexec);
                }
            }
            TraceEvent::Exit { process, .. } => {
                self.processes.remove(process);
            }
            TraceEvent::Lost { .. } => {
                for process in self.processes.values_mut() {
                    process.stale = true;
                }
            }

            TraceEvent::Descriptor {
                process,
                fd,
                text,
                cloexec,
                device,
                made,
                ..
            } => self.descriptor(*process, *fd, text, *cloexec, *device, *made),
            TraceEvent::Spawn { .. }
            | TraceEvent::Signal { .. }
            | TraceEvent::ThreadExit { .. } => {}
        }
    }

    fn descriptor(
        &mut self,
        process: Pid,
        fd: i64,
        text: &Arc<str>,
        cloexec: bool,
        device: Option<super::model::Device>,
        made: bool,
    ) {
        let table = self.processes.entry(process).or_default();

        let known_socket = matches!(
            table.fds.get(&fd),
            Some(Description {
                kind: Kind::Socket(_),
                ..
            })
        );
        if known_socket && text.starts_with("socket:") {
            if let Some(description) = table.fds.get_mut(&fd) {
                description.cloexec = cloexec;
            }

            return;
        }

        let kind = device.map_or_else(
            || {
                if text.starts_with("pipe:") {
                    Kind::Pipe
                } else if text.starts_with("socket:") {
                    Kind::Socket(Socket::default())
                } else if text.starts_with('/') {
                    Kind::File
                } else {
                    Kind::Other
                }
            },
            Kind::Device,
        );
        let description = Description {
            text: text.clone(),
            kind,
            cloexec,
        };

        let replaced = table.fds.insert(fd, description.clone());
        if made {
            table.fresh.insert(fd, (description, replaced));
        } else {
            table.read = true;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per call that changes descriptors"
    )]
    fn call(&mut self, event: &SyscallEvent) {
        let Some(raw_name) = event.call.name() else {
            return;
        };
        let is_darwin = event.call.abi.is_darwin();
        let name = if is_darwin {
            raw_name.strip_suffix("_nocancel").unwrap_or(raw_name)
        } else {
            raw_name
        };
        let o_cloexec = if is_darwin { 0x0100_0000 } else { O_CLOEXEC };
        let f_dupfd_cloexec = if is_darwin { 67 } else { F_DUPFD_CLOEXEC };
        let einprogress = if is_darwin { 36 } else { EINPROGRESS };

        // Non-blocking `connect` returns `EINPROGRESS` while still binding the socket's remote endpoint.
        let in_progress =
            name == "connect" && event.outcome == Outcome::Failed(super::model::Errno(einprogress));
        let result = match event.outcome {
            Outcome::Returned(result) => result,
            _ if in_progress => 0,
            _ => return,
        };

        let process = self.processes.entry(event.process).or_default();
        let a = event.args;
        let fd = |word: u64| {
            let v = super::filter::fd_value(word);
            if is_darwin && v == -2 { AT_FDCWD } else { v }
        };
        let string = |arg: u8| {
            event.capture(arg).map(|capture| {
                String::from_utf8_lossy(capture.bytes.split(|&b| b == 0).next().unwrap_or_default())
                    .into_owned()
            })
        };

        let file =
            |process: &Process, dirfd: i64, path: Option<String>, cloexec: bool| Description {
                text: path
                    .map_or_else(|| "?".to_owned(), |path| resolve(process, dirfd, &path))
                    .into(),
                kind: Kind::File,
                cloexec,
            };
        let anonymous = |text: &str, cloexec: bool| Description {
            text: text.into(),
            kind: Kind::Other,
            cloexec,
        };

        match name {
            "open" | "creat" => {
                let cloexec = name == "open" && a[1] & o_cloexec != 0;
                let made = file(process, AT_FDCWD, string(0), cloexec);
                process.fds.insert(result, made);
            }
            "openat" => {
                let made = file(process, fd(a[0]), string(1), a[2] & o_cloexec != 0);
                process.fds.insert(result, made);
            }
            "openat2" | "open_by_handle_at" | "open_tree" | "fspick" | "fsopen" | "fsmount" => {
                let path = if name == "openat2" || name == "open_tree" || name == "fspick" {
                    string(1)
                } else {
                    None
                };

                let made = file(process, fd(a[0]), path, false);
                process.fds.insert(result, made);
            }
            "chdir" => {
                if let Some(path) = string(0) {
                    let directory = resolve(process, AT_FDCWD, &path);
                    process
                        .fds
                        .insert(AT_FDCWD, file(process, AT_FDCWD, Some(directory), false));
                }
            }
            "fchdir" => match process.fds.get(&fd(a[0])).cloned() {
                Some(directory) => {
                    process.fds.insert(AT_FDCWD, directory);
                }
                None => {
                    process.fds.remove(&AT_FDCWD);
                }
            },
            "close" => {
                process.fds.remove(&fd(a[0]));
            }
            "close_range" => {
                let (first, last) = (a[0], a[1]);
                if a[2] & CLOSE_RANGE_CLOEXEC != 0 {
                    for (&number, description) in &mut process.fds {
                        if (first..=last).contains(&number.unsigned_abs()) {
                            description.cloexec = true;
                        }
                    }
                } else {
                    process
                        .fds
                        .retain(|&number, _| !(first..=last).contains(&number.unsigned_abs()));
                }
            }
            "dup" | "dup2" | "dup3" => {
                let copy = process.fds.get(&fd(a[0])).cloned();
                let cloexec = name == "dup3" && a[2] & O_CLOEXEC != 0;

                match copy {
                    Some(description) => {
                        process.fds.insert(
                            result,
                            Description {
                                cloexec,
                                ..description
                            },
                        );
                    }
                    None => {
                        process.fds.remove(&result);
                    }
                }
            }
            "fcntl" if a[1] == F_DUPFD || a[1] == f_dupfd_cloexec => {
                let copy = process.fds.get(&fd(a[0])).cloned();
                if let Some(description) = copy {
                    process.fds.insert(
                        result,
                        Description {
                            cloexec: a[1] == f_dupfd_cloexec,
                            ..description
                        },
                    );
                }
            }
            "fcntl" if a[1] == F_SETFD => {
                if let Some(description) = process.fds.get_mut(&fd(a[0])) {
                    description.cloexec = a[2] & FD_CLOEXEC != 0;
                }
            }
            "socket" => {
                #[expect(clippy::cast_possible_truncation, reason = "the kernel reads ints")]
                let raw_family = a[0] as u16;
                let family = if is_darwin && raw_family == sockaddr::DARWIN_AF_INET6 {
                    sockaddr::AF_INET6
                } else {
                    raw_family
                };
                #[expect(clippy::cast_possible_truncation, reason = "the kernel reads ints")]
                let socket = Socket {
                    family,
                    kind: (a[1] & 0xf) as u32,
                    ..Socket::default()
                };

                process.fds.insert(
                    result,
                    Description {
                        text: socket.text().into(),
                        kind: Kind::Socket(socket),
                        cloexec: !is_darwin && a[1] & SOCK_CLOEXEC != 0,
                    },
                );
            }
            "connect" | "bind" => Self::address(process, fd(a[0]), event, 1, name == "connect"),
            "accept" | "accept4" => {
                let listener = process.fds.get(&fd(a[0])).cloned();
                let mut socket = match listener.map(|description| description.kind) {
                    Some(Kind::Socket(socket)) => Socket {
                        remote: None,
                        ..socket
                    },
                    _ => Socket::default(),
                };

                socket.remote = event
                    .capture(1)
                    .and_then(|capture| SocketAddress::parse_for(event.call.abi, &capture.bytes))
                    .map(|address| address.endpoint());
                let cloexec = !is_darwin && name == "accept4" && a[3] & SOCK_CLOEXEC != 0;
                process.fds.insert(
                    result,
                    Description {
                        text: socket.text().into(),
                        kind: Kind::Socket(socket),
                        cloexec,
                    },
                );
            }
            "pipe" if is_darwin => {
                // Darwin BSD `pipe(void)` takes zero pointer arguments and returns
                // `(read_fd, write_fd)` in `(x0, x1)`; we at least record `result` (`x0`).
                process.fds.insert(
                    result,
                    Description {
                        text: "pipe:[]".into(),
                        kind: Kind::Pipe,
                        cloexec: false,
                    },
                );
            }
            "pipe" | "pipe2" | "socketpair" => {
                let arg = if name == "socketpair" { 3 } else { 0 };
                let cloexec = match name {
                    "pipe2" => a[1] & O_CLOEXEC != 0,
                    "socketpair" => a[1] & SOCK_CLOEXEC != 0,
                    _ => false,
                };

                if let Some(capture) = event.capture(arg)
                    && let Some(pair) = capture.bytes.first_chunk::<8>()
                {
                    for half in pair.as_chunks::<4>().0 {
                        let number = i64::from(i32::from_le_bytes(*half));
                        let (text, kind) = if name == "socketpair" {
                            (
                                "UNIX:[]",
                                Kind::Socket(Socket {
                                    family: sockaddr::AF_UNIX,
                                    ..Socket::default()
                                }),
                            )
                        } else {
                            ("pipe:[]", Kind::Pipe)
                        };

                        process.fds.insert(
                            number,
                            Description {
                                text: text.into(),
                                kind,
                                cloexec,
                            },
                        );
                    }
                }
            }
            "eventfd" | "eventfd2" => {
                process.fds.insert(
                    result,
                    anonymous(
                        "anon_inode:[eventfd]",
                        name == "eventfd2" && a[1] & O_CLOEXEC != 0,
                    ),
                );
            }
            "epoll_create" | "epoll_create1" => {
                process.fds.insert(
                    result,
                    anonymous(
                        "anon_inode:[eventpoll]",
                        name == "epoll_create1" && a[0] & O_CLOEXEC != 0,
                    ),
                );
            }
            "timerfd_create" => {
                process.fds.insert(
                    result,
                    anonymous("anon_inode:[timerfd]", a[1] & O_CLOEXEC != 0),
                );
            }
            "signalfd" | "signalfd4" => {
                process.fds.insert(
                    result,
                    anonymous(
                        "anon_inode:[signalfd]",
                        name == "signalfd4" && a[3] & O_CLOEXEC != 0,
                    ),
                );
            }
            "inotify_init" | "inotify_init1" => {
                process.fds.insert(
                    result,
                    anonymous(
                        "anon_inode:inotify",
                        name == "inotify_init1" && a[0] & O_CLOEXEC != 0,
                    ),
                );
            }
            "memfd_create" => {
                let text = format!("/memfd:{} (deleted)", string(0).unwrap_or_default());
                process.fds.insert(result, anonymous(&text, a[1] & 1 != 0));
            }
            "pidfd_open" => {
                process
                    .fds
                    .insert(result, anonymous("anon_inode:[pidfd]", true));
            }
            "io_uring_setup" => {
                process
                    .fds
                    .insert(result, anonymous("anon_inode:[io_uring]", false));
            }

            "userfaultfd"
            | "perf_event_open"
            | "fanotify_init"
            | "landlock_create_ruleset"
            | "memfd_secret"
            | "pidfd_getfd" => {
                process
                    .fds
                    .entry(result)
                    .or_insert_with(|| anonymous("?", false));
            }
            _ => {}
        }
    }

    fn address(process: &mut Process, fd: i64, event: &SyscallEvent, arg: u8, remote: bool) {
        let Some(address) = event
            .capture(arg)
            .and_then(|capture| SocketAddress::parse_for(event.call.abi, &capture.bytes))
        else {
            return;
        };

        if let Some(description) = process.fds.get_mut(&fd)
            && let Kind::Socket(socket) = &mut description.kind
        {
            if remote {
                socket.remote = Some(address.endpoint());
            } else {
                socket.local = Some(address.endpoint());
            }

            description.text = socket.text().into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Abi, Capture, CaptureState, EventFlags, ReadAt, SyscallId, Tid};

    fn call(name: &str, args: &[u64], result: i64, captured: Vec<(u8, &[u8])>) -> TraceEvent {
        let mut words = [0; 6];
        words[..args.len()].copy_from_slice(args);
        TraceEvent::Call(SyscallEvent {
            thread: Tid::new(7),
            process: Pid::new(7),
            call: SyscallId::named(Abi::X86_64, name).expect(name),
            args: words,
            captured: captured
                .into_iter()
                .map(|(arg, bytes)| Capture {
                    arg,
                    when: ReadAt::Exit,
                    state: CaptureState::Complete,
                    bytes: bytes.into(),
                })
                .collect(),
            outcome: Outcome::of_return(result),
            entered: Some(1),
            exited: Some(2),
            stack: None,
            flags: EventFlags::default(),
        })
    }

    fn text(table: &FdTable, fd: i64) -> Option<String> {
        table
            .describe(Pid::new(7), fd)
            .map(|description| description.text.to_string())
    }

    #[test]
    fn opens_dups_closes_and_exec_follow_the_kernel() {
        let mut table = FdTable::default();
        table.apply(&call(
            "openat",
            &[u64::MAX - 99, 0, O_CLOEXEC],
            3,
            vec![(1, b"/etc/hosts\0")],
        ));
        table.apply(&call("dup3", &[3, 9, 0], 9, vec![]));
        table.apply(&call(
            "openat",
            &[u64::MAX - 99, 0, 0],
            -2,
            vec![(1, b"/missing\0")],
        ));
        assert_eq!(text(&table, 3).as_deref(), Some("/etc/hosts"));
        assert_eq!(text(&table, 9).as_deref(), Some("/etc/hosts"));
        assert_eq!(text(&table, 4), None);

        table.apply(&TraceEvent::Exec {
            thread: Tid::new(7),
            process: Pid::new(7),
            time: 3,
            path: "/bin/true".into(),
        });
        assert_eq!(text(&table, 3), None, "close-on-exec");
        assert_eq!(text(&table, 9).as_deref(), Some("/etc/hosts"));

        table.apply(&call(
            "close_range",
            &[5, u64::from(u32::MAX), 0],
            0,
            vec![],
        ));
        assert_eq!(text(&table, 9), None);

        table.apply(&TraceEvent::Descriptor {
            process: Pid::new(7),
            fd: 4,
            time: 4,
            text: "/home/user/notes".into(),
            cloexec: false,
            device: None,
            made: true,
        });
        assert_eq!(
            table.describe_before(Pid::new(7), 4),
            None,
            "made by the next call"
        );
        table.apply(&call(
            "openat",
            &[u64::MAX - 99, 0, 0],
            4,
            vec![(1, b"notes\0")],
        ));
        assert_eq!(text(&table, 4).as_deref(), Some("/home/user/notes"));
        table.apply(&call(
            "openat",
            &[u64::MAX - 99, 0, 0],
            5,
            vec![(1, b"notes\0")],
        ));
        assert_eq!(text(&table, 5).as_deref(), Some("notes"), "only once");
    }

    #[test]
    fn sockets_gather_their_endpoints_and_children_inherit() {
        let mut table = FdTable::default();
        table.apply(&call("socket", &[2, 1, 0], 5, vec![]));
        let address = [2, 0, 0x15, 0x38, 10, 0, 3, 9, 0, 0, 0, 0, 0, 0, 0, 0];
        table.apply(&call("connect", &[5, 0, 16], -111, vec![(1, &address)]));
        assert_eq!(
            text(&table, 5).as_deref(),
            Some("TCP:[]"),
            "a failed call changes nothing"
        );
        table.apply(&call("connect", &[5, 0, 16], -115, vec![(1, &address)]));
        assert_eq!(text(&table, 5).as_deref(), Some("TCP:[->10.0.3.9:5432]"));

        table.apply(&TraceEvent::Spawn {
            parent_thread: Tid::new(7),
            parent: Pid::new(7),
            child: Tid::new(8),
            thread: false,
            time: 4,
        });
        assert_eq!(
            table
                .describe(Pid::new(8), 5)
                .map(|d| d.text.to_string())
                .as_deref(),
            Some("TCP:[->10.0.3.9:5432]")
        );

        let fds = [3, 0, 0, 0, 4, 0, 0, 0];
        table.apply(&call("pipe2", &[0, 0], 0, vec![(0, &fds)]));
        assert_eq!(text(&table, 4).as_deref(), Some("pipe:[]"));

        table.apply(&TraceEvent::Lost {
            time: 5,
            count: 1,
            why: crate::Loss::Dropped,
        });
        assert_eq!(
            table.stale().collect::<Vec<_>>(),
            [Pid::new(7), Pid::new(8)]
        );
    }
}
