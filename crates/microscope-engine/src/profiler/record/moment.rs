//! Puts a sample's registers and call chain at one moment.
//!
//! A precise event tags the instruction that raised it, but the processor
//! interrupts the thread later: often in another function, sometimes in the
//! kernel. The kernel reports the tagged instruction with whatever registers it
//! finds then. The stack is unwound from where the thread was interrupted, and
//! the tagged instruction is kept apart from it.

use crate::process_atlas::sampler_wire::Moment;
use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types::RegistersAt;
use crate::unwind::{DwarfRegister, PROGRAM_COUNTER, STACK_POINTER, x86_64::RCX};

type Registers = Vec<(DwarfRegister, u64)>;

const KERNEL: u64 = 1 << 63;

fn register(registers: &Registers, wanted: DwarfRegister) -> Option<u64> {
    registers
        .iter()
        .find_map(|&(register, value)| (register == wanted).then_some(value))
}

/// A copy of the stack a sample's registers are on.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stack<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) asked: u64,
}

/// Reads a sample's registers and user call chain into `registers` and `chain`, and
/// finds its stack, all as of one moment.
///
/// That is the `moment` BPF read, if it did. Without BPF, only the call chain is left
/// where the sample interrupted the kernel, and in the kernel's first few instructions
/// not that.
pub(super) fn read<'a>(
    sample: &decode::Sample<'a>,
    moment: Option<&Moment<'a>>,
    at: RegistersAt,
    (registers, chain): (&mut Registers, &mut Vec<u64>),
) -> Stack<'a> {
    chain.clear();
    chain.extend(sample.user_chain());
    registers.clear();

    if let Some(moment) = moment {
        if let Some(known) = moment.registers {
            registers.extend((0..).map(DwarfRegister::new).zip(known));
        }
        if register(registers, PROGRAM_COUNTER) != chain.first().copied() {
            chain.clear();
        }
        return Stack {
            bytes: moment.stack,
            asked: u64::from(moment.asked),
        };
    }

    let names: &[DwarfRegister] = if sample.registers.len() == decode::AARCH64_DWARF_REGISTERS.len()
    {
        &decode::AARCH64_DWARF_REGISTERS
    } else {
        &decode::DWARF_REGISTERS
    };
    registers.extend(names.iter().copied().zip(sample.registers.iter()));
    forget_unsaved(registers);

    if sample.tagged().is_some() && at == RegistersAt::Interrupt {
        find_interrupted(registers, chain);
    }
    Stack {
        bytes: sample.stack,
        asked: sample.stack_asked,
    }
}

/// An NMI in the kernel reports the registers saved on entry, with -1 for the
/// five that the entry code of some kernels did not save.
fn forget_unsaved(registers: &mut Registers) {
    const UNSAVED: [u16; 5] = [3, 12, 13, 14, 15];
    let unsaved = |number: DwarfRegister| UNSAVED.map(DwarfRegister::new).contains(&number);

    let mut values = registers.iter().filter(|(number, _)| unsaved(*number));
    if registers.len() == decode::DWARF_REGISTERS.len()
        && values.all(|&(_, value)| value == u64::MAX)
    {
        registers.retain(|(number, _)| !unsaved(*number));
    }
}

/// Moves the program counter from the tagged instruction to the interrupted one.
fn find_interrupted(registers: &mut Registers, chain: &mut Vec<u64>) {
    const FLAGS: DwarfRegister = decode::DWARF_FLAGS;
    const R11: DwarfRegister = DwarfRegister::new(11);
    const INTERRUPTS: u64 = 1 << 9;

    let user = |value: Option<u64>| value.filter(|value| value & KERNEL == 0);
    let Some(stack) = register(registers, STACK_POINTER) else {
        return;
    };

    // The registers are the kernel's own, and only the chain is the thread's.
    if stack & KERNEL != 0 {
        registers.clear();
        if entering(stack) {
            chain.clear();
        }
        return;
    }

    // User code cannot disable interrupts, so this is the first or last few
    // instructions of a system call, still on the user's stack. `syscall` leaves the
    // return address in `RCX` and the flags in `R11`. The chain is from the last entry.
    let enabled = |flags: Option<u64>| flags.is_some_and(|flags| flags & INTERRUPTS != 0);
    let address = if !enabled(register(registers, FLAGS)) && enabled(register(registers, R11)) {
        chain.clear();
        user(register(registers, RCX))
    } else {
        chain.first().copied()
    };

    match address {
        Some(address) => {
            for (number, value) in registers.iter_mut() {
                if *number == PROGRAM_COUNTER {
                    *value = address;
                }
            }
        }
        None => registers.clear(),
    }
}

/// Whether the kernel's stack is so shallow that the thread's registers, which
/// begin it, may not all be saved. Its call chain then starts from the last entry's.
const fn entering(stack: u64) -> bool {
    const STACK_ALIGNMENT: u64 = 16 << 10;
    const SAVED: u64 = 21 * 8;
    const PADDING: u64 = 16;
    stack.wrapping_neg() % STACK_ALIGNMENT < SAVED + PADDING
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAGGED: u64 = 0x40_1000;
    const INTERRUPTED: u64 = 0x40_2000;
    const CALLER: u64 = 0x40_3000;
    const USER_STACK: u64 = 0x7ffd_0000_1000;
    const KERNEL_STACK: u64 = 0xffff_c900_0123_4000;
    const ENABLED: u64 = 0x246;

    fn registers(set: &[(u16, u64)]) -> Registers {
        decode::DWARF_REGISTERS
            .iter()
            .map(|&number| {
                let value = set
                    .iter()
                    .find_map(|&(wanted, value)| {
                        (DwarfRegister::new(wanted) == number).then_some(value)
                    })
                    .unwrap_or(1);
                (number, value)
            })
            .collect()
    }

    /// The program counter and chain after `find_interrupted`, from these registers.
    fn moment(set: &[(u16, u64)]) -> (Option<u64>, Vec<u64>) {
        let mut registers = registers(set);
        let mut chain = vec![INTERRUPTED, CALLER];
        find_interrupted(&mut registers, &mut chain);
        let stack = register(&registers, STACK_POINTER);
        assert!(stack.is_none_or(|stack| stack & KERNEL == 0), "{stack:?}");
        (register(&registers, PROGRAM_COUNTER), chain)
    }

    #[test]
    fn an_instruction_is_replaced_by_where_the_thread_was() {
        let state = [(16, TAGGED), (7, USER_STACK), (49, ENABLED)];
        assert_eq!(
            moment(&state),
            (Some(INTERRUPTED), vec![INTERRUPTED, CALLER])
        );
    }

    #[test]
    fn a_system_calls_first_instructions_are_unwound_from_the_call() {
        const CALL: u64 = 0x40_4000;
        let state = [
            (16, TAGGED),
            (7, USER_STACK),
            (49, ENABLED & !(1 << 9)),
            (2, CALL),
            (11, ENABLED),
        ];
        assert_eq!(moment(&state), (Some(CALL), vec![]));
    }

    #[test]
    fn the_kernels_registers_are_dropped_and_its_chain_kept_once_it_has_saved_the_threads() {
        let deep = [(16, TAGGED), (7, KERNEL_STACK - 0x400), (49, ENABLED)];
        assert_eq!(moment(&deep), (None, vec![INTERRUPTED, CALLER]));

        for saved in [0, 8, 168] {
            let entering = [(16, TAGGED), (7, KERNEL_STACK - saved), (49, 2)];
            assert_eq!(moment(&entering), (None, vec![]), "{saved} bytes saved");
        }
    }

    #[test]
    fn registers_an_nmi_could_not_read_are_unknown() {
        let mut unread = registers(&[3, 12, 13, 14, 15].map(|number| (number, u64::MAX)));
        forget_unsaved(&mut unread);
        assert_eq!(unread.len(), decode::DWARF_REGISTERS.len() - 5);
        assert_eq!(register(&unread, DwarfRegister::new(3)), None);

        let mut read = registers(&[(3, u64::MAX), (12, u64::MAX)]);
        forget_unsaved(&mut read);
        assert_eq!(register(&read, DwarfRegister::new(3)), Some(u64::MAX));
    }
}
