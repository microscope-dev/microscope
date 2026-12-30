use nix::errno::Errno;
use nix::unistd::Pid;
use zerocopy::{FromBytes, Immutable, KnownLayout};

pub use crate::target::events::{
    AUDIT_ARCH_X86_64, OP_ENTRY, OP_EXIT, OP_SECCOMP, SyscallInfo, call_id,
    syscall_from_registers as from_registers,
};

#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct RawPtraceSyscallInfo {
    op: u8,
    pad: [u8; 3],
    arch: u32,
    instruction_pointer: u64,
    stack_pointer: u64,
    nr_or_rval: u64,
    args: [u64; 6],
    trailing: [u8; 8],
}

const _: () = assert!(size_of::<RawPtraceSyscallInfo>() == 88);

pub fn syscall_info(pid: Pid) -> Result<SyscallInfo, Errno> {
    let buffer = super::super::sys::syscall_info(pid)?;
    let raw = RawPtraceSyscallInfo::read_from_bytes(&buffer).unwrap_or(RawPtraceSyscallInfo {
        op: 0,
        pad: [0; 3],
        arch: 0,
        instruction_pointer: 0,
        stack_pointer: 0,
        nr_or_rval: 0,
        args: [0; 6],
        trailing: [0; 8],
    });

    Ok(SyscallInfo {
        op: raw.op,
        arch: raw.arch,
        number: raw.nr_or_rval,
        args: raw.args,
        value: raw.nr_or_rval.cast_signed(),
    })
}
