use nix::errno::Errno;
use nix::unistd::Pid;

pub use crate::target::events::{
    AUDIT_ARCH_X86_64, OP_ENTRY, OP_EXIT, OP_SECCOMP, SyscallInfo, call_id,
    syscall_from_registers as from_registers,
};

pub fn syscall_info(pid: Pid) -> Result<SyscallInfo, Errno> {
    let buffer = super::super::sys::syscall_info(pid)?;
    let word = |at: usize| {
        buffer
            .get(at..at + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u64::from_le_bytes)
    };
    let mut args = [0; 6];
    for (index, arg) in args.iter_mut().enumerate() {
        *arg = word(32 + index * 8);
    }

    Ok(SyscallInfo {
        op: buffer[0],
        arch: u32::from_le_bytes(buffer[4..8].try_into().unwrap_or_default()),
        number: word(24),
        args,
        value: word(24).cast_signed(),
    })
}
