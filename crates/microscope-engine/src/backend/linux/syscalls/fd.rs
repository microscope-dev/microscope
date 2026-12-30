//! Linux `/proc/<pid>/fd` descriptor assembly shared by `bpf` and `ptrace`
//! syscall tracers.

use crate::syscalls::specs::{self, Ret};
use crate::syscalls::{self as syscalls, Capture, Device, Outcome, ReadAt, SyscallId, TraceEvent};

use super::{Sink, monotonic};

pub(super) const AT_FDCWD: i64 = -100;

pub(super) fn descriptor(process: u32, fd: i64, time: u64, made: bool) -> Option<TraceEvent> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if fd == AT_FDCWD {
        let link = std::fs::read_link(format!("/proc/{process}/cwd")).ok()?;
        return Some(TraceEvent::Descriptor {
            process: syscalls::Pid::new(process),
            fd,
            time,
            text: link.to_string_lossy().into(),
            cloexec: false,
            device: None,
            made,
        });
    }

    let path = format!("/proc/{process}/fd/{fd}");
    let link = std::fs::read_link(&path).ok()?;
    let cloexec = super::super::proc_status::fd_is_cloexec(process, fd);
    let device = std::fs::metadata(&path).ok().and_then(|metadata| {
        let kind = metadata.file_type();
        (kind.is_char_device() || kind.is_block_device()).then(|| Device {
            block: kind.is_block_device(),
            major: nix::sys::stat::major(metadata.rdev())
                .try_into()
                .unwrap_or(0),
            minor: nix::sys::stat::minor(metadata.rdev())
                .try_into()
                .unwrap_or(0),
        })
    });
    Some(TraceEvent::Descriptor {
        process: syscalls::Pid::new(process),
        fd,
        time,
        text: link.to_string_lossy().into(),
        cloexec,
        device,
        made,
    })
}

pub(super) fn made_descriptors(
    process: u32,
    call: SyscallId,
    outcome: Outcome,
    captured: &[Capture],
    time: u64,
) -> Vec<TraceEvent> {
    let mut fds = Vec::new();
    match outcome {
        Outcome::Returned(fd) if specs::spec(call).is_some_and(|spec| spec.ret == Ret::Fd) => {
            fds.push(fd);
        }
        Outcome::Returned(0) if matches!(call.name(), Some("chdir" | "fchdir")) => {
            fds.push(AT_FDCWD);
        }
        Outcome::Returned(0) if matches!(call.name(), Some("pipe" | "pipe2" | "socketpair")) => {
            if let Some(pair) = captured.iter().find(|capture| capture.when == ReadAt::Exit) {
                for at in [0, 4] {
                    let fd = pair
                        .bytes
                        .get(at..at + 4)
                        .and_then(|bytes| bytes.try_into().ok());
                    fds.extend(fd.map(|fd| i64::from(i32::from_le_bytes(fd))));
                }
            }
        }
        _ => {}
    }

    fds.into_iter()
        .filter_map(|fd| descriptor(process, fd, time, true))
        .collect()
}

pub fn seed_descriptors(process: u32, sink: &mut dyn Sink) {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{process}/fd")) else {
        return;
    };

    let time = monotonic();
    let mut fds: Vec<i64> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    fds.sort_unstable();
    for fd in std::iter::once(AT_FDCWD).chain(fds) {
        if let Some(event) = descriptor(process, fd, time, false) {
            sink.event(event);
        }
    }
}
