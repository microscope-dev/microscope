use std::fmt;

use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::Signal as NixSignal;
use nix::unistd::Pid;

pub use crate::target::signals::{Signal, SignalPolicies, describe};

impl From<NixSignal> for Signal {
    fn from(signal: NixSignal) -> Self {
        Self::new(signal as i32).unwrap_or(Self::SIGTERM)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEvent {
    Exited(Pid, i32),

    Signaled(Pid, Signal, bool),

    Stopped(Pid, Signal),

    PtraceEvent(Pid, Signal, i32),

    PtraceSyscall(Pid),

    Continued(Pid),
}

impl WaitEvent {
    pub const fn pid(&self) -> Pid {
        match *self {
            Self::Exited(pid, _)
            | Self::Signaled(pid, _, _)
            | Self::Stopped(pid, _)
            | Self::PtraceEvent(pid, _, _)
            | Self::PtraceSyscall(pid)
            | Self::Continued(pid) => pid,
        }
    }

    pub fn decode(pid: Pid, status: i32) -> Result<Self, Errno> {
        let signal = |number| Signal::new(number).ok_or(Errno::EINVAL);
        if libc::WIFEXITED(status) {
            Ok(Self::Exited(pid, libc::WEXITSTATUS(status)))
        } else if libc::WIFSIGNALED(status) {
            Ok(Self::Signaled(
                pid,
                signal(libc::WTERMSIG(status))?,
                libc::WCOREDUMP(status),
            ))
        } else if libc::WIFSTOPPED(status) {
            let stop = libc::WSTOPSIG(status);

            if stop == libc::SIGTRAP | 0x80 {
                return Ok(Self::PtraceSyscall(pid));
            }

            let event = (status >> 16) & 0xff;
            if event == 0 {
                Ok(Self::Stopped(pid, signal(stop)?))
            } else {
                Ok(Self::PtraceEvent(pid, signal(stop)?, event))
            }
        } else if libc::WIFCONTINUED(status) {
            Ok(Self::Continued(pid))
        } else {
            Err(Errno::EINVAL)
        }
    }
}

impl fmt::Display for WaitEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Exited(pid, code) => write!(f, "{pid} exited {code}"),
            Self::Signaled(pid, signal, core) => {
                let core = if core { ", core dumped" } else { "" };
                write!(f, "{pid} killed by {signal}{core}")
            }
            Self::Stopped(pid, signal) => write!(f, "{pid} stopped by {signal}"),
            Self::PtraceEvent(pid, signal, event) => {
                let name = match event {
                    libc::PTRACE_EVENT_FORK => "FORK",
                    libc::PTRACE_EVENT_VFORK => "VFORK",
                    libc::PTRACE_EVENT_CLONE => "CLONE",
                    libc::PTRACE_EVENT_EXEC => "EXEC",
                    libc::PTRACE_EVENT_VFORK_DONE => "VFORK_DONE",
                    libc::PTRACE_EVENT_EXIT => "EXIT",
                    libc::PTRACE_EVENT_SECCOMP => "SECCOMP",
                    libc::PTRACE_EVENT_STOP => "STOP",
                    _ => {
                        return write!(f, "{pid} stopped by ptrace event {event} with {signal}");
                    }
                };
                write!(f, "{pid} stopped by PTRACE_EVENT_{name}")
            }
            Self::PtraceSyscall(pid) => write!(f, "{pid} stopped at syscall"),
            Self::Continued(pid) => write!(f, "{pid} continued"),
        }
    }
}
