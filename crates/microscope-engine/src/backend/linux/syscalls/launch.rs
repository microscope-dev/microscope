//! Synchronized child launch (`Gate`) that parks a forked process before `exec` over a pipe
//! pair so the tracer can attach or install filters before the target runs.

use std::os::fd::{AsRawFd as _, OwnedFd};
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::thread::JoinHandle;

use super::seccomp::Instruction;

pub struct Gate {
    pub pid: u32,
    go: Option<OwnedFd>,
    spawner: Option<JoinHandle<std::io::Result<Option<ExitStatus>>>>,

    hold: Option<mpsc::Sender<()>>,
}

#[derive(Debug, Clone, Default)]
pub struct GateOptions {
    pub filter: Option<Vec<Instruction>>,

    pub reap: bool,
}

impl Gate {
    pub fn open(&mut self) -> std::io::Result<()> {
        let go = self
            .go
            .take()
            .ok_or_else(|| std::io::Error::other("the gate is open"))?;
        let mut file = std::fs::File::from(go);
        std::io::Write::write_all(&mut file, &[1])?;
        record!("syscalls launch: {} opened its gate", self.pid);
        Ok(())
    }

    pub fn finish(&mut self) -> std::io::Result<Option<ExitStatus>> {
        drop(self.hold.take());
        self.spawner.take().map_or(Ok(None), |spawner| {
            spawner
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the spawning thread panicked")))
        })
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        drop(self.go.take());
        let _ = self.finish();
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from)
}

pub fn launch(mut command: Command, options: GateOptions) -> std::io::Result<Gate> {
    let (pid_read, pid_write) = pipe()?;
    let (go_read, go_write) = pipe()?;
    gate(
        &mut command,
        [&pid_write, &go_read, &go_write],
        options.filter,
    );
    let (hold, released) = mpsc::channel::<()>();
    let reap = options.reap;
    // Keep the spawner thread alive until released: Linux PR_SET_PDEATHSIG fires when
    // the forking OS thread exits, not when the process exits.
    let spawner = std::thread::Builder::new()
        .name("microscope-syscalls-child".into())
        .spawn(move || {
            let spawned = command.spawn();
            drop((pid_write, go_read));
            let mut child = spawned?;
            if reap {
                return child.wait().map(Some);
            }

            let _ = released.recv();
            drop(child);
            Ok(None)
        })?;
    let mut pid = [0_u8; 4];
    let mut file = std::fs::File::from(pid_read);
    if std::io::Read::read_exact(&mut file, &mut pid).is_err() {
        drop(hold);
        let error = match spawner.join() {
            Ok(Err(error)) => error,
            _ => std::io::Error::other("the program did not start"),
        };

        return Err(error);
    }

    let pid = u32::from_le_bytes(pid);
    record!("syscalls launch: {pid} waits at its gate");

    Ok(Gate {
        pid,
        go: Some(go_write),
        spawner: Some(spawner),
        hold: Some(hold),
    })
}

fn gate(
    command: &mut Command,
    [pid_write, go_read, go_write]: [&OwnedFd; 3],
    filter: Option<Vec<Instruction>>,
) {
    let filter = filter.map(|program| program.into_iter().map(Into::into).collect());
    super::super::sys::before_exec(
        command,
        super::super::sys::BeforeExec {
            dies_with_parent: true,
            gate: Some(super::super::sys::Gate {
                pid: pid_write.as_raw_fd(),
                go_read: go_read.as_raw_fd(),
                go_write: go_write.as_raw_fd(),
            }),
            filter,
            ..Default::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_gate_closed_unopened_ends_its_child_before_it_executes() {
        let options = GateOptions {
            filter: None,
            reap: true,
        };

        let mut gate = launch(Command::new("true"), options).expect("a gated child");
        let pid = gate.pid;
        drop(gate.go.take());
        let (finished, ended) = mpsc::channel();
        std::thread::spawn(move || {
            finished.send(gate.finish().map_err(|error| error.raw_os_error()))
        });
        let ended = ended.recv_timeout(Duration::from_secs(10));
        if ended.is_err() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid.cast_signed()),
                nix::sys::signal::Signal::SIGKILL,
            );
        }

        assert_eq!(
            ended.expect("the child ends"),
            Err(Some(nix::libc::ECANCELED)),
            "the child did not execute"
        );
    }

    #[test]
    fn a_launched_program_dies_with_the_thread_that_spawned_it() {
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};

        let options = GateOptions {
            filter: None,
            reap: false,
        };

        let mut command = Command::new("sleep");
        command.arg("100");
        let mut gate = launch(command, options).expect("a gated child");
        let pid = nix::unistd::Pid::from_raw(gate.pid.cast_signed());
        gate.open().expect("the gate opens");

        gate.finish().expect("the program executes");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5)); // sleep-ok: poll
                }
                Ok(WaitStatus::StillAlive) => {
                    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
                    let _ = waitpid(pid, None);
                    panic!("the program outlived the thread that spawned it");
                }
                other => break other,
            }
        };

        assert_eq!(
            status,
            Ok(WaitStatus::Signaled(
                pid,
                nix::sys::signal::Signal::SIGKILL,
                false
            ))
        );
    }
}
