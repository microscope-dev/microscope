use std::collections::BTreeMap;

use super::*;

struct MapMemory(BTreeMap<u64, u64>);
impl MemoryReader for MapMemory {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        self.0.get(&address.get()).copied()
    }
}

fn build_regular_unwind_info(entries: &[(u32, u32)], end_off: u32) -> Vec<u8> {
    // Header (28 bytes) + 2 first-level index entries (24 bytes) = 52 bytes
    let index_off = 28_u32;
    let page_off = 52_u32;
    let mut out = Vec::new();
    out.extend_from_slice(&UNWIND_SECTION_VERSION.to_le_bytes());
    out.extend_from_slice(&index_off.to_le_bytes()); // common_off
    out.extend_from_slice(&0_u32.to_le_bytes()); // common_count
    out.extend_from_slice(&index_off.to_le_bytes()); // personality_off
    out.extend_from_slice(&0_u32.to_le_bytes()); // personality_count
    out.extend_from_slice(&index_off.to_le_bytes()); // index_off
    out.extend_from_slice(&2_u32.to_le_bytes()); // index_count

    let first_func = entries.first().map_or(0, |&(f, _)| f);
    // Entry 0
    out.extend_from_slice(&first_func.to_le_bytes());
    out.extend_from_slice(&page_off.to_le_bytes());
    out.extend_from_slice(&page_off.to_le_bytes());
    // Sentinel entry 1
    out.extend_from_slice(&end_off.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&page_off.to_le_bytes());

    // Second-level regular page header (8 bytes)
    out.extend_from_slice(&UNWIND_SECOND_LEVEL_REGULAR.to_le_bytes());
    out.extend_from_slice(&8_u16.to_le_bytes());
    out.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
    for &(func_off, encoding) in entries {
        out.extend_from_slice(&func_off.to_le_bytes());
        out.extend_from_slice(&encoding.to_le_bytes());
    }
    out
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests all four ARM64 compact-unwind modes and callee-saved register slots"
)]
fn decodes_all_four_arm64_modes_and_callee_saved_pairs() {
    let base = 0x1_0000_0000_u64;
    // 0x100: frameless stack=32 (2 * 16 -> 0x0200_2000)
    // 0x140: dwarf fallback offset 0x48 (0x0300_0048)
    // 0x180: frame with X19_X20 | X21_X22 | D8_D9 (0x0400_0103)
    // 0x200: frame_pac (0x0500_0000)
    // 0x240: none (0x0000_0000)
    let info = build_regular_unwind_info(
        &[
            (0x100, UNWIND_ARM64_MODE_FRAMELESS | (2 << 12)),
            (0x140, UNWIND_ARM64_MODE_DWARF | 0x48),
            (0x180, UNWIND_ARM64_MODE_FRAME | 0x103),
            (0x200, UNWIND_ARM64_MODE_FRAME_PAC),
            (0x240, UNWIND_ARM64_MODE_NONE),
        ],
        0x280,
    );

    let mut mem = MapMemory(BTreeMap::new());
    let fp = 0x1_6f00_1000_u64;
    // Frame layout for 0x0400_0103:
    // [fp] = caller_fp, [fp+8] = PAC-signed caller_lr
    // [fp-8] = x19, [fp-16] = x20, [fp-24] = x21, [fp-32] = x22, [fp-40] = d8, [fp-48] = d9
    mem.0.insert(fp, 0x1_6f00_2000);
    mem.0.insert(fp + 8, 0x00ab_0001_0000_9999);
    mem.0.insert(fp - 8, 0x1119);
    mem.0.insert(fp - 16, 0x1120);
    mem.0.insert(fp - 24, 0x1121);
    mem.0.insert(fp - 32, 0x1122);
    mem.0.insert(fp - 40, 0xdd08);
    mem.0.insert(fp - 48, 0xdd09);

    let regs = RegisterFile::new([
        (aarch64::SP, fp - 0x30),
        (aarch64::FP, fp),
        (aarch64::LR, 0x00cd_0001_0000_7777),
        (aarch64::X0, 0xdead),
    ]);

    // Mode 2: FRAMELESS (mid-body)
    let CompactUnwindResult::Unwound(step) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(base + 0x110),
        TargetDescription::AARCH64_MACOS,
        &regs,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        |_| None,
    ) else {
        panic!("expected frameless unwind");
    };
    assert_eq!(step.cfa.get(), (fp - 0x30) + 32);
    assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_7777));
    assert_eq!(step.registers.get(aarch64::X0), None);

    // Mode 3: DWARF fallback
    let CompactUnwindResult::UseDwarf { eh_frame_offset } = unwind_arm64(
        &info,
        base,
        ImageAddress::new(base + 0x150),
        TargetDescription::AARCH64_MACOS,
        &regs,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        |_| None,
    ) else {
        panic!("expected DWARF fallback");
    };
    assert_eq!(eh_frame_offset, 0x48);

    // Mode 4: FRAME with X19_X20 | X21_X22 | D8_D9 + PAC stripping
    let CompactUnwindResult::Unwound(step) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(base + 0x190),
        TargetDescription::AARCH64_MACOS,
        &regs,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        |_| None,
    ) else {
        panic!("expected frame unwind");
    };
    assert_eq!(step.cfa.get(), fp + 16);
    assert_eq!(step.registers.get(aarch64::FP), Some(0x1_6f00_2000));
    assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_9999));
    assert_eq!(step.registers.get(aarch64::X19), Some(0x1119));
    assert_eq!(step.registers.get(aarch64::X20), Some(0x1120));
    assert_eq!(step.registers.get(DwarfRegister::new(21)), Some(0x1121));
    assert_eq!(step.registers.get(DwarfRegister::new(22)), Some(0x1122));
    assert_eq!(step.registers.get(DwarfRegister::new(72)), Some(0xdd08));
    assert_eq!(step.registers.get(DwarfRegister::new(73)), Some(0xdd09));

    // Mode 5: FRAME_PAC
    let CompactUnwindResult::Unwound(step) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(base + 0x210),
        TargetDescription::AARCH64_MACOS,
        &regs,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        |_| None,
    ) else {
        panic!("expected frame_pac unwind");
    };
    assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_9999));

    // Mode 0: NONE
    assert!(matches!(
        unwind_arm64(
            &info,
            base,
            ImageAddress::new(base + 0x250),
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        ),
        CompactUnwindResult::NoEntry
    ));
}

#[test]
#[expect(
    clippy::similar_names,
    reason = "caller_sp and caller_fp are distinct register names"
)]
fn adjusts_frame_unwind_across_prologue_body_and_epilogue_instructions() {
    let base = 0x1_0000_0000_u64;
    let func = base + 0x100;
    let info = build_regular_unwind_info(&[(0x100, UNWIND_ARM64_MODE_FRAME)], 0x140);

    // Synthetic arm64 function:
    // +0x00: stp x29, x30, [sp, #-16]!   (0xa9bf_7bfd)
    // +0x04: mov x29, sp                 (0x9100_03fd)
    // +0x08: nop                         (0xd503_201f)
    // +0x0c: ldp x29, x30, [sp], #16     (0xa8c1_7bfd)
    // +0x10: ret                         (0xd65f_03c0)
    let code: [u32; 5] = [
        0xa9bf_7bfd,
        0x9100_03fd,
        0xd503_201f,
        0xa8c1_7bfd,
        0xd65f_03c0,
    ];
    let read_insn = |addr: u64| -> Option<u32> {
        let idx = usize::try_from(addr.checked_sub(func)? / 4).ok()?;
        code.get(idx).copied()
    };

    let caller_sp = 0x1_6f00_2000_u64;
    let caller_fp = 0x1_6f00_2040_u64;
    let caller_pc = 0x1_0000_5555_u64;
    let mut mem = MapMemory(BTreeMap::new());
    mem.0.insert(caller_sp - 16, caller_fp);
    mem.0.insert(caller_sp - 8, caller_pc);

    // 1. At +0x00 (entry, before stp): sp == caller_sp, fp == caller_fp, lr == caller_pc
    let regs_entry = RegisterFile::new([
        (aarch64::SP, caller_sp),
        (aarch64::FP, caller_fp),
        (aarch64::LR, caller_pc),
    ]);
    let CompactUnwindResult::Unwound(s0) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(func),
        TargetDescription::AARCH64_MACOS,
        &regs_entry,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        read_insn,
    ) else {
        panic!("entry unwind");
    };
    assert_eq!(s0.cfa.get(), caller_sp);
    assert_eq!(s0.registers.get(aarch64::FP), Some(caller_fp));
    assert_eq!(s0.registers.get(aarch64::PC), Some(caller_pc));

    // 2. At +0x04 (after stp, before mov x29, sp): sp == caller_sp - 16, fp still caller_fp
    let regs_after_stp = RegisterFile::new([
        (aarch64::SP, caller_sp - 16),
        (aarch64::FP, caller_fp),
        (aarch64::LR, caller_pc),
    ]);
    let CompactUnwindResult::Unwound(s1) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(func + 4),
        TargetDescription::AARCH64_MACOS,
        &regs_after_stp,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        read_insn,
    ) else {
        panic!("after-stp unwind");
    };
    assert_eq!(s1.cfa.get(), caller_sp);
    assert_eq!(s1.registers.get(aarch64::FP), Some(caller_fp));
    assert_eq!(s1.registers.get(aarch64::PC), Some(caller_pc));

    // 3. At +0x08 (body, after mov x29, sp): fp == caller_sp - 16
    let regs_body = RegisterFile::new([
        (aarch64::SP, caller_sp - 16),
        (aarch64::FP, caller_sp - 16),
        (aarch64::LR, 0xdead_beef),
    ]);
    let CompactUnwindResult::Unwound(s2) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(func + 8),
        TargetDescription::AARCH64_MACOS,
        &regs_body,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        read_insn,
    ) else {
        panic!("body unwind");
    };
    assert_eq!(s2.cfa.get(), caller_sp);
    assert_eq!(s2.registers.get(aarch64::FP), Some(caller_fp));
    assert_eq!(s2.registers.get(aarch64::PC), Some(caller_pc));

    // 4. At +0x10 (epilogue `ret`, after ldp): sp == caller_sp, fp == caller_fp, lr == caller_pc
    let CompactUnwindResult::Unwound(s3) = unwind_arm64(
        &info,
        base,
        ImageAddress::new(func + 16),
        TargetDescription::AARCH64_MACOS,
        &regs_entry,
        &aarch64::CALL_CLOBBERED_REGISTERS,
        &mut mem,
        read_insn,
    ) else {
        panic!("epilogue unwind");
    };
    assert_eq!(s3.cfa.get(), caller_sp);
    assert_eq!(s3.registers.get(aarch64::FP), Some(caller_fp));
    assert_eq!(s3.registers.get(aarch64::PC), Some(caller_pc));
}

#[test]
fn fuzz_compact_unwind_handles_arbitrary_inputs() {
    fuzz_compact_unwind(&[]);
    fuzz_compact_unwind(&[1, 0, 0, 0, 0, 0, 0, 0]);
    fuzz_compact_unwind(&[0xff; 128]);
}

#[cfg(target_os = "macos")]
#[test]
fn real_clang_arm64_macho_seals_and_unwinds_via_compact_unwind() {
    let dir = std::env::temp_dir().join(format!(
        "microscope-compact-unwind-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let src = dir.join("compact_test.c");
    let bin = dir.join("compact_test");
    std::fs::write(
        &src,
        r#"
__attribute__((noinline))
long leaf_fn(long a, long b) {
    return a * 3 + b;
}

__attribute__((noinline))
long frame_fn(long a, long b) {
    register long r19 __asm__("x19") = a + 7;
    __asm__ volatile("" : "+r"(r19));
    return leaf_fn(r19, b) + r19;
}

int main(void) {
    return (int)frame_fn(4, 5);
}
"#,
    )
    .expect("write source");

    let status = std::process::Command::new("clang")
        .args(["-O2", "-momit-leaf-frame-pointer"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed");

    let bytes = std::fs::read(&bin).expect("read binary");
    let info = crate::debug_info::load_bytes(&bin, &bytes).expect("load Mach-O");
    let view = crate::image::unwind::UnwindView::new(info.image.tables());
    assert!(
        !view.compact_unwind().is_empty(),
        "Mach-O binary must seal __unwind_info into TableKind::CompactUnwind"
    );

    let frame_sym = info
        .image
        .symbols()
        .find(|sym| sym.name() == "frame_fn")
        .expect("frame_fn symbol");
    let leaf_sym = info
        .image
        .symbols()
        .find(|sym| sym.name() == "leaf_fn")
        .expect("leaf_fn symbol");

    // Unwind leaf_fn (frameless): caller PC comes from LR (with PAC bits stripped).
    let leaf_pc = ImageAddress::new(leaf_sym.address().get() + 4);
    let caller_sp = 0x1_6f00_4000_u64;
    let caller_lr = 0x0000_0001_0000_3f00_u64;
    let leaf_regs = RegisterFile::new([
        (aarch64::SP, caller_sp),
        (aarch64::LR, caller_lr | (0xab_u64 << 48)),
    ]);
    let mut empty_mem = MapMemory(BTreeMap::new());
    let leaf_step = info
        .unwind
        .unwind(leaf_pc, &leaf_regs, &mut empty_mem)
        .expect("unwind frameless leaf_fn");
    assert_eq!(leaf_step.registers.get(aarch64::PC), Some(caller_lr));
    assert_eq!(leaf_step.cfa.get(), caller_sp);

    // Unwind frame_fn at +4 (mid-prologue, before x29 is established): must use static
    // `read_insn` rather than dereferencing unestablished x29!
    let saved_frame_ptr = 0x1_6f00_5000_u64;
    let mid_prologue_regs = RegisterFile::new([
        (aarch64::SP, caller_sp - 32),
        (aarch64::FP, saved_frame_ptr),
        (aarch64::LR, caller_lr),
    ]);
    let mid_step = info
        .unwind
        .unwind(
            ImageAddress::new(frame_sym.address().get() + 4),
            &mid_prologue_regs,
            &mut empty_mem,
        )
        .expect("unwind frame_fn mid-prologue via LazyProved read_insn");
    assert_eq!(mid_step.registers.get(aarch64::FP), Some(saved_frame_ptr));
    assert_eq!(mid_step.registers.get(aarch64::PC), Some(caller_lr));
    assert_eq!(mid_step.cfa.get(), caller_sp);

    // Unwind frame_fn in its body: frame_pointer_rule must report Kept!
    let frame_body = ImageAddress::new(frame_sym.address().get() + 16);
    assert_eq!(
        info.unwind.frame_pointer_rule(frame_body),
        crate::unwind::FramePointerRule::Kept
    );
    let _ = std::fs::remove_dir_all(&dir);
}
