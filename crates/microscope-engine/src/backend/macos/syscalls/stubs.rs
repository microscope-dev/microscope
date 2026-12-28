//! Pure-Rust ARM64 `svc #0x80` stub scanner and single-instruction emulator
//! for macOS `libsystem_kernel.dylib` and `/usr/lib/dyld`.
//!
//! Each Darwin arm64 syscall stub has the form:
//! - entry: `movz x16, #nr` (BSD), `movn x16, #imm` (Mach `- (imm + 1)`), or
//!   `movz x16, #0` / `mov x16, x0` (indirect `syscall()`)
//! - trap:  `svc #0x80` (`0xd400_1001`)
//! - exit:  `b.lo cerror` / `ret` / `b` / `cbz` / `tbz` / `nop` / etc.
//!
//! Patching `brk #0` onto `entry_addr` and `exit_addr` and emulating each
//! replaced instruction inline inside `MachExceptionSession`'s MIG `2407/2507`
//! `ReplyNow` handler avoids single-stepping and unpatch races completely.

#![cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "compiled on non-macOS hosts solely to expose fuzz_darwin_syscall_stubs"
    )
)]

use crate::syscalls::{Abi, SyscallId};
use microscope_debuginfo::aarch64::Insn;

#[cfg(target_os = "macos")]
use super::super::wire::ArmThreadState64;
#[cfg(not(target_os = "macos"))]
use super::macos_wire::ArmThreadState64;

/// `svc #0x80` encoding on `AArch64`.
pub const SVC_0X80: u32 = 0xd400_1001;

/// CPSR flag bits on `AArch64` (`NZCV`).
const CPSR_N: u32 = 1 << 31;
const CPSR_Z: u32 = 1 << 30;
const CPSR_C: u32 = 1 << 29;
const CPSR_V: u32 = 1 << 28;

/// Kind of syscall stub discovered before `svc #0x80`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StubKind {
    /// Direct BSD syscall (`movz x16, #nr`, `nr > 0`).
    BsdDirect(u16),
    /// Indirect BSD syscall (`SYS_syscall = 0`: `movz x16, #0` or `mov x16, x0`).
    BsdIndirect,
    /// Direct Mach trap (`movn x16, #imm` -> trap `imm + 1`, `x16 = -(trap as i64)`).
    MachDirect(u16),
}

impl StubKind {
    #[must_use]
    pub fn syscall_id(self) -> SyscallId {
        match self {
            Self::BsdDirect(nr) => SyscallId::new(Abi::DarwinBsd, u32::from(nr)),
            Self::BsdIndirect => SyscallId::new(Abi::DarwinBsd, 0),
            Self::MachDirect(nr) => SyscallId::new(Abi::DarwinMach, u32::from(nr)),
        }
    }
}

/// Decoded entry instruction emulated in software at `entry_addr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryInsn {
    /// `movz x16, #imm` / `movn x16, #imm`: writes `x16 = value`, `pc = entry_addr + 4`.
    SetX16(u64),
    /// `mov x16, x0` / `mov w16, w0`: writes `x16 = x0` (or `w0`), `pc = entry_addr + 4`.
    CopyX0ToX16 { is_64: bool },
}

impl EntryInsn {
    /// Emulates the entry instruction inline on `state` and advances `pc` to `svc #0x80`.
    pub const fn emulate(self, state: &mut ArmThreadState64, entry_addr: u64) {
        match self {
            Self::SetX16(val) => {
                state.x[16] = val;
            }
            Self::CopyX0ToX16 { is_64 } => {
                state.x[16] = if is_64 {
                    state.x[0]
                } else {
                    state.x[0] & 0xffff_ffff
                };
            }
        }
        state.pc = entry_addr.wrapping_add(4);
    }
}

/// Decoded exit instruction at `svc_addr + 4` emulated in software.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitInsn {
    /// `ret` (`0xd65f_03c0`): `pc = lr`.
    Ret,
    /// `b.cond target`: conditional branch evaluating `cond` against `cpsr`.
    BranchCond { cond: u8, target: u64 },
    /// `b target`: unconditional PC-relative branch.
    Branch { target: u64 },
    /// `cbz` / `cbnz rt, target`.
    Cbz {
        is_64: bool,
        is_nz: bool,
        rt: u8,
        target: u64,
    },
    /// `tbz` / `tbnz rt, #bit, target`.
    Tbz {
        is_nz: bool,
        bit: u8,
        rt: u8,
        target: u64,
    },
    /// `nop` / `pacibsp` / `bti` hint: `pc = exit_addr + 4`.
    Nop,
    /// `mov rd, rm` (`orr rd, xzr, rm`): copies register and advances `pc`.
    MovReg { is_64: bool, rd: u8, rm: u8 },
    /// `movz` / `movn rd, #imm`: writes immediate to `rd` and advances `pc`.
    MovImm { is_64: bool, rd: u8, value: u64 },
}

impl ExitInsn {
    /// Emulates the exit instruction inline on `state`.
    pub fn emulate(self, state: &mut ArmThreadState64, exit_addr: u64) {
        let fallthrough = exit_addr.wrapping_add(4);
        match self {
            Self::Ret => {
                state.pc = state.lr;
            }
            Self::BranchCond { cond, target } => {
                state.pc = if eval_cond(cond, state.cpsr) {
                    target
                } else {
                    fallthrough
                };
            }
            Self::Branch { target } => {
                state.pc = target;
            }
            Self::Cbz {
                is_64,
                is_nz,
                rt,
                target,
            } => {
                let raw = read_gp(state, rt);
                let val = if is_64 {
                    raw
                } else {
                    raw & u64::from(u32::MAX)
                };
                let taken = (val != 0) == is_nz;
                state.pc = if taken { target } else { fallthrough };
            }
            Self::Tbz {
                is_nz,
                bit,
                rt,
                target,
            } => {
                let val = read_gp(state, rt);
                let set = ((val >> u32::from(bit)) & 1) != 0;
                state.pc = if set == is_nz { target } else { fallthrough };
            }
            Self::Nop => {
                state.pc = fallthrough;
            }
            Self::MovReg { is_64, rd, rm } => {
                let raw = read_gp(state, rm);
                let val = if is_64 {
                    raw
                } else {
                    raw & u64::from(u32::MAX)
                };
                write_gp(state, rd, val);
                state.pc = fallthrough;
            }
            Self::MovImm { is_64, rd, value } => {
                let val = if is_64 {
                    value
                } else {
                    value & u64::from(u32::MAX)
                };
                write_gp(state, rd, val);
                state.pc = fallthrough;
            }
        }
    }
}

fn read_gp(state: &ArmThreadState64, reg: u8) -> u64 {
    match reg {
        0..=28 => state.x.get(usize::from(reg)).copied().unwrap_or(0),
        29 => state.fp,
        30 => state.lr,
        _ => 0,
    }
}

fn write_gp(state: &mut ArmThreadState64, reg: u8, val: u64) {
    match reg {
        0..=28 => {
            if let Some(slot) = state.x.get_mut(usize::from(reg)) {
                *slot = val;
            }
        }
        29 => state.fp = val,
        30 => state.lr = val,
        _ => {}
    }
}

/// Evaluates an `AArch64` 4-bit condition code (`cond`) against `cpsr` NZCV flags.
#[must_use]
pub const fn eval_cond(cond: u8, cpsr: u32) -> bool {
    let n = (cpsr & CPSR_N) != 0;
    let z = (cpsr & CPSR_Z) != 0;
    let c = (cpsr & CPSR_C) != 0;
    let v = (cpsr & CPSR_V) != 0;
    let base = match cond >> 1 {
        0 => z,            // EQ / NE
        1 => c,            // CS(HS) / CC(LO)
        2 => n,            // MI / PL
        3 => v,            // VS / VC
        4 => c && !z,      // HI / LS
        5 => n == v,       // GE / LT
        6 => !z && n == v, // GT / LE
        _ => true,         // AL / NV
    };
    if (cond & 1) == 1 && (cond >> 1) != 7 {
        !base
    } else {
        base
    }
}

/// Returns whether the ARM64 carry flag (`CPSR.C`) is set (indicating a Darwin
/// BSD syscall error in `x0`).
#[must_use]
pub const fn cpsr_carry(cpsr: u32) -> bool {
    (cpsr & CPSR_C) != 0
}

/// One discovered, patchable `svc #0x80` stub in target virtual memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyscallStub {
    pub kind: StubKind,
    pub entry_addr: u64,
    pub entry_orig: [u8; 4],
    pub entry_insn: EntryInsn,
    pub svc_addr: u64,
    pub exit_addr: u64,
    pub exit_orig: [u8; 4],
    pub exit_insn: ExitInsn,
}

/// Result of scanning one or more Mach-O executable images for `svc #0x80` stubs.
#[derive(Debug, Default, Clone)]
pub struct StubScan {
    pub stubs: Vec<SyscallStub>,
    pub unmatched: u64,
}

/// Scans an executable byte slice whose runtime virtual start address is `base_va`
/// for all `svc #0x80` syscall stubs.
#[must_use]
pub fn scan_text(base_va: u64, bytes: &[u8]) -> StubScan {
    let mut scan = StubScan::default();
    let (chunks, _) = bytes.as_chunks::<4>();
    if chunks.len() < 3 {
        return scan;
    }

    for idx in 1..chunks.len().saturating_sub(1) {
        let Some(&word_bytes) = chunks.get(idx) else {
            break;
        };
        let word = u32::from_le_bytes(word_bytes);
        if word != SVC_0X80 {
            continue;
        }
        let svc_addr = base_va.wrapping_add((idx as u64).wrapping_mul(4));
        let Some(&prev_bytes) = chunks.get(idx - 1) else {
            scan.unmatched += 1;
            continue;
        };
        let Some(&next_bytes) = chunks.get(idx + 1) else {
            scan.unmatched += 1;
            continue;
        };
        let prev_word = u32::from_le_bytes(prev_bytes);
        let next_word = u32::from_le_bytes(next_bytes);
        let entry_addr = svc_addr.wrapping_sub(4);
        let exit_addr = svc_addr.wrapping_add(4);

        let Some((kind, entry_insn)) = decode_entry(prev_word) else {
            scan.unmatched += 1;
            continue;
        };
        let Some(exit_insn) = decode_exit(next_word, exit_addr) else {
            scan.unmatched += 1;
            continue;
        };

        scan.stubs.push(SyscallStub {
            kind,
            entry_addr,
            entry_orig: prev_bytes,
            entry_insn,
            svc_addr,
            exit_addr,
            exit_orig: next_bytes,
            exit_insn,
        });
    }

    scan
}

fn decode_entry(word: u32) -> Option<(StubKind, EntryInsn)> {
    // movz x16, #imm16 (shift 0): 1_10_100101_00_imm16_10000 = 0xd280_0010
    if (word & 0xff80_001f) == 0xd280_0010 || (word & 0xff80_001f) == 0x5280_0010 {
        let imm = ((word >> 5) & 0xffff) as u16;
        let kind = if imm == 0 {
            StubKind::BsdIndirect
        } else {
            StubKind::BsdDirect(imm)
        };
        return Some((kind, EntryInsn::SetX16(u64::from(imm))));
    }
    // movn x16, #imm16 (shift 0): 1_00_100101_00_imm16_10000 = 0x9280_0010
    // Encodes negative Mach trap number `!(imm as u64)` = `-(imm + 1)`.
    if (word & 0xff80_001f) == 0x9280_0010 || (word & 0xff80_001f) == 0x1280_0010 {
        let imm = ((word >> 5) & 0xffff) as u16;
        let trap = imm.checked_add(1)?;
        let val = if (word >> 31) != 0 {
            !u64::from(imm)
        } else {
            u64::from(!u32::from(imm))
        };
        return Some((StubKind::MachDirect(trap), EntryInsn::SetX16(val)));
    }
    // mov x16, x0 (`orr x16, xzr, x0` = 0xaa00_03f0) or `mov w16, w0` (0x2a00_03f0).
    if word == 0xaa00_03f0 {
        return Some((
            StubKind::BsdIndirect,
            EntryInsn::CopyX0ToX16 { is_64: true },
        ));
    }
    if word == 0x2a00_03f0 {
        return Some((
            StubKind::BsdIndirect,
            EntryInsn::CopyX0ToX16 { is_64: false },
        ));
    }
    None
}

fn decode_exit(word: u32, pc: u64) -> Option<ExitInsn> {
    // Use `microscope_debuginfo::aarch64::Insn` for standard decoded forms first.
    match Insn::decode(word) {
        Insn::Ret { rn: 30 } => return Some(ExitInsn::Ret),
        Insn::Pacibsp | Insn::Nop => return Some(ExitInsn::Nop),
        _ => {}
    }

    // B.cond imm19: 0101_0100_imm19_0_cond
    if (word & 0xff00_0010) == 0x5400_0000 {
        let cond = (word & 0xf) as u8;
        let imm19 = sign_extend((word >> 5) & 0x7_ffff, 19);
        let target = pc.wrapping_add_signed(imm19 << 2);
        return Some(ExitInsn::BranchCond { cond, target });
    }

    // Unconditional B imm26: 0001_01_imm26
    if (word & 0xfc00_0000) == 0x1400_0000 {
        let imm26 = sign_extend(word & 0x03ff_ffff, 26);
        let target = pc.wrapping_add_signed(imm26 << 2);
        return Some(ExitInsn::Branch { target });
    }

    // CBZ / CBNZ: sf_011010_op_imm19_rt
    if (word & 0x7e00_0000) == 0x3400_0000 {
        let is_64 = (word >> 31) != 0;
        let is_nz = ((word >> 24) & 1) != 0;
        let rt = (word & 0x1f) as u8;
        let imm19 = sign_extend((word >> 5) & 0x7_ffff, 19);
        let target = pc.wrapping_add_signed(imm19 << 2);
        return Some(ExitInsn::Cbz {
            is_64,
            is_nz,
            rt,
            target,
        });
    }

    // TBZ / TBNZ: b5_011011_op_b40_imm14_rt
    if (word & 0x7e00_0000) == 0x3600_0000 {
        let b5 = ((word >> 31) & 1) as u8;
        let is_nz = ((word >> 24) & 1) != 0;
        let b40 = ((word >> 19) & 0x1f) as u8;
        let bit = (b5 << 5) | b40;
        let rt = (word & 0x1f) as u8;
        let imm14 = sign_extend((word >> 5) & 0x3fff, 14);
        let target = pc.wrapping_add_signed(imm14 << 2);
        return Some(ExitInsn::Tbz {
            is_nz,
            bit,
            rt,
            target,
        });
    }

    // MOV (register): orr rd, xzr/wzr, rm (shift 0): sf_0101010_00_0_rm_000000_11111_rd
    if (word & 0x7fe0_ffe0) == 0x2a00_03e0 {
        let is_64 = (word >> 31) != 0;
        let rm = ((word >> 16) & 0x1f) as u8;
        let rd = (word & 0x1f) as u8;
        if rd < 31 {
            return Some(ExitInsn::MovReg { is_64, rd, rm });
        }
    }

    // MOVZ / MOVN rd, #imm16, lsl #(hw*16)
    if (word & 0x5f80_0000) == 0x5280_0000 {
        let is_64 = (word >> 31) != 0;
        let is_movn = ((word >> 30) & 1) == 0;
        let hw = (word >> 21) & 3;
        let rd = (word & 0x1f) as u8;
        if rd < 31 && (is_64 || hw < 2) {
            let shifted = u64::from((word >> 5) & 0xffff) << (hw * 16);
            let value = if is_movn { !shifted } else { shifted };
            return Some(ExitInsn::MovImm { is_64, rd, value });
        }
    }

    // Hint instructions (BTI, XPACI, AUTIBSP, etc.): 0xd503_201f..0xd503_2fff
    if (word & 0xffff_f01f) == 0xd503_201f {
        return Some(ExitInsn::Nop);
    }

    None
}

const fn sign_extend(val: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    (((val as u64) << shift).cast_signed()) >> shift
}

/// Scans an arbitrary Mach-O or raw arm64 byte buffer for `svc #0x80` stubs
/// (entry point for the `darwin-syscall-stubs` libFuzzer target).
pub fn fuzz_darwin_syscall_stubs(data: &[u8]) {
    fuzz_scan(data);
}

/// Scans an arbitrary Mach-O or raw arm64 byte buffer for `svc #0x80` stubs.
pub fn fuzz_scan(data: &[u8]) {
    let _ = scan_text(0x1_0000_0000, data);
    if let Ok(slice) = crate::debug_info::macho::extract_macho_slice(data)
        && let Ok(obj) = object::File::parse(slice)
    {
        use object::{Object as _, ObjectSection as _};
        for section in obj.sections() {
            if section.name().ok() == Some("__text")
                && let Ok(bytes) = section.data()
            {
                let _ = scan_text(section.address(), bytes);
            }
        }
    }
}

/// Scans `libsystem_kernel.dylib` (from the host `dyld_shared_cache`) and
/// `/usr/lib/dyld` (from disk), rebasing every discovered stub by the live
/// target's `dyld_all_image_infos` runtime load addresses.
#[cfg(target_os = "macos")]
pub fn scan_process_stubs(task: &super::super::task::MacosTask) -> StubScan {
    let mut combined = StubScan::default();
    let Ok(snap) = super::super::dyld::read_dyld_snapshot(task, false) else {
        return combined;
    };

    for img in snap.images {
        let Some(path_str) = img.path.to_str() else {
            continue;
        };
        if path_str == "/usr/lib/system/libsystem_kernel.dylib" {
            if let Some(sub) = scan_shared_cache_image(path_str, img.load_address) {
                combined.stubs.extend(sub.stubs);
                combined.unmatched = combined.unmatched.saturating_add(sub.unmatched);
            }
        } else if path_str == "/usr/lib/dyld"
            && let Some(sub) = scan_disk_macho(&img.path, img.load_address)
        {
            combined.stubs.extend(sub.stubs);
            combined.unmatched = combined.unmatched.saturating_add(sub.unmatched);
        }
    }

    combined
}

#[cfg(target_os = "macos")]
fn scan_shared_cache_image(path: &str, runtime_load_addr: u64) -> Option<StubScan> {
    let cache = super::super::debug_modules::system_shared_cache()?;
    let (text_vmaddr, sections) = cache.image_text_sections(path)?;
    let slide = runtime_load_addr.wrapping_sub(text_vmaddr);
    let mut out = StubScan::default();
    for (sec_addr, data) in sections {
        let sub = scan_text(sec_addr.wrapping_add(slide), &data);
        out.stubs.extend(sub.stubs);
        out.unmatched = out.unmatched.saturating_add(sub.unmatched);
    }
    Some(out)
}

#[cfg(target_os = "macos")]
fn scan_disk_macho(path: &std::path::Path, runtime_load_addr: u64) -> Option<StubScan> {
    use object::{Object as _, ObjectSection as _, ObjectSegment as _};
    let raw = std::fs::read(path).ok()?;
    let macho_bytes = crate::debug_info::macho::extract_macho_slice(&raw).ok()?;
    let obj = object::File::parse(macho_bytes).ok()?;
    let text_vmaddr = obj
        .segments()
        .find(|s| s.name().ok().flatten() == Some("__TEXT"))
        .map(|s| s.address())?;
    let slide = runtime_load_addr.wrapping_sub(text_vmaddr);
    let mut out = StubScan::default();
    for section in obj.sections() {
        if section.name().ok() == Some("__text")
            && let Ok(data) = section.data()
        {
            let sub = scan_text(section.address().wrapping_add(slide), data);
            out.stubs.extend(sub.stubs);
            out.unmatched = out.unmatched.saturating_add(sub.unmatched);
        }
    }
    Some(out)
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn scans_real_dyld_and_libsystem_kernel_stubs_with_high_match_rate() {
        let dyld = scan_disk_macho(std::path::Path::new("/usr/lib/dyld"), 0x1_8000_0000)
            .expect("scan /usr/lib/dyld");
        eprintln!(
            "/usr/lib/dyld stubs: matched={} unmatched={}",
            dyld.stubs.len(),
            dyld.unmatched
        );
        assert!(dyld.stubs.len() > 120, "expected >120 dyld stubs");
        assert_eq!(
            dyld.unmatched, 0,
            "expected 0 unmatched stubs in /usr/lib/dyld"
        );

        let kernel =
            scan_shared_cache_image("/usr/lib/system/libsystem_kernel.dylib", 0x1_8000_0000)
                .expect("scan libsystem_kernel.dylib from shared cache");
        let bsd_count = kernel
            .stubs
            .iter()
            .filter(|s| matches!(s.kind, StubKind::BsdDirect(_) | StubKind::BsdIndirect))
            .count();
        let mach_count = kernel
            .stubs
            .iter()
            .filter(|s| matches!(s.kind, StubKind::MachDirect(_)))
            .count();
        eprintln!(
            "libsystem_kernel.dylib stubs: total={} (bsd={} mach={}) unmatched={}",
            kernel.stubs.len(),
            bsd_count,
            mach_count,
            kernel.unmatched
        );
        assert!(
            bsd_count > 300,
            "expected >300 BSD stubs in libsystem_kernel"
        );
        assert!(
            mach_count > 40,
            "expected >40 Mach stubs in libsystem_kernel"
        );
        // Verify indirect `syscall` (0), `open` (5), `read` (3), `write` (4), `close` (6), `getpid` (20) are found.
        for nr in [3_u16, 4, 5, 6, 20] {
            assert!(
                kernel
                    .stubs
                    .iter()
                    .any(|s| s.kind == StubKind::BsdDirect(nr)),
                "missing BSD stub {nr} in libsystem_kernel.dylib"
            );
        }
    }

    #[test]
    fn emulates_entry_and_exit_instructions_accurately() {
        let mut st = ArmThreadState64::default();
        EntryInsn::SetX16(4).emulate(&mut st, 0x1000);
        assert_eq!(st.x[16], 4);
        assert_eq!(st.pc, 0x1004);

        // b.lo taken when carry == 0
        st.cpsr = 0;
        ExitInsn::BranchCond {
            cond: 3, // LO (CC)
            target: 0x1028,
        }
        .emulate(&mut st, 0x1008);
        assert_eq!(st.pc, 0x1028);

        // b.lo fallthrough when carry == 1
        st.cpsr = CPSR_C;
        ExitInsn::BranchCond {
            cond: 3,
            target: 0x1028,
        }
        .emulate(&mut st, 0x1008);
        assert_eq!(st.pc, 0x100c);

        // ret sets pc = lr
        st.lr = 0x2000_0040;
        ExitInsn::Ret.emulate(&mut st, 0x1008);
        assert_eq!(st.pc, 0x2000_0040);
    }
}
