//! Stack unwinding for Go frames using `.gopclntab` PC-to-SP tables.
//!
//! Go does not emit `.eh_frame` for Go functions and may strip `.debug_frame`,
//! so unwinding relies on `pcsp` deltas plus prologue-derived `RBP` save ranges.

use std::sync::Arc;

use super::{GoFunction, GoTable};
use crate::unwind::{
    DwarfRegister, FramePointerRule, MemoryReader, RegisterFile, UnwindStep, aarch64,
    frame_pointer, program_counter, stack_pointer,
};

use microscope_core::{Architecture, ImageAddress, UnwindTermination, VirtualAddress};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerFramePointer {
    Saved(VirtualAddress),

    Unchanged,

    Unknown,
}

#[derive(Debug)]
pub struct GoUnwind {
    table: Arc<GoTable>,

    frame_pointer_saved: Vec<Option<std::ops::Range<u64>>>,

    architecture: Architecture,
}

pub fn frame_saves<'code>(
    table: &GoTable,
    code: impl Fn(u64, usize) -> Option<&'code [u8]>,
) -> Vec<Option<std::ops::Range<u64>>> {
    table
        .functions()
        .iter()
        .map(|function| {
            function
                .is_go()
                .then(|| table.prologue(function, &code).ok())
                .flatten()
                .and_then(|prologue| prologue.frame_pointer_saved)
        })
        .collect()
}

impl GoUnwind {
    #[must_use]
    pub const fn new(
        table: Arc<GoTable>,
        frame_pointer_saved: Vec<Option<std::ops::Range<u64>>>,
        architecture: Architecture,
    ) -> Self {
        Self {
            table,
            frame_pointer_saved,
            architecture,
        }
    }

    fn function(&self, address: ImageAddress) -> Option<(usize, &GoFunction)> {
        let functions = self.table.functions();
        let address = address.get();
        let after = functions.partition_point(|function| function.entry <= address);
        let index = after.checked_sub(1)?;
        let function = functions.get(index)?;

        (function.contains(address) && function.is_go()).then_some((index, function))
    }

    #[must_use]
    pub fn is_go(&self, address: ImageAddress) -> bool {
        self.function(address).is_some()
    }

    #[must_use]
    pub fn compiled(&self, address: ImageAddress) -> bool {
        self.function(address)
            .is_some_and(|(_, function)| !function.facts.assembly)
    }

    fn sp_delta(
        &self,
        function: &GoFunction,
        address: ImageAddress,
    ) -> std::result::Result<u64, UnwindTermination> {
        let delta = self
            .table
            .sp_delta(function, address.get())
            .map_err(|error| UnwindTermination::CorruptUnwindInfo {
                description: error.to_string().into(),
            })?
            .ok_or_else(|| UnwindTermination::CorruptUnwindInfo {
                description: "the Go stack table does not cover the instruction".into(),
            })?;

        u64::try_from(delta).map_err(|_| UnwindTermination::CorruptUnwindInfo {
            description: "the Go stack table's delta is negative".into(),
        })
    }

    /// Computes CFA from Go's `pcsp` table.
    ///
    /// On `x86_64`, `CALL` pushes the 8-byte return address so `cfa = sp + delta + 8`.
    /// On `AArch64`, `BL` writes the return address to `x30` (`LR`) so `cfa = sp + delta`.
    #[must_use]
    pub fn cfa(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
    ) -> Option<std::result::Result<VirtualAddress, UnwindTermination>> {
        let (_, function) = self.function(address)?;
        Some(self.sp_delta(function, address).and_then(|delta| {
            let sp_reg = stack_pointer(self.architecture);
            let sp =
                registers
                    .get(sp_reg)
                    .ok_or_else(|| UnwindTermination::RegisterUnavailable {
                        register: match self.architecture {
                            Architecture::X86_64 => "rsp".into(),
                            Architecture::Aarch64 => "sp".into(),
                        },
                    })?;
            let cfa = match self.architecture {
                Architecture::X86_64 => sp.checked_add(delta).and_then(|c| c.checked_add(8)),
                Architecture::Aarch64 => sp.checked_add(delta),
            };
            cfa.map(VirtualAddress::new)
                .ok_or_else(|| UnwindTermination::InvalidCaller {
                    description: "CFA arithmetic overflow".into(),
                })
        }))
    }

    pub fn unwind(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        clobbered: &[DwarfRegister],
        memory: &mut dyn MemoryReader,
    ) -> Option<std::result::Result<UnwindStep, UnwindTermination>> {
        let (_, function) = self.function(address)?;
        let delta = match self.sp_delta(function, address) {
            Ok(delta) => delta,
            Err(termination) => return Some(Err(termination)),
        };
        let cfa = match self.cfa(address, registers)? {
            Ok(cfa) => cfa,
            Err(termination) => return Some(Err(termination)),
        };

        Some((|| {
            let return_address = match self.architecture {
                Architecture::X86_64 => {
                    let slot = VirtualAddress::new(cfa.get() - 8);
                    memory
                        .read_u64(slot)
                        .ok_or(UnwindTermination::MemoryReadFailed { address: slot })?
                }
                Architecture::Aarch64 => {
                    if delta == 0 {
                        registers.get(aarch64::LR).ok_or_else(|| {
                            UnwindTermination::RegisterUnavailable {
                                register: "lr".into(),
                            }
                        })?
                    } else {
                        let sp = registers.get(aarch64::SP).ok_or_else(|| {
                            UnwindTermination::RegisterUnavailable {
                                register: "sp".into(),
                            }
                        })?;
                        let slot = VirtualAddress::new(sp);
                        memory
                            .read_u64(slot)
                            .ok_or(UnwindTermination::MemoryReadFailed { address: slot })?
                    }
                }
            };
            let mut caller = registers.clone();
            for register in clobbered {
                caller.remove(*register);
            }

            caller.set(program_counter(self.architecture), return_address);
            caller.set(stack_pointer(self.architecture), cfa.get());

            Ok(UnwindStep {
                registers: caller,
                cfa,
                signal_frame: false,
            })
        })())
    }

    /// On `x86_64`, Go pushes `RBP` directly below the return address (`cfa - 8`),
    /// placing it at `cfa - 16`. On `AArch64`, Go saves `x29` at `[sp - 8]`
    /// (equivalently `cfa - delta - 8`). Before any stack adjustment (`delta == 0`)
    /// in non-assembly Go code, the caller's FP is still live in the register.
    pub fn caller_frame_pointer(
        &self,
        address: ImageAddress,
        cfa: VirtualAddress,
    ) -> Option<CallerFramePointer> {
        let (index, function) = self.function(address)?;
        let Ok(delta) = self.sp_delta(function, address) else {
            return Some(CallerFramePointer::Unknown);
        };

        match self.architecture {
            Architecture::X86_64 => {
                let saved = self
                    .frame_pointer_saved
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_some_and(|saved| saved.contains(&address.get()));

                Some(if delta >= 8 && saved {
                    CallerFramePointer::Saved(VirtualAddress::new(cfa.get() - 16))
                } else if delta == 0 && !function.facts.assembly {
                    CallerFramePointer::Unchanged
                } else {
                    CallerFramePointer::Unknown
                })
            }
            Architecture::Aarch64 => Some(if delta > 0 && !function.facts.assembly {
                let sp = cfa.get().wrapping_sub(delta);
                CallerFramePointer::Saved(VirtualAddress::new(sp.wrapping_sub(8)))
            } else if delta == 0 && !function.facts.assembly {
                CallerFramePointer::Unchanged
            } else {
                CallerFramePointer::Unknown
            }),
        }
    }

    pub fn frame_pointer_rule(&self, address: ImageAddress) -> Option<FramePointerRule> {
        let (index, function) = self.function(address)?;
        let saved = self
            .frame_pointer_saved
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|saved| saved.contains(&address.get()));
        let delta = self.sp_delta(function, address).ok();

        Some(if saved && delta.is_some_and(|delta| delta >= 8) {
            FramePointerRule::Kept
        } else {
            FramePointerRule::NotKept
        })
    }

    /// Whether `SP` still holds what `pcsp` assumes, even in a function that
    /// switches stacks.
    ///
    /// Nothing has run at the entry. A function that saves `RBP` switches only
    /// between the push and the pop, so `SP` is also exact right after the push,
    /// where `RBP` is still the caller's, and after the pop.
    #[must_use]
    pub fn stack_pointer_exact(&self, address: ImageAddress) -> bool {
        let Some((index, function)) = self.function(address) else {
            return false;
        };
        if address.get() == function.entry {
            return true;
        }

        self.architecture == Architecture::X86_64
            && self
                .frame_pointer_saved
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|saved| {
                    address.get() == saved.start
                        || matches!(self.sp_delta(function, address), Ok(0))
                })
    }

    pub fn recover_frame_pointer(
        &self,
        address: ImageAddress,
        current: &RegisterFile,
        step: &mut UnwindStep,
        memory: &mut dyn MemoryReader,
    ) {
        let fp_reg = frame_pointer(self.architecture);
        match self.caller_frame_pointer(address, step.cfa) {
            None => {}
            Some(CallerFramePointer::Saved(slot)) => match memory.read_u64(slot) {
                Some(value) => step.registers.set(fp_reg, value),
                None => step.registers.remove(fp_reg),
            },
            Some(CallerFramePointer::Unchanged) => match current.get(fp_reg) {
                Some(value) => step.registers.set(fp_reg, value),
                None => step.registers.remove(fp_reg),
            },
            Some(CallerFramePointer::Unknown) => step.registers.remove(fp_reg),
        }
    }
}
