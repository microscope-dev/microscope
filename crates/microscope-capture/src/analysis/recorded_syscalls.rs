//! Rebuilds chronological `TraceEvent` streams and call-site attributions from
//! capture syscall, note, and stat tables.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use microscope_primitives::rust_std::{standard_library_function, standard_library_str};

use super::keys::{address_name, module_basename};
use crate::capture::Capture;
use crate::capture::records::{
    self, AccountKind, CallOutcome, FrameKind, NONE, NoteKind, Truncation, UNSEEN,
    note_flags as flags,
};
use crate::syscalls::stats::{Folded, SyscallStats, bytes_moved};
use crate::syscalls::{
    Abi, Device, Errno, EventFlags, Loss, Losses, Outcome, Pid, ProcessEnd, SyscallEvent,
    SyscallId, Tid, TraceEvent,
};

const C_LIBRARY: [&str; 7] = [
    "libc.so",
    "libpthread.so",
    "ld-linux",
    "ld-musl",
    "libc.musl",
    "libsystem_",
    "dyld",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub event: TraceEvent,
    pub stack: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordedSyscalls {
    pub events: Vec<RecordedEvent>,
    pub counted: Folded,
    pub lost: Losses,
}

impl RecordedSyscalls {
    #[must_use]
    pub fn stats(&self) -> Folded {
        let mut folded = self.counted.clone();
        for event in &self.events {
            if let TraceEvent::Call(call) = &event.event
                && !call.flags.kept()
            {
                folded.add(call);
            }
        }
        folded
    }

    /// Returns a view of these recorded syscalls retaining only entries whose
    /// `(pid, tid)` satisfies `keep`.
    #[must_use]
    pub fn filter_threads(&self, mut keep: impl FnMut(Pid, Tid) -> bool) -> Self {
        let mut counted = Folded::default();
        for (&(pid, tid, call), stats) in &self.counted.by_call {
            if keep(pid, tid) {
                counted
                    .by_call
                    .entry((pid, tid, call))
                    .or_default()
                    .merge(stats);
            }
        }

        let events = self
            .events
            .iter()
            .filter(|recorded| match &recorded.event {
                TraceEvent::Call(call) => keep(call.process, call.thread),
                TraceEvent::Signal {
                    process, thread, ..
                }
                | TraceEvent::Exec {
                    process, thread, ..
                }
                | TraceEvent::ThreadExit {
                    process, thread, ..
                } => keep(*process, *thread),
                TraceEvent::Spawn {
                    parent,
                    parent_thread,
                    ..
                } => keep(*parent, *parent_thread),
                TraceEvent::Exit { .. }
                | TraceEvent::Descriptor { .. }
                | TraceEvent::Lost { .. } => false,
            })
            .cloned()
            .collect();

        Self {
            events,
            counted,
            lost: self.lost,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyscallPlace<'a> {
    pub function: &'a str,
    pub file: &'a str,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyscallFrame {
    pub function: String,
    pub place: Option<(String, u32)>,
    pub interpreted: bool,
}

#[must_use]
pub const fn has_syscalls(capture: &Capture) -> bool {
    !capture.syscalls.is_empty()
        || !capture.syscall_notes.is_empty()
        || !capture.syscall_stats.is_empty()
}

#[must_use]
pub fn syscalls_lost(capture: &Capture) -> Losses {
    let account = |kind: AccountKind| capture.account(kind as u32);
    Losses {
        dropped: account(AccountKind::SyscallsLost),
        unseen: account(AccountKind::SyscallsUnseen),
        capped: account(AccountKind::SyscallsCapped),
        overflowed: account(AccountKind::SyscallsOverflowed),
        skipped: account(AccountKind::SyscallsSkipped),
    }
}

#[must_use]
pub fn syscall_count(capture: &Capture) -> u64 {
    let kept = EventFlags::KEPT_FAILED.0 | EventFlags::KEPT_SLOW.0;
    capture
        .syscalls
        .iter()
        .filter(|call| call.flags & kept == 0)
        .count() as u64
        + capture
            .syscall_stats
            .iter()
            .map(|stats| stats.calls)
            .sum::<u64>()
}

#[must_use]
pub fn syscall_name(capture: &Capture, row: u32) -> String {
    capture.syscalls.get(row as usize).map_or_else(
        || "?".to_owned(),
        |call| {
            SyscallId {
                abi: Abi::from_index(call.abi),
                number: call.number,
            }
            .display_name()
            .into_owned()
        },
    )
}

#[expect(clippy::cast_possible_truncation, reason = "a status fits 16 bits")]
const fn end(status: i64) -> ProcessEnd {
    let status = status as i32;
    let signal = status & 0x7f;
    if signal == 0 {
        ProcessEnd::Exited((status >> 8) & 0xff)
    } else {
        ProcessEnd::Killed {
            signal,
            core: status & 0x80 != 0,
        }
    }
}

#[must_use]
pub fn extract_syscalls(capture: &Capture) -> RecordedSyscalls {
    let ids = |thread: u32| {
        capture
            .threads
            .get(thread as usize)
            .map_or((Tid::new(0), Pid::new(0)), |row| {
                let pid = capture.process(row.process).pid;
                (Tid::new(row.tid), Pid::new(pid))
            })
    };

    let pid = |process: u32| {
        capture
            .processes
            .get(process as usize)
            .map_or(Pid::new(0), |row| Pid::new(row.pid))
    };

    let blob = |start: u32, len: u32| capture.blob(start, len);
    let stack = |row: u32| (row != NONE).then_some(row);
    let mut events = Vec::with_capacity(capture.syscalls.len() + capture.syscall_notes.len());
    let mut notes = capture.syscall_notes.iter().peekable();

    for (index, call) in capture.syscalls.iter().enumerate() {
        while let Some(note) = notes.next_if(|note| note.calls as usize <= index) {
            events.push(decode_note(capture, note, &ids, &pid, &blob));
        }

        let (thread, process) = ids(call.thread);
        let outcome = match CallOutcome::from_number(call.outcome) {
            Some(CallOutcome::Returned) => Outcome::Returned(call.ret),
            Some(CallOutcome::Failed) => {
                Outcome::Failed(Errno(u16::try_from(-call.ret).unwrap_or(0)))
            }
            Some(CallOutcome::Unfinished) => Outcome::Unfinished,
            Some(CallOutcome::ProcessExited) => Outcome::ProcessExited,
            Some(CallOutcome::Unavailable) | None => Outcome::Unavailable,
        };

        let time = |time: i64| (time != UNSEEN).then(|| time.cast_unsigned());
        events.push(RecordedEvent {
            event: TraceEvent::Call(SyscallEvent {
                thread,
                process,
                call: SyscallId {
                    abi: Abi::from_index(call.abi),
                    number: call.number,
                },
                args: call.args,
                captured: records::captures(blob(call.captures, call.captures_len))
                    .unwrap_or_default(),
                outcome,
                entered: time(call.entered),
                exited: time(call.exited),
                stack: None,
                flags: EventFlags(call.flags),
            }),
            stack: stack(call.stack),
        });
    }

    for note in notes {
        events.push(decode_note(capture, note, &ids, &pid, &blob));
    }

    RecordedSyscalls {
        events,
        counted: kernel_counted(capture, &pid),
        lost: syscalls_lost(capture),
    }
}

fn kernel_counted(capture: &Capture, pid: &impl Fn(u32) -> Pid) -> Folded {
    let mut counted = Folded::default();

    for row in &capture.syscall_stats {
        let errnos = capture.stat_errnos(row);
        let stats = SyscallStats {
            calls: row.calls,
            errors: row.errors,
            errors_by_errno: errnos
                .iter()
                .map(|errno| (errno.errno, errno.count))
                .collect(),
            timed: row.timed,
            total_ns: row.total_ns,
            min_ns: row.min_ns,
            max_ns: row.max_ns,
            log2_ns: if row.timed == 0 {
                Vec::new()
            } else {
                row.log2_ns.to_vec()
            },
            bytes: row.bytes,
        };

        let call = SyscallId {
            abi: Abi::from_index(row.abi),
            number: row.number,
        };

        let thread = capture
            .threads
            .get(row.thread as usize)
            .map_or(Tid::new(0), |thread| Tid::new(thread.tid));
        counted
            .by_call
            .entry((pid(row.process), thread, call))
            .or_default()
            .merge(&stats);
    }

    counted
}

fn decode_note<'a>(
    capture: &Capture,
    note: records::SyscallNote,
    ids: &impl Fn(u32) -> (Tid, Pid),
    pid: &impl Fn(u32) -> Pid,
    blob: &impl Fn(u32, u32) -> &'a [u8],
) -> RecordedEvent {
    let time = note.time.cast_unsigned();
    let (thread, _) = ids(note.thread);
    let process = pid(note.process);
    let value = note.value;
    let text = || -> Arc<str> {
        if note.text == NONE {
            Arc::from("")
        } else {
            Arc::from(capture.string(note.text))
        }
    };

    let small = |value: i64| i32::try_from(value).unwrap_or(0);
    let extra = note.extra;
    let event = match NoteKind::from_number(note.kind) {
        Some(NoteKind::Signal) => {
            let bytes = blob(note.blob, note.blob_len);
            TraceEvent::Signal {
                thread,
                process,
                time,
                signal: small(value),
                #[expect(clippy::cast_possible_truncation, reason = "the low half")]
                code: (note.flags & flags::SIGNAL_CODE != 0)
                    .then_some((extra as u32).cast_signed()),
                sender: (note.flags & flags::SIGNAL_SENDER != 0)
                    .then(|| Pid::new(u32::try_from(extra >> 32).unwrap_or(0))),
                info: (!bytes.is_empty()).then(|| bytes.into()),
                stack: None,
            }
        }
        Some(NoteKind::Spawn) => TraceEvent::Spawn {
            parent_thread: thread,
            parent: process,
            child: Tid::new(u32::try_from(value).unwrap_or(0)),
            thread: note.flags & flags::SPAWN_THREAD != 0,
            time,
        },
        Some(NoteKind::Exec) => TraceEvent::Exec {
            thread,
            process,
            time,
            path: text(),
        },
        Some(NoteKind::Exit) => TraceEvent::Exit {
            process,
            time,
            end: end(value),
        },
        Some(NoteKind::ThreadExit) => TraceEvent::ThreadExit {
            thread,
            process,
            time,
            end: end(value),
        },
        Some(NoteKind::Descriptor) => TraceEvent::Descriptor {
            process,
            fd: value,
            time,
            text: text(),
            cloexec: note.flags & flags::FD_CLOEXEC != 0,
            #[expect(clippy::cast_possible_truncation, reason = "each part's bits")]
            device: (note.flags & flags::FD_DEVICE != 0).then_some(Device {
                block: extra >> 63 != 0,
                major: ((extra >> 32) as u32) & 0x7fff_ffff,
                minor: extra as u32,
            }),
            made: note.flags & flags::FD_MADE != 0,
        },
        Some(NoteKind::Lost) | None => TraceEvent::Lost {
            time,
            count: value.cast_unsigned(),
            why: match extra {
                1 => Loss::Unseen,
                2 => Loss::Capped,
                3 => Loss::Overflowed,
                4 => Loss::Skipped,
                _ => Loss::Dropped,
            },
        },
    };

    RecordedEvent {
        event,
        stack: (note.stack != NONE).then_some(note.stack),
    }
}

fn function_name(capture: &Capture, function: u32) -> &str {
    capture
        .functions
        .get(function as usize)
        .map_or("", |row| capture.string(row.name))
}

#[must_use]
pub fn stack_names(capture: &Capture, stack: u32) -> (Vec<String>, Option<String>) {
    let mut functions = Vec::new();
    let mut truncated = None;
    for frame in capture.stack_frames(stack) {
        let record = capture.frame(frame);
        if record.kind == FrameKind::Truncated as u8 {
            let reason =
                Truncation::from_number(record.address).map_or("unknown", Truncation::describe);
            truncated = Some(reason.to_owned());
            continue;
        }

        let lines = capture.frame_lines(frame);
        if lines.is_empty() {
            functions.push(address_name(capture, frame));
        }
        for line in lines {
            functions.push(function_name(capture, line.function).to_owned());
        }
    }
    (functions, truncated)
}

#[must_use]
pub fn syscall_frames(capture: &Capture, row: u32) -> Vec<SyscallFrame> {
    let mut frames = Vec::new();
    for frame in capture.stack_frames(row) {
        let record = capture.frame(frame);
        if record.kind == FrameKind::Truncated as u8 {
            continue;
        }

        let interpreted = record.kind == FrameKind::Interpreted as u8;
        let lines = capture.frame_lines(frame);
        if lines.is_empty() {
            frames.push(SyscallFrame {
                function: address_name(capture, frame),
                place: None,
                interpreted,
            });
        }

        for line in lines {
            let file = line.file;
            frames.push(SyscallFrame {
                function: function_name(capture, line.function).to_owned(),
                place: (file != NONE).then(|| (capture.string(file).to_owned(), line.number)),
                interpreted,
            });
        }
    }
    frames
}

#[must_use]
pub fn syscall_place(capture: &Capture, row: u32) -> Option<SyscallPlace<'_>> {
    let interpreted = |frame: &u32| {
        capture
            .frames
            .get(*frame as usize)
            .is_some_and(|frame| frame.kind == FrameKind::Interpreted as u8)
    };
    let place = |frame: u32| {
        let line = capture
            .frame_lines(frame)
            .iter()
            .find(|line| line.file != NONE && !standard_library_str(capture.string(line.file)))?;
        Some(SyscallPlace {
            function: function_name(capture, line.function),
            file: capture.string(line.file),
            line: line.number,
        })
    };

    capture
        .stack_frames(row)
        .filter(interpreted)
        .find_map(place)
        .or_else(|| capture.stack_frames(row).find_map(place))
}

fn caller_of_c_library(capture: &Capture, row: u32) -> Option<String> {
    let names: Vec<String> = capture
        .stack_frames(row)
        .filter(|&frame| {
            let record = capture.frame(frame);
            let module = record.module;
            record.kind != FrameKind::Truncated as u8
                && (module == NONE || {
                    let path = capture.string(capture.module(module).path);
                    let name = module_basename(path);
                    !C_LIBRARY.iter().any(|prefix| name.starts_with(prefix))
                })
        })
        .flat_map(|frame| {
            let lines = capture.frame_lines(frame);
            if lines.is_empty() {
                return vec![address_name(capture, frame)];
            }
            lines
                .iter()
                .map(|line| function_name(capture, line.function).to_owned())
                .collect()
        })
        .collect();

    let own = |name: &&String| !standard_library_function(name);
    names.iter().find(own).or_else(|| names.first()).cloned()
}

#[must_use]
pub fn syscall_site(capture: &Capture, row: u32) -> Option<String> {
    let Some(place) = syscall_place(capture, row) else {
        return caller_of_c_library(capture, row);
    };
    let file = module_basename(place.file);
    Some(format!("{} at {file}:{}", place.function, place.line))
}

#[must_use]
pub fn syscall_site_name(capture: &Capture, row: u32) -> String {
    syscall_site(capture, row).unwrap_or_else(|| {
        stack_names(capture, row)
            .0
            .into_iter()
            .next()
            .unwrap_or_else(|| "?".to_owned())
    })
}

#[must_use]
pub fn syscall_sites(
    capture: &Capture,
    syscalls: &RecordedSyscalls,
) -> BTreeMap<String, SyscallStats> {
    let mut names: HashMap<u32, String> = HashMap::new();
    let mut sites: BTreeMap<String, SyscallStats> = BTreeMap::new();

    for event in &syscalls.events {
        let TraceEvent::Call(call) = &event.event else {
            continue;
        };

        let site = event.stack.map_or_else(
            || "no stack".to_owned(),
            |row| {
                names
                    .entry(row)
                    .or_insert_with(|| syscall_site_name(capture, row))
                    .clone()
            },
        );
        sites
            .entry(site)
            .or_default()
            .add(call.outcome, call.duration(), bytes_moved(call));
    }

    sites
}
