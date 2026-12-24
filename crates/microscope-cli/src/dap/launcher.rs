//! Helper subcommand (`microscope dap-launcher`) run inside a DAP client's terminal.
//!
//! Connects back to the adapter's Unix socket and blocks on a 1-byte ack so the
//! debugger is attached before `exec` replaces this process with the target program.

use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use clap::Parser;

/// Runs a program in a terminal for the microscope debug adapter.
#[derive(Parser)]
#[command(name = "microscope dap-launcher")]
struct LauncherArgs {
    /// The adapter's socket, which identifies this process by its peer
    /// credentials.
    #[arg(long, value_name = "SOCKET")]
    connect: PathBuf,

    /// The program and its arguments.
    #[arg(last = true, required = true, value_name = "PROGRAM")]
    command: Vec<OsString>,
}

pub fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let args = LauncherArgs::parse_from(arguments);
    let error = launch(&args);
    eprintln!(
        "microscope: cannot run {}: {error}",
        args.command
            .first()
            .map_or(std::borrow::Cow::Borrowed("the program"), |program| program
                .to_string_lossy())
    );

    ExitCode::from(127)
}

fn wait_for_debugger_ack(reader: &mut impl io::Read) -> io::Result<()> {
    let mut traced = [0];
    loop {
        match reader.read(&mut traced) {
            Ok(1) => return Ok(()),
            Ok(_) => {
                return Err(io::Error::other(
                    "the debugger stopped before it could debug it",
                ));
            }
            // On macOS, `ptrace(PT_ATTACHEXC)` delivers `SIGSTOP` while the
            // launcher is blocked waiting for the 1-byte go-ahead, waking
            // `read(2)` with `EINTR` once the debugger resumes it.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn launch(args: &LauncherArgs) -> io::Error {
    let mut adapter = match UnixStream::connect(&args.connect) {
        Ok(adapter) => adapter,
        Err(error) => return error,
    };

    if let Err(error) = wait_for_debugger_ack(&mut adapter) {
        return error;
    }

    crate::sys::disable_aslr_before_exec();

    let Some((program, arguments)) = args.command.split_first() else {
        return io::Error::other("no program was given");
    };
    let mut command = Command::new(program);
    command.args(arguments);
    microscope_engine::backend::clear_ambient_caps_on_exec(&mut command);
    command.exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EintrThenByteReader {
        interrupts_remaining: usize,
        delivered: bool,
    }

    impl io::Read for EintrThenByteReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.interrupts_remaining > 0 {
                self.interrupts_remaining -= 1;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if !self.delivered
                && let Some(slot) = buf.first_mut()
            {
                *slot = b'x';
                self.delivered = true;
                return Ok(1);
            }
            Ok(0)
        }
    }

    #[test]
    fn wait_for_debugger_ack_retries_eintr_from_attach_sigstop() {
        let mut reader = EintrThenByteReader {
            interrupts_remaining: 3,
            delivered: false,
        };
        assert!(wait_for_debugger_ack(&mut reader).is_ok());

        let mut eof_after_eintr = EintrThenByteReader {
            interrupts_remaining: 1,
            delivered: true,
        };
        let err = wait_for_debugger_ack(&mut eof_after_eintr).expect_err("EOF must fail");
        assert!(err.to_string().contains("stopped before it could debug"));
    }
}
