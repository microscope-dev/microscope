//! Linux `waitpid` status decoder and `nix::sys::signal::Signal` conversion.

use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::Signal as NixSignal;
use nix::unistd::Pid;

pub use crate::target::events::WaitEvent;
pub use crate::target::signals::Signal;

impl From<NixSignal> for Signal {
    fn from(signal: NixSignal) -> Self {
        Self::new(signal as i32).unwrap_or(Self::SIGTERM)
    }
}

pub(crate) fn decode_wait_status(pid: Pid, status: i32) -> Result<WaitEvent, Errno> {
    let tid = super::thread_id(pid);
    let signal = |number| Signal::new(number).ok_or(Errno::EINVAL);
    if libc::WIFEXITED(status) {
        Ok(WaitEvent::Exited(tid, libc::WEXITSTATUS(status)))
    } else if libc::WIFSIGNALED(status) {
        Ok(WaitEvent::Signaled(
            tid,
            signal(libc::WTERMSIG(status))?,
            libc::WCOREDUMP(status),
        ))
    } else if libc::WIFSTOPPED(status) {
        let stop = libc::WSTOPSIG(status);

        if stop == libc::SIGTRAP | 0x80 {
            return Ok(WaitEvent::PtraceSyscall(tid));
        }

        let event = (status >> 16) & 0xff;
        if event == 0 {
            Ok(WaitEvent::Stopped(tid, signal(stop)?))
        } else {
            Ok(WaitEvent::PtraceEvent(tid, signal(stop)?, event))
        }
    } else if libc::WIFCONTINUED(status) {
        Ok(WaitEvent::Continued(tid))
    } else {
        Err(Errno::EINVAL)
    }
}
