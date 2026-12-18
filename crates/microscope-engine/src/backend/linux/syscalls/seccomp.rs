use crate::syscalls::table::X32_SYSCALL_BIT;
use crate::syscalls::{Abi, CallSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instruction {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

impl From<Instruction> for nix::libc::sock_filter {
    fn from(instruction: Instruction) -> Self {
        Self {
            code: instruction.code,
            jt: instruction.jt,
            jf: instruction.jf,
            k: instruction.k,
        }
    }
}

const LOAD_WORD: u16 = 0x20;
const JUMP: u16 = 0x05;
const JUMP_EQUAL: u16 = 0x15;
const JUMP_SET: u16 = 0x45;
const RETURN: u16 = 0x06;

pub const RET_ALLOW: u32 = 0x7fff_0000;

pub const RET_TRACE: u32 = 0x7ff0_0000;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const AUDIT_ARCH_I386: u32 = 0x4000_0003;

const NUMBER: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LO: u32 = 16;
const ARG0_HI: u32 = 20;

/// High-volume x86-64 syscalls whose first argument (`arg0`) is an fd and that
/// do not create/duplicate/close fds (so `FdTable` tracking stays intact when
/// unrelated fds bypass `SECCOMP_RET_TRACE` in the kernel).
const fn arg0_fd_filterable_x86_64(number: u32) -> bool {
    matches!(
        number,
        0   // read
        | 1 // write
        | 5 // fstat
        | 8 // lseek
        | 16 // ioctl
        | 17 // pread64
        | 18 // pwrite64
        | 19 // readv
        | 20 // writev
        | 44 // sendto
        | 45 // recvfrom
        | 46 // sendmsg
        | 47 // recvmsg
        | 54 // setsockopt
        | 55 // getsockopt
        | 74 // fsync
        | 75 // fdatasync
        | 77 // ftruncate
        | 295 // preadv
        | 296 // pwritev
    )
}

const fn op(code: u16, k: u32) -> Instruction {
    Instruction {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn traced(program: &mut Vec<Instruction>, numbers: impl Iterator<Item = u32>, fd: Option<u32>) {
    for number in numbers {
        if let Some(target_fd) = fd
            && arg0_fd_filterable_x86_64(number)
        {
            // If syscall != number, jump over the 6-instruction arg0 fd check.
            program.push(Instruction {
                code: JUMP_EQUAL,
                jt: 0,
                jf: 6,
                k: number,
            });
            program.push(op(LOAD_WORD, ARG0_HI));
            program.push(Instruction {
                code: JUMP_EQUAL,
                jt: 0,
                jf: 3,
                k: 0,
            });
            program.push(op(LOAD_WORD, ARG0_LO));
            program.push(Instruction {
                code: JUMP_EQUAL,
                jt: 0,
                jf: 1,
                k: target_fd,
            });
            program.push(op(RETURN, RET_TRACE));
            program.push(op(RETURN, RET_ALLOW));
        } else {
            program.push(Instruction {
                code: JUMP_EQUAL,
                jt: 0,
                jf: 1,
                k: number,
            });
            program.push(op(RETURN, RET_TRACE));
        }
    }

    program.push(op(RETURN, RET_ALLOW));
}

#[must_use]
pub fn filter(calls: &CallSet) -> Vec<Instruction> {
    filter_with_fd(calls, None)
}

#[must_use]
pub fn filter_with_fd(calls: &CallSet, fd: Option<u32>) -> Vec<Instruction> {
    if calls.is_all() && fd.is_none() {
        return vec![op(RETURN, RET_TRACE)];
    }

    let mut x86_64 = vec![op(LOAD_WORD, NUMBER)];
    let mut x32 = Vec::new();
    traced(
        &mut x32,
        calls
            .numbers(Abi::X32)
            .map(|number| number | X32_SYSCALL_BIT),
        None,
    );

    x86_64.push(Instruction {
        code: JUMP_SET,
        jt: 0,
        jf: 1,
        k: X32_SYSCALL_BIT,
    });
    let mut sixty_four = Vec::new();
    traced(&mut sixty_four, calls.numbers(Abi::X86_64), fd);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "filters are far shorter than 4 GiB"
    )]
    x86_64.push(op(JUMP, sixty_four.len() as u32));
    x86_64.extend(sixty_four);
    x86_64.extend(x32);
    let mut i386 = vec![op(LOAD_WORD, NUMBER)];
    traced(&mut i386, calls.numbers(Abi::X86_32), None);

    let mut program = vec![
        op(LOAD_WORD, ARCH),
        Instruction {
            code: JUMP_EQUAL,
            jt: 0,
            jf: 1,
            k: AUDIT_ARCH_X86_64,
        },
        op(JUMP, 3),
        Instruction {
            code: JUMP_EQUAL,
            jt: 0,
            jf: 1,
            k: AUDIT_ARCH_I386,
        },
    ];
    #[expect(
        clippy::cast_possible_truncation,
        reason = "filters are far shorter than 4 GiB"
    )]
    program.push(op(JUMP, 1 + x86_64.len() as u32));
    program.push(op(RETURN, RET_ALLOW));
    program.extend(x86_64);
    program.extend(i386);

    program
}

#[must_use]
pub fn run(program: &[Instruction], arch: u32, number: u32) -> Option<u32> {
    run_with_arg0(program, arch, number, 0)
}

#[must_use]
pub fn run_with_arg0(program: &[Instruction], arch: u32, number: u32, arg0: u64) -> Option<u32> {
    let mut accumulator = 0;
    let mut at = 0;
    loop {
        let instruction = program.get(at)?;
        at += 1;
        match instruction.code {
            LOAD_WORD => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "seccomp_data splits 64-bit args into two 32-bit words"
                )]
                let value = match instruction.k {
                    NUMBER => number,
                    ARCH => arch,
                    ARG0_LO => arg0 as u32,
                    ARG0_HI => (arg0 >> 32) as u32,
                    _ => return None,
                };
                accumulator = value;
            }
            JUMP => at += instruction.k as usize,
            JUMP_EQUAL | JUMP_SET => {
                let taken = if instruction.code == JUMP_EQUAL {
                    accumulator == instruction.k
                } else {
                    accumulator & instruction.k != 0
                };

                at += usize::from(if taken {
                    instruction.jt
                } else {
                    instruction.jf
                });
            }
            RETURN => return Some(instruction.k),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::syscalls::{Filter, SyscallId};

    fn calls(expressions: &[&str]) -> CallSet {
        let expressions: Vec<String> = expressions.iter().map(|&text| text.to_owned()).collect();
        Filter::parse(&expressions, &|_| None)
            .expect("parses")
            .calls
    }

    fn check_structure(program: &[Instruction]) -> Result<(), TestCaseError> {
        prop_assert!(
            !program.is_empty() && program.len() <= 4096,
            "{} instructions",
            program.len()
        );

        for (at, instruction) in program.iter().enumerate() {
            let lands = |offset: usize| at + 1 + offset < program.len();
            match instruction.code {
                LOAD_WORD => prop_assert!(instruction.k % 4 == 0 && instruction.k < 64),
                JUMP => prop_assert!(
                    lands(instruction.k as usize),
                    "ja {} at {at}",
                    instruction.k
                ),
                JUMP_EQUAL | JUMP_SET => prop_assert!(
                    lands(usize::from(instruction.jt)) && lands(usize::from(instruction.jf)),
                    "{instruction:?} at {at}"
                ),
                RETURN => {}
                code => prop_assert!(false, "code {code:#x} at {at}"),
            }
        }

        prop_assert_eq!(program[program.len() - 1].code, RETURN);
        Ok(())
    }

    fn every_call() -> Vec<SyscallId> {
        crate::syscalls::table::all().collect()
    }

    fn call_set() -> impl Strategy<Value = CallSet> {
        let list = prop::collection::vec(prop::sample::select(every_call()), 0..12);
        let first = prop::sample::select(vec!["trace=all", "trace=none", ""]);

        (first, prop::collection::vec((any::<bool>(), list), 0..4)).prop_map(|(first, lists)| {
            let mut expressions = vec![first.to_owned()];
            for (negated, ids) in lists {
                let names = ids
                    .iter()
                    .map(|id| format!("{}@{}", id.display_name(), id.abi.suffix()))
                    .collect::<Vec<_>>()
                    .join(",");
                let bang = if negated { "!" } else { "" };
                expressions.push(format!("trace={bang}{names}"));
            }

            let expressions: Vec<&str> = expressions
                .iter()
                .map(String::as_str)
                .filter(|text| !text.is_empty())
                .collect();
            calls(&expressions)
        })
    }

    fn number() -> impl Strategy<Value = u32> {
        prop_oneof![
            3 => prop::sample::select(every_call()).prop_map(|id| id.number),
            1 => 0u32..1024,
            1 => (0u32..1024).prop_map(|number| number | X32_SYSCALL_BIT),
            1 => any::<u32>(),
        ]
    }

    proptest! {
        /// For any set of calls, the filter is a program the kernel
        /// accepts that traces exactly the set's calls, in each ABI, and
        /// lets everything else run.
        #[test]
        fn filters_trace_exactly_their_calls(
            calls in call_set(),
            members in prop::collection::vec(any::<prop::sample::Index>(), 32),
            numbers in prop::collection::vec(number(), 32),
            other_arch in any::<u32>(),
        ) {
            let program = filter(&calls);
            check_structure(&program)?;

            let traced = |traced: bool| if traced || calls.is_all() { RET_TRACE } else { RET_ALLOW };

            let listed: Vec<SyscallId> = calls.iter().collect();
            let members = members.iter().filter(|_| !listed.is_empty()).map(|index| {
                let id = listed[index.index(listed.len())];
                match id.abi {
                    Abi::X86_64 => (AUDIT_ARCH_X86_64, id.number),
                    Abi::X32 => (AUDIT_ARCH_X86_64, id.number | X32_SYSCALL_BIT),
                    Abi::X86_32 => (AUDIT_ARCH_I386, id.number),
                    Abi::DarwinBsd | Abi::DarwinMach => (other_arch, id.number),
                }
            });
            let others = numbers.iter().flat_map(|&number| {
                [(AUDIT_ARCH_X86_64, number), (AUDIT_ARCH_I386, number), (other_arch, number)]
            });

            for (arch, number) in members.chain(others) {
                let expected = match arch {
                    AUDIT_ARCH_X86_64 if number & X32_SYSCALL_BIT != 0 => traced(
                        calls.contains(SyscallId::new(Abi::X32, number & !X32_SYSCALL_BIT)),
                    ),
                    AUDIT_ARCH_X86_64 => traced(calls.contains(SyscallId::new(Abi::X86_64, number))),
                    AUDIT_ARCH_I386 => traced(calls.contains(SyscallId::new(Abi::X86_32, number))),
                    _ => traced(false),
                };

                prop_assert_eq!(run(&program, arch, number), Some(expected), "{:#x} {:#x}", arch, number);
            }
        }

        /// With a single target fd, filterable x86-64 fd-first syscalls trace only
        /// when arg0 matches that fd (and upper 32 bits are 0), while non-filterable
        /// lifecycle calls still trace regardless of arg0.
        #[test]
        fn fd_filter_traces_only_matching_arg0_for_filterable_calls(
            target_fd in 0u32..1024,
            other_fd in 0u64..2048,
        ) {
            let calls = calls(&["trace=read,write,close,openat"]);
            let program = filter_with_fd(&calls, Some(target_fd));
            check_structure(&program)?;

            // read (0) and write (1) are arg0-fd-filterable.
            for number in [0u32, 1] {
                prop_assert_eq!(
                    run_with_arg0(&program, AUDIT_ARCH_X86_64, number, u64::from(target_fd)),
                    Some(RET_TRACE),
                );
                if other_fd != u64::from(target_fd) {
                    prop_assert_eq!(
                        run_with_arg0(&program, AUDIT_ARCH_X86_64, number, other_fd),
                        Some(RET_ALLOW),
                    );
                }
                // High 32 bits set must not match.
                prop_assert_eq!(
                    run_with_arg0(
                        &program,
                        AUDIT_ARCH_X86_64,
                        number,
                        (1u64 << 32) | u64::from(target_fd),
                    ),
                    Some(RET_ALLOW),
                );
            }

            // close (3) and openat (257) must always trace so FdTable stays accurate.
            for number in [3u32, 257] {
                prop_assert_eq!(
                    run_with_arg0(&program, AUDIT_ARCH_X86_64, number, other_fd),
                    Some(RET_TRACE),
                );
            }
        }
    }
}
