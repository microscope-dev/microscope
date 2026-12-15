//! Decodes BPF ring-buffer records into `TraceEvent`s and folds kernel stat maps.

use std::collections::BTreeMap;
use std::sync::Arc;

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::abi::{
    CALL_EXIT_SKIPPED, CALL_PROCESS_EXITED, CALL_STACK_LOST, RECORD_CALL, RECORD_ENTRY,
    RECORD_EXEC, RECORD_EXIT, RECORD_FILE, RECORD_GO_STACK, RECORD_HANDOFF, RECORD_PY_STACK,
    RECORD_SIGNAL, RECORD_SPAWN, RECORD_STACK, RECORD_V8_STACK, RawCallRecord, RawCaptureHeader,
    RawErrnoKey, RawExecRecord, RawExitRecord, RawFileRecord, RawHandoffRecord, RawRecord,
    RawSignalRecord, RawSpawnRecord, RawStackRecord, RawStatValue, SIGNAL_INFO_LOST, abi_of,
    call_of, errno_slot,
};
use crate::capture::records::Truncation;
use crate::syscalls::stats::Folded;
use crate::syscalls::{
    CallStack, Capture, CaptureState, Device, EventFlags, Outcome, Pid, ProcessEnd, ReadAt,
    SyscallEvent, SyscallId, SyscallStats, Tid, TraceEvent,
};
use crate::unwind::DwarfRegister;

const PIPEFS_MAGIC: u64 = 0x5049_5045;
const SOCKFS_MAGIC: u64 = 0x534f_434b;
const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;
const S_IFMT: u32 = 0o170_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFBLK: u32 = 0o060_000;

pub(super) const CALL_EVENT_FLAGS: u8 = EventFlags::ENTRY_UNSEEN.0
    | EventFlags::ABI_UNCERTAIN.0
    | EventFlags::KEPT_FAILED.0
    | EventFlags::KEPT_SLOW.0;

pub(super) fn lost_stack() -> CallStack {
    CallStack {
        addresses: Arc::from([]),
        truncated: Some(Truncation::NoStack as u8),
        interpreted: Arc::from([]),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Call(SyscallEvent),

    Entry(SyscallEvent),
    Event(TraceEvent),

    Handoff {
        former: Tid,
        thread: Tid,
        process: Pid,
        entered: u64,
    },

    Stack(SampledStack),

    Python {
        thread: Tid,
        record: Vec<u8>,
    },
}

impl Record {
    pub(super) fn time(&self) -> Option<u64> {
        match self {
            Self::Call(call) | Self::Entry(call) => Some(call.time()),
            Self::Stack(stack) => stack.entered,
            Self::Event(TraceEvent::Descriptor { .. })
            | Self::Handoff { .. }
            | Self::Python { .. } => None,
            Self::Event(event) => Some(event.time()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledStack {
    pub thread: Tid,
    pub process: Pid,

    pub entered: Option<u64>,

    pub interpreted: bool,

    pub registers: [(DwarfRegister, u64); 17],

    pub chain: Vec<u64>,

    pub copy: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("a record of {0} bytes is shorter than its header says")]
    Short(usize),

    #[error("unknown record kind {0}")]
    Kind(u32),

    #[error("a call record names ABI {0}")]
    Abi(u8),

    #[error("a capture of argument {0} is malformed")]
    Capture(u8),

    #[error("a call record names call number {0:#x}")]
    Number(u32),
}

fn read<T: FromBytes + KnownLayout + Immutable>(bytes: &[u8]) -> Result<T, DecodeError> {
    T::read_from_prefix(bytes)
        .map(|(value, _)| value)
        .map_err(|_| DecodeError::Short(bytes.len()))
}

#[must_use]
pub const fn process_end(code: i32) -> ProcessEnd {
    let signal = code & 0x7f;
    if signal == 0 {
        ProcessEnd::Exited((code >> 8) & 0xff)
    } else {
        ProcessEnd::Killed {
            signal,
            core: code & 0x80 != 0,
        }
    }
}

#[must_use]
pub fn encode_call(
    thread: u32,
    process: u32,
    call: SyscallId,
    args: [u64; 6],
    returned: Option<i64>,
    (entered, exited): (u64, u64),
) -> Vec<u8> {
    let record = RawCallRecord {
        header: RawRecord {
            kind: RECORD_CALL,
            size: u32::try_from(size_of::<RawCallRecord>()).unwrap_or(u32::MAX),
            tid: thread,
            tgid: process,
        },
        entered,
        exited,
        ret: returned.unwrap_or(0),
        args,
        nr: call.number,
        abi: u8::try_from(errno_slot(call) >> 10).unwrap_or(u8::MAX),
        flags: if returned.is_some() {
            0
        } else {
            CALL_PROCESS_EXITED
        },
        captures: 0,
    };

    record.as_bytes().to_vec()
}

pub fn decode(bytes: &[u8]) -> Result<Record, DecodeError> {
    let header: RawRecord = read(bytes)?;
    let size = usize::try_from(header.size).unwrap_or(usize::MAX);
    let bytes = bytes.get(..size).ok_or(DecodeError::Short(bytes.len()))?;
    match header.kind {
        RECORD_CALL | RECORD_ENTRY => call_record(header, bytes),
        RECORD_SPAWN => {
            let raw: RawSpawnRecord = read(bytes)?;
            Ok(Record::Event(TraceEvent::Spawn {
                parent_thread: Tid::new(header.tid),
                parent: Pid::new(header.tgid),
                child: Tid::new(raw.child),
                thread: raw.child_tgid == header.tgid,
                time: raw.time,
            }))
        }
        RECORD_EXEC => {
            let raw: RawExecRecord = read(bytes)?;
            let start = size_of::<RawExecRecord>();
            let path = bytes
                .get(start..start + raw.len as usize)
                .ok_or(DecodeError::Short(bytes.len()))?;
            Ok(Record::Event(TraceEvent::Exec {
                thread: Tid::new(header.tid),
                process: Pid::new(header.tgid),
                time: raw.time,
                path: String::from_utf8_lossy(path).into(),
            }))
        }
        RECORD_HANDOFF => {
            let raw: RawHandoffRecord = read(bytes)?;
            Ok(Record::Handoff {
                former: Tid::new(raw.former),
                thread: Tid::new(header.tid),
                process: Pid::new(header.tgid),
                entered: raw.entered,
            })
        }
        RECORD_EXIT => {
            let raw: RawExitRecord = read(bytes)?;
            Ok(Record::Event(if raw.last == 0 {
                TraceEvent::ThreadExit {
                    thread: Tid::new(header.tid),
                    process: Pid::new(header.tgid),
                    time: raw.time,
                    end: process_end(raw.code),
                }
            } else {
                TraceEvent::Exit {
                    process: Pid::new(header.tgid),
                    time: raw.time,
                    end: process_end(raw.code),
                }
            }))
        }
        RECORD_SIGNAL => {
            let raw: RawSignalRecord = read(bytes)?;
            let word = |at: usize| {
                raw.info
                    .get(at..at + 4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map_or(0, i32::from_le_bytes)
            };
            let code = (raw.flags & SIGNAL_INFO_LOST == 0).then(|| word(8));

            let sender = code
                .is_some_and(|code| code <= 0 && code != -2)
                .then(|| u32::try_from(word(16)).ok().map(Pid::new))
                .flatten();

            let info = code.map(|_| {
                let mut info = [0_u8; 128];
                for (to, from) in info.iter_mut().zip(raw.info) {
                    *to = from;
                }
                Arc::from(&info[..])
            });
            Ok(Record::Event(TraceEvent::Signal {
                thread: Tid::new(header.tid),
                process: Pid::new(header.tgid),
                time: raw.time,
                signal: raw.signal,
                code,
                sender,
                info,
                stack: (raw.flags & u32::from(CALL_STACK_LOST) != 0).then(lost_stack),
            }))
        }
        RECORD_STACK => stack_record(header, bytes),
        RECORD_PY_STACK | RECORD_V8_STACK | RECORD_GO_STACK => Ok(Record::Python {
            thread: Tid::new(header.tid),
            record: bytes.to_vec(),
        }),
        RECORD_FILE => {
            let raw: RawFileRecord = read(bytes)?;
            let start = size_of::<RawFileRecord>();
            let name = bytes
                .get(start..start + raw.len as usize)
                .ok_or(DecodeError::Short(bytes.len()))?;
            Ok(Record::Event(descriptor(Pid::new(header.tgid), &raw, name)))
        }
        kind => Err(DecodeError::Kind(kind)),
    }
}

fn stack_record(header: RawRecord, bytes: &[u8]) -> Result<Record, DecodeError> {
    let raw: RawStackRecord = read(bytes)?;
    let start = size_of::<RawStackRecord>();
    let chain_end = start + raw.frames as usize * 8;
    let chain = bytes
        .get(start..chain_end)
        .ok_or(DecodeError::Short(bytes.len()))?;
    let copy = bytes
        .get(chain_end..chain_end + raw.copied as usize)
        .ok_or(DecodeError::Short(bytes.len()))?;
    let mut number = 0;
    let registers = raw.regs.map(|value| {
        let register = (DwarfRegister::new(number), value);
        number += 1;
        register
    });
    Ok(Record::Stack(SampledStack {
        thread: Tid::new(header.tid),
        process: Pid::new(header.tgid),
        entered: (raw.entered != 0).then_some(raw.entered),
        interpreted: raw.interpreted != 0,
        registers,
        chain: chain
            .as_chunks::<8>()
            .0
            .iter()
            .map(|word| u64::from_le_bytes(*word))
            .collect(),
        copy: copy.to_vec(),
    }))
}

fn call_record(header: RawRecord, bytes: &[u8]) -> Result<Record, DecodeError> {
    let raw: RawCallRecord = read(bytes)?;
    let abi = abi_of(raw.abi).ok_or(DecodeError::Abi(raw.abi))?;
    if raw.nr >= 1024 {
        return Err(DecodeError::Number(raw.nr));
    }
    let mut captured = Vec::with_capacity(usize::from(raw.captures));
    let mut at = size_of::<RawCallRecord>();
    for _ in 0..raw.captures {
        let capture: RawCaptureHeader =
            read(bytes.get(at..).ok_or(DecodeError::Short(bytes.len()))?)?;
        let start = at + size_of::<RawCaptureHeader>();
        let len = capture.len as usize;
        let data = bytes
            .get(start..start + len)
            .ok_or(DecodeError::Capture(capture.arg))?;
        captured.push(Capture {
            arg: capture.arg,
            when: if capture.when == 0 {
                ReadAt::Entry
            } else {
                ReadAt::Exit
            },
            state: match capture.state {
                0 => CaptureState::Complete,
                1 => CaptureState::Truncated {
                    wanted: capture.wanted,
                },
                2 => CaptureState::Unreadable,
                _ => return Err(DecodeError::Capture(capture.arg)),
            },
            bytes: Arc::from(data),
        });
        at = start + len.next_multiple_of(8);
    }

    let unseen = raw.flags & EventFlags::ENTRY_UNSEEN.0 != 0;
    let call = SyscallId::new(abi, raw.nr);

    let ends = call
        .name()
        .is_some_and(|name| matches!(name, "exit" | "exit_group" | "execve" | "execveat"));
    let exited_inside = raw.flags & CALL_PROCESS_EXITED != 0 && ends;
    let skipped = raw.flags & (CALL_EXIT_SKIPPED | CALL_PROCESS_EXITED) != 0 && !exited_inside;

    let event = SyscallEvent {
        thread: Tid::new(header.tid),
        process: Pid::new(header.tgid),
        call,
        args: raw.args,
        captured,
        outcome: if header.kind == RECORD_ENTRY {
            Outcome::Unfinished
        } else if exited_inside {
            Outcome::ProcessExited
        } else if skipped {
            Outcome::Unavailable
        } else {
            Outcome::of_return(raw.ret)
        },
        entered: (!unseen).then_some(raw.entered),
        exited: (header.kind == RECORD_CALL && !exited_inside && !skipped).then_some(raw.exited),
        stack: (raw.flags & CALL_STACK_LOST != 0).then(lost_stack),
        flags: EventFlags(raw.flags & CALL_EVENT_FLAGS),
    };

    Ok(if header.kind == RECORD_ENTRY {
        Record::Entry(event)
    } else {
        Record::Call(event)
    })
}

fn descriptor(process: Pid, raw: &RawFileRecord, name: &[u8]) -> TraceEvent {
    let name = String::from_utf8_lossy(name);
    let text = match raw.magic {
        PIPEFS_MAGIC => format!("pipe:[{}]", raw.ino),
        SOCKFS_MAGIC => format!("socket:[{}]", raw.ino),
        ANON_INODE_FS_MAGIC => format!("anon_inode:{name}"),
        _ => String::new(),
    };

    let kind = raw.mode & S_IFMT;
    let device = (kind == S_IFCHR || kind == S_IFBLK).then_some(Device {
        block: kind == S_IFBLK,
        major: raw.rdev >> 20,
        minor: raw.rdev & 0xf_ffff,
    });
    TraceEvent::Descriptor {
        process,
        fd: i64::from(raw.fd),
        time: 0,
        text: text.into(),
        cloexec: raw.cloexec != 0,
        device,
        made: true,
    }
}

#[must_use]
pub fn fold(
    process: Pid,
    stats: impl IntoIterator<Item = (u32, u32, SyscallId, RawStatValue)>,
    errnos: impl IntoIterator<Item = (RawErrnoKey, u64)>,
) -> Folded {
    let key = |tgid: u32, tid: u32, call| {
        let owner = if tgid == 0 { process } else { Pid::new(tgid) };
        (owner, Tid::new(tid), call)
    };

    let mut folded = Folded::default();
    for (tgid, tid, call, value) in stats {
        folded
            .by_call
            .entry(key(tgid, tid, call))
            .or_default()
            .merge(&SyscallStats {
                calls: value.calls,
                errors: value.errors,
                errors_by_errno: BTreeMap::new(),
                timed: value.timed,
                total_ns: value.total_ns,
                min_ns: value.min_ns,
                max_ns: value.max_ns,
                log2_ns: value.log2_ns.to_vec(),
                bytes: value.bytes,
            });
    }

    for (which, count) in errnos {
        let (Some(call), Ok(errno)) = (call_of(which.slot), u16::try_from(which.err)) else {
            continue;
        };

        if count > 0 {
            *folded
                .by_call
                .entry(key(which.tgid, which.tid, call))
                .or_default()
                .errors_by_errno
                .entry(errno)
                .or_default() += count;
        }
    }

    folded
}
