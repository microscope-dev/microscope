//! Unwinder for dynamically generated `x86_64` runtime code without DWARF CFI.
//!
//! Assumes frame-pointer chaining (`RBP`) by default, and inspects a small window
//! around the current PC to handle the prologue (`push rbp; mov rbp, rsp`) and
//! `ret` instructions where `RBP` does not yet (or no longer) point to the frame.

use std::path::Path;
use std::sync::Arc;

use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic};

use super::x86_64::frames::{Below, CallerFramePointer, CodeFrame, frame_caller, frame_cfa};
use super::{DebugInfo, UnwindInfo};
use crate::unwind::{MemoryReader, RegisterFile, UnwindStep, aarch64, strip_code_address};
use microscope_core::{
    AddressRange, Architecture, ImageAddress, ModuleImageId, TargetDescription, UnwindTermination,
    VirtualAddress,
};

const BEFORE: u64 = 8;

const FROM: u64 = 8;

pub fn load(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
) -> Result<DebugInfo, crate::model::SealError> {
    load_for(path, id, range, TargetDescription::X86_64)
}

pub fn load_for(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    target: TargetDescription,
) -> Result<DebugInfo, crate::model::SealError> {
    load_named_for(path, id, range, Vec::new(), target)
}

pub(super) fn load_named_for(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    symbols: Vec<microscope_core::SymbolInfo>,
    target: TargetDescription,
) -> Result<DebugInfo, crate::model::SealError> {
    let tables = crate::model::seal(
        target,
        range,
        crate::model::ModuleMetadata {
            symbols,
            ..crate::model::ModuleMetadata::default()
        },
    )?;
    let binding = crate::model::Binding {
        path: Arc::new(path.to_path_buf()),
        debug_path: None,
        id,
    };
    let image = Arc::new(crate::ModuleImage::bind(&binding, Arc::new(tables))?);
    Ok(DebugInfo {
        unwind: Arc::new(RuntimeCodeUnwind { target }),
        variables: super::dwarf::no_variables(&image),
        image,
    })
}

struct RuntimeCodeUnwind {
    target: TargetDescription,
}

pub fn cfa_at(
    address: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<VirtualAddress, UnwindTermination> {
    cfa_at_for(TargetDescription::X86_64, address, registers, memory)
}

pub fn cfa_at_for(
    target: TargetDescription,
    address: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<VirtualAddress, UnwindTermination> {
    let frame = frame_with_code(address, |start, buf| {
        read_code_from_memory(start, buf, memory)
    });
    match target.architecture {
        Architecture::X86_64 => frame_cfa(frame, registers),
        Architecture::Aarch64 => aarch64_cfa(registers),
    }
}

pub fn cfa_at_with_code(
    target: TargetDescription,
    address: VirtualAddress,
    registers: &RegisterFile,
    read_code: impl FnOnce(VirtualAddress, &mut [u8]) -> bool,
) -> Result<VirtualAddress, UnwindTermination> {
    match target.architecture {
        Architecture::X86_64 => frame_cfa(frame_with_code(address, read_code), registers),
        Architecture::Aarch64 => aarch64_cfa(registers),
    }
}

pub fn caller_at(
    address: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<UnwindStep, UnwindTermination> {
    caller_at_for(TargetDescription::X86_64, address, registers, memory)
}

pub fn caller_at_for(
    target: TargetDescription,
    address: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<UnwindStep, UnwindTermination> {
    let frame = frame_with_code(address, |start, buf| {
        read_code_from_memory(start, buf, memory)
    });
    match target.architecture {
        Architecture::X86_64 => frame_caller(frame, registers, memory),
        Architecture::Aarch64 => aarch64_caller(target, registers, memory),
    }
}

pub fn caller_at_with_code(
    target: TargetDescription,
    address: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
    read_code: impl FnOnce(VirtualAddress, &mut [u8]) -> bool,
) -> Result<UnwindStep, UnwindTermination> {
    match target.architecture {
        Architecture::X86_64 => {
            frame_caller(frame_with_code(address, read_code), registers, memory)
        }
        Architecture::Aarch64 => aarch64_caller(target, registers, memory),
    }
}

fn aarch64_cfa(registers: &RegisterFile) -> Result<VirtualAddress, UnwindTermination> {
    let fp = registers
        .get(aarch64::FP)
        .ok_or_else(|| UnwindTermination::RegisterUnavailable {
            register: "fp".into(),
        })?;
    fp.checked_add(16)
        .map(VirtualAddress::new)
        .ok_or_else(|| UnwindTermination::InvalidCaller {
            description: "aarch64 runtime code CFA overflow".into(),
        })
}

fn aarch64_caller(
    target: TargetDescription,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<UnwindStep, UnwindTermination> {
    let fp = registers
        .get(aarch64::FP)
        .ok_or_else(|| UnwindTermination::RegisterUnavailable {
            register: "fp".into(),
        })?;
    if fp == 0 {
        return Err(UnwindTermination::Complete);
    }
    let cfa = fp
        .checked_add(16)
        .ok_or_else(|| UnwindTermination::InvalidCaller {
            description: "aarch64 runtime code CFA overflow".into(),
        })?;
    let fp_addr = VirtualAddress::new(fp);
    let caller_fp = memory
        .read_u64(fp_addr)
        .ok_or(UnwindTermination::MemoryReadFailed { address: fp_addr })?;
    let lr_addr = VirtualAddress::new(fp.wrapping_add(8));
    let raw_lr = memory
        .read_u64(lr_addr)
        .ok_or(UnwindTermination::MemoryReadFailed { address: lr_addr })?;
    let caller_pc = strip_code_address(target, raw_lr);
    if caller_pc == 0 {
        return Err(UnwindTermination::Complete);
    }
    if caller_fp != 0 && caller_fp <= fp {
        return Err(UnwindTermination::InvalidCaller {
            description: "aarch64 runtime code frame pointer did not advance".into(),
        });
    }
    let mut caller = registers.clone();
    for &reg in &aarch64::CALL_CLOBBERED_REGISTERS {
        caller.remove(reg);
    }
    caller.remove(aarch64::LR);
    caller.set(aarch64::FP, caller_fp);
    caller.set(aarch64::SP, cfa);
    caller.set(aarch64::PC, caller_pc);
    Ok(UnwindStep {
        registers: caller,
        cfa: VirtualAddress::new(cfa),
        signal_frame: false,
    })
}

fn is_darwin_leaf_frame(
    target: TargetDescription,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Option<(u64, u64)> {
    let raw_lr = registers.get(aarch64::LR)?;
    let caller_pc = strip_code_address(target, raw_lr);
    if caller_pc == 0 {
        return None;
    }
    let sp = registers.get(aarch64::SP)?;
    // If `[fp + 8]` holds the same return address as `lr`, this function already
    // pushed its own `(x29, x30)` frame record and should unwind via `fp`.
    if let Some(fp) = registers.get(aarch64::FP)
        && fp != 0
        && memory.read_u64(VirtualAddress::new(fp.wrapping_add(8))) == Some(raw_lr)
    {
        return None;
    }
    Some((sp, caller_pc))
}

pub(in crate::debug_info) fn aarch64_darwin_leaf_or_frame_cfa(
    target: TargetDescription,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Result<VirtualAddress, UnwindTermination> {
    if let Some((sp, _)) = is_darwin_leaf_frame(target, registers, memory) {
        return Ok(VirtualAddress::new(sp));
    }
    aarch64_cfa(registers)
}

pub(in crate::debug_info) fn aarch64_darwin_leaf_or_frame_caller(
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[crate::unwind::DwarfRegister],
    memory: &mut dyn MemoryReader,
) -> Result<UnwindStep, UnwindTermination> {
    if let Some((sp, caller_pc)) = is_darwin_leaf_frame(target, registers, memory) {
        let mut caller = registers.clone();
        for &reg in clobbered {
            caller.remove(reg);
        }
        caller.remove(aarch64::LR);
        caller.set(aarch64::SP, sp);
        caller.set(aarch64::PC, caller_pc);
        return Ok(UnwindStep {
            registers: caller,
            cfa: VirtualAddress::new(sp),
            signal_frame: false,
        });
    }
    aarch64_caller(target, registers, memory)
}

fn read_code_from_memory(
    start: VirtualAddress,
    buf: &mut [u8],
    memory: &mut dyn MemoryReader,
) -> bool {
    if buf.len() != 16 {
        return false;
    }
    let Some(w0) = memory.read_u64(start) else {
        return false;
    };
    let Some(w1) = memory.read_u64(VirtualAddress::new(start.get().wrapping_add(8))) else {
        return false;
    };
    if let Some((lo, hi)) = buf.split_at_mut_checked(8) {
        lo.copy_from_slice(&w0.to_le_bytes());
        hi.copy_from_slice(&w1.to_le_bytes());
        return true;
    }
    false
}

fn frame_with_code(
    address: VirtualAddress,
    read_code: impl FnOnce(VirtualAddress, &mut [u8]) -> bool,
) -> CodeFrame {
    let address = address.get();
    let based = CodeFrame::Based {
        offset: 16,
        below: Below::Unknown,
    };
    let Some(start) = address.checked_sub(BEFORE) else {
        return based;
    };
    let mut bytes = [0_u8; 16];
    debug_assert_eq!(bytes.len() as u64, BEFORE + FROM);
    if !read_code(VirtualAddress::new(start), &mut bytes) {
        return based;
    }
    frame_at(&bytes, start, address).unwrap_or(based)
}

fn frame_at(bytes: &[u8], start: u64, address: u64) -> Option<CodeFrame> {
    let at = usize::try_from(address - start).ok()?;
    // Unwinding a caller passes `return_address - 1` (the last byte of the `call`).
    // If bytes ending at `address` decode as a `call`, we are mid-frame and must not
    // misread the call's displacement byte as a `ret` or `push rbp`.
    let ends_call = (2..=7).any(|length: usize| {
        let Some(from) = (at + 1).checked_sub(length) else {
            return false;
        };
        let Some(window) = bytes.get(from..=at) else {
            return false;
        };
        let mut decoder = Decoder::with_ip(64, window, start + from as u64, DecoderOptions::NONE);
        let instruction = decoder.decode();
        !instruction.is_invalid()
            && matches!(
                instruction.flow_control(),
                FlowControl::Call | FlowControl::IndirectCall
            )
            && instruction.next_ip() == address + 1
    });
    if ends_call {
        return None;
    }

    let decode = |offset: usize| {
        let mut decoder = Decoder::with_ip(
            64,
            bytes.get(offset..)?,
            start + offset as u64,
            DecoderOptions::NONE,
        );
        Some(decoder.decode())
    };
    let here = decode(at)?;
    let pushes_frame_pointer = |instruction: &iced_x86::Instruction| {
        super::x86_64::is_push_register(instruction, iced_x86::Register::RBP)
    };
    let sets_frame_pointer = |instruction: &iced_x86::Instruction| {
        super::x86_64::is_register_move(
            instruction,
            iced_x86::Register::RBP,
            iced_x86::Register::RSP,
        )
    };
    let entry = CodeFrame::Stack {
        pushed: 0,
        caller_frame_pointer: CallerFramePointer::Kept,
    };

    if here.mnemonic() == Mnemonic::Ret {
        return Some(entry);
    }
    if pushes_frame_pointer(&here) && decode(at + 1).is_some_and(|next| sets_frame_pointer(&next)) {
        return Some(entry);
    }
    let previous = at.checked_sub(1).and_then(decode);
    if sets_frame_pointer(&here) && previous.is_some_and(|previous| pushes_frame_pointer(&previous))
    {
        return Some(CodeFrame::Stack {
            pushed: 8,
            caller_frame_pointer: CallerFramePointer::Saved(16),
        });
    }
    None
}

impl UnwindInfo for RuntimeCodeUnwind {
    fn cfa(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> Result<VirtualAddress, UnwindTermination> {
        cfa_at_for(
            self.target,
            VirtualAddress::new(address.get()),
            registers,
            memory,
        )
    }

    fn unwind(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> Result<UnwindStep, UnwindTermination> {
        caller_at_for(
            self.target,
            VirtualAddress::new(address.get()),
            registers,
            memory,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 0x1000;

    fn frame(code: &[u8], at: u64) -> Option<CodeFrame> {
        frame_at(code, START, START + at)
    }

    #[test]
    fn a_frame_entering_or_leaving_is_proved_by_its_instructions() {
        let code = [
            0x55, 0x48, 0x89, 0xe5, 0x56, 0x41, 0xff, 0x55, 0x40, 0x48, 0x89, 0xec, 0x5d, 0xc3,
        ];
        let entry = Some(CodeFrame::Stack {
            pushed: 0,
            caller_frame_pointer: CallerFramePointer::Kept,
        });
        assert_eq!(frame(&code, 0), entry);
        assert_eq!(
            frame(&code, 1),
            Some(CodeFrame::Stack {
                pushed: 8,
                caller_frame_pointer: CallerFramePointer::Saved(16),
            })
        );
        for at in [4, 5, 8, 9, 12] {
            assert_eq!(frame(&code, at), None, "{at}");
        }
        assert_eq!(frame(&code, 13), entry);
    }

    #[test]
    fn the_end_of_a_call_is_a_callers_frame_whatever_its_bytes_say() {
        let code = [0xe8, 0x00, 0x00, 0x00, 0xc3, 0x55, 0x48, 0x89, 0xe5];
        assert_eq!(frame(&code, 4), None);
        let code = [0xe8, 0x00, 0x00, 0x00, 0x55, 0x48, 0x89, 0xe5];
        assert_eq!(frame(&code, 4), None);
    }

    #[test]
    fn aarch64_runtime_code_and_darwin_leaf_fallback_unwind_cleanly() {
        struct MapMem(std::collections::BTreeMap<u64, u64>);
        impl MemoryReader for MapMem {
            fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
                self.0.get(&address.get()).copied()
            }
        }

        let target = TargetDescription::AARCH64_MACOS;
        let mut mem = MapMem(std::collections::BTreeMap::from([
            (0x2000, 0x2040),
            (0x2008, 0x8000_0001_0000_5554), // PAC-signed return address
        ]));

        // Frame-pointer chain (e.g. V8 JIT frame on arm64)
        let regs = RegisterFile::new([(aarch64::FP, 0x2000), (aarch64::SP, 0x1ff0)]);
        assert_eq!(
            cfa_at_for(target, VirtualAddress::new(0x3000), &regs, &mut mem),
            Ok(VirtualAddress::new(0x2010))
        );
        let step = caller_at_for(target, VirtualAddress::new(0x3000), &regs, &mut mem)
            .expect("aarch64 FP unwind");
        assert_eq!(step.cfa, VirtualAddress::new(0x2010));
        assert_eq!(step.registers.get(aarch64::FP), Some(0x2040));
        assert_eq!(step.registers.get(aarch64::SP), Some(0x2010));
        assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_5554));
        assert_eq!(step.registers.get(aarch64::LR), None);

        // Leaf syscall stub (LR != [fp + 8]) unwinds via LR with SP as CFA.
        let leaf_regs = RegisterFile::new([
            (aarch64::FP, 0x2000),
            (aarch64::SP, 0x1fe0),
            (aarch64::LR, 0x1_0000_9998),
        ]);
        assert_eq!(
            aarch64_darwin_leaf_or_frame_cfa(target, &leaf_regs, &mut mem),
            Ok(VirtualAddress::new(0x1fe0))
        );
        let leaf = aarch64_darwin_leaf_or_frame_caller(
            target,
            &leaf_regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
        )
        .expect("darwin leaf unwind");
        assert_eq!(leaf.cfa, VirtualAddress::new(0x1fe0));
        assert_eq!(leaf.registers.get(aarch64::FP), Some(0x2000));
        assert_eq!(leaf.registers.get(aarch64::SP), Some(0x1fe0));
        assert_eq!(leaf.registers.get(aarch64::PC), Some(0x1_0000_9998));
        assert_eq!(leaf.registers.get(aarch64::LR), None);
    }

    #[test]
    fn x86_64_code_aware_fp_unwind_handles_prologue_body_and_epilogue() {
        use crate::unwind::x86_64;

        struct MapMem(std::collections::BTreeMap<u64, u64>);
        impl MemoryReader for MapMem {
            fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
                self.0.get(&address.get()).copied()
            }
        }

        // Standard frame-pointer function:
        //   0x1000: push rbp (0x55)
        //   0x1001: mov rbp, rsp (0x48 0x89 0xe5)
        //   0x1004: nop; nop; nop; nop
        //   0x1008: pop rbp (0x5d)
        //   0x1009: ret (0xc3)
        let code: [u8; 10] = [0x55, 0x48, 0x89, 0xe5, 0x90, 0x90, 0x90, 0x90, 0x5d, 0xc3];
        let base = 0x1000_u64;
        let read_code = |addr: VirtualAddress, buf: &mut [u8]| -> bool {
            let start = addr.get();
            for (i, slot) in buf.iter_mut().enumerate() {
                let pc = start.wrapping_add(i as u64);
                *slot = pc
                    .checked_sub(base)
                    .and_then(|off| usize::try_from(off).ok())
                    .and_then(|idx| code.get(idx).copied())
                    .unwrap_or(0x90);
            }
            true
        };

        let mut mem = MapMem(std::collections::BTreeMap::from([
            // Caller frame at rbp = 0x7000 (saved rbp = 0x7080, ret = 0x4000)
            (0x7000, 0x7080),
            (0x7008, 0x4000),
            // At function entry (rsp = 0x6ff8 -> ret = 0x5000)
            (0x6ff8, 0x5000),
            // After push rbp (rsp = 0x6ff0 -> saved rbp = 0x7000, ret = 0x5000)
            (0x6ff0, 0x7000),
        ]));

        // At entry `push rbp` (0x1000): CFA = rsp + 8, ret = [rsp], caller rbp = current rbp.
        let entry_regs = RegisterFile::new([
            (x86_64::RSP, 0x6ff8),
            (x86_64::RBP, 0x7000),
            (x86_64::RIP, 0x1000),
        ]);
        let entry = caller_at_with_code(
            TargetDescription::X86_64,
            VirtualAddress::new(0x1000),
            &entry_regs,
            &mut mem,
            read_code,
        )
        .expect("entry unwind");
        assert_eq!(entry.cfa, VirtualAddress::new(0x7000));
        assert_eq!(entry.registers.get(x86_64::RIP), Some(0x5000));
        assert_eq!(entry.registers.get(x86_64::RBP), Some(0x7000));

        // After `push rbp`, before `mov rbp, rsp` (0x1001): CFA = rsp + 16, saved rbp = [rsp].
        let pushed_regs = RegisterFile::new([
            (x86_64::RSP, 0x6ff0),
            (x86_64::RBP, 0x7000),
            (x86_64::RIP, 0x1001),
        ]);
        let pushed = caller_at_with_code(
            TargetDescription::X86_64,
            VirtualAddress::new(0x1001),
            &pushed_regs,
            &mut mem,
            read_code,
        )
        .expect("post-push unwind");
        assert_eq!(pushed.cfa, VirtualAddress::new(0x7000));
        assert_eq!(pushed.registers.get(x86_64::RIP), Some(0x5000));
        assert_eq!(pushed.registers.get(x86_64::RBP), Some(0x7000));

        // Mid-body (0x1005): follows rbp chain (CFA = rbp + 16, ret = [rbp+8], rbp = [rbp]).
        let body_regs = RegisterFile::new([
            (x86_64::RSP, 0x6fc0),
            (x86_64::RBP, 0x7000),
            (x86_64::RIP, 0x1005),
        ]);
        let body = caller_at_with_code(
            TargetDescription::X86_64,
            VirtualAddress::new(0x1005),
            &body_regs,
            &mut mem,
            read_code,
        )
        .expect("body unwind");
        assert_eq!(body.cfa, VirtualAddress::new(0x7010));
        assert_eq!(body.registers.get(x86_64::RIP), Some(0x4000));
        assert_eq!(body.registers.get(x86_64::RBP), Some(0x7080));

        // Epilogue `ret` (0x1009): CFA = rsp + 8, ret = [rsp], caller rbp = current rbp.
        let ret_regs = RegisterFile::new([
            (x86_64::RSP, 0x6ff8),
            (x86_64::RBP, 0x7000),
            (x86_64::RIP, 0x1009),
        ]);
        let epilogue = caller_at_with_code(
            TargetDescription::X86_64,
            VirtualAddress::new(0x1009),
            &ret_regs,
            &mut mem,
            read_code,
        )
        .expect("epilogue ret unwind");
        assert_eq!(epilogue.cfa, VirtualAddress::new(0x7000));
        assert_eq!(epilogue.registers.get(x86_64::RIP), Some(0x5000));
        assert_eq!(epilogue.registers.get(x86_64::RBP), Some(0x7000));
    }
}
