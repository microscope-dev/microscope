use super::*;
use crate::disassembly::InstructionDecoder;

fn disas(word: u32) -> String {
    let (mn, ops, _, _) = decode_a64(0x1000, word, Insn::decode(word));
    if ops.is_empty() {
        mn
    } else {
        format!("{mn} {ops}")
    }
}

#[test]
fn decodes_neon_simd_and_scalar_extensions() {
    assert_eq!(disas(0xd503_245f), "bti c");
    assert_eq!(disas(0x385f_f4f3), "ldrb w19, [x7], #-1");
    assert_eq!(disas(0x4e01_0e40), "dup v0.16b, w18");
    assert_eq!(disas(0xad7e_08e1), "ldp q1, q2, [x7, #-64]");
    assert_eq!(disas(0x6e20_8c21), "cmeq v1.16b, v1.16b, v0.16b");
    assert_eq!(disas(0x4ea2_1c21), "orr v1.16b, v1.16b, v2.16b");
    assert_eq!(disas(0x6e25_a4a5), "umaxp v5.16b, v5.16b, v5.16b");
    assert_eq!(disas(0x9e66_00b4), "fmov x20, d5");
    assert_eq!(disas(0x9240_1c20), "and x0, x1, #0xff");
    assert_eq!(disas(0xd344_fc20), "lsr x0, x1, #4");
    assert_eq!(disas(0xd37d_f020), "lsl x0, x1, #3");
    assert_eq!(disas(0x1a9f_17e0), "cset w0, eq");
    assert_eq!(disas(0x9b02_7c20), "mul x0, x1, x2");
    assert_eq!(disas(0xc8df_fc20), "ldar x0, [x1]");
    assert_eq!(disas(0xc89f_fc20), "stlr x0, [x1]");
    assert_eq!(disas(0xc8e0_fc41), "casal x0, x1, [x2]");
    assert_eq!(disas(0x0000_0000), "udf #0x0");
    assert_eq!(disas(0xd65f_0bff), "retaa");
    assert_eq!(disas(0xd65f_0fff), "retab");
    assert_eq!(disas(0xd71f_0a11), "braa x16, x17");
    assert_eq!(disas(0xd61f_0a1f), "braaz x16");
}

#[test]
fn decodes_all_instruction_groups_consistently() {
    // Branches, PC-relative, traps, system hints, barriers, MRS/MSR
    assert_eq!(disas(0x1400_0004), "b 0x1010");
    assert_eq!(disas(0x9400_0004), "bl 0x1010");
    assert_eq!(disas(0x5400_0080), "b.eq 0x1010");
    assert_eq!(disas(0xb400_0080), "cbz x0, 0x1010");
    assert_eq!(disas(0x3500_0081), "cbnz w1, 0x1010");
    assert_eq!(disas(0xb608_0082), "tbz x2, #33, 0x1010");
    assert_eq!(disas(0xd420_0020), "brk #0x1");
    assert_eq!(disas(0xd400_0001), "svc #0x0");
    assert_eq!(disas(0x1000_0080), "adr x0, 0x1010");
    assert_eq!(disas(0x9000_0000), "adrp x0, 0x1000");
    assert_eq!(disas(0xd503_201f), "nop");
    assert_eq!(disas(0xd503_233f), "paciasp");
    assert_eq!(disas(0xd503_203f), "yield");
    assert_eq!(disas(0xd503_3f5f), "clrex");
    assert_eq!(disas(0xd503_3bbf), "dmb ish");
    assert_eq!(disas(0xd503_3fdf), "isb");
    assert_eq!(disas(0xd53b_d040), "mrs x0, tpidr_el0");

    // Data processing immediate
    assert_eq!(disas(0x9100_43e0), "add x0, sp, #0x10");
    assert_eq!(disas(0x9100_03fd), "mov x29, sp");
    assert_eq!(disas(0xf100_401f), "cmp x0, #0x10");
    assert_eq!(disas(0xd280_0540), "movz x0, #0x2a");
    assert_eq!(disas(0xf2a0_0020), "movk x0, #0x1, lsl #16");
    assert_eq!(disas(0x9280_0000), "movn x0, #0x0");
    assert_eq!(disas(0x93c1_1020), "ror x0, x1, #4");

    // Data processing register
    assert_eq!(disas(0x8b02_0020), "add x0, x1, x2");
    assert_eq!(disas(0xcb02_03e0), "neg x0, x2");
    assert_eq!(disas(0xaa01_03e0), "mov x0, x1");
    assert_eq!(disas(0xeb02_003f), "cmp x1, x2");
    assert_eq!(disas(0xfa42_0020), "ccmp x1, x2, #0x0, eq");
    assert_eq!(disas(0x9a82_0020), "csel x0, x1, x2, eq");
    assert_eq!(disas(0x9b02_0c20), "madd x0, x1, x2, x3");
    assert_eq!(disas(0x9ac2_0820), "udiv x0, x1, x2");
    assert_eq!(disas(0xdac0_1020), "clz x0, x1");

    // GP loads/stores & atomics
    assert_eq!(disas(0x5800_0080), "ldr x0, 0x1010");
    assert_eq!(disas(0x9800_0080), "ldrsw x0, 0x1010");
    assert_eq!(disas(0xa9bf_7bfd), "stp x29, x30, [sp, #-16]!");
    assert_eq!(disas(0xa8c1_7bfd), "ldp x29, x30, [sp], #16");
    assert_eq!(disas(0xa800_0be0), "stnp x0, x2, [sp]");
    assert_eq!(disas(0xf940_0820), "ldr x0, [x1, #0x10]");
    assert_eq!(disas(0xf841_0020), "ldur x0, [x1, #16]");
    assert_eq!(disas(0xf862_7820), "ldr x0, [x1, x2, lsl #3]");
    assert_eq!(disas(0xf8e2_0020), "ldaddal x2, x0, [x1]");

    // SIMD/FP loads/stores, vector, and scalar FP
    assert_eq!(disas(0x6d01_27e8), "stp d8, d9, [sp, #16]");
    assert_eq!(disas(0x6c40_27e8), "ldnp d8, d9, [sp]");
    assert_eq!(disas(0xfd40_0820), "ldr d0, [x1, #0x10]");
    assert_eq!(disas(0x5c00_0080), "ldr d0, 0x1010");
    assert_eq!(disas(0x4c40_7020), "ld1 {v0.16b}, [x1]");
    assert_eq!(disas(0x4e22_8420), "add v0.16b, v1.16b, v2.16b");
    assert_eq!(disas(0x4e22_d420), "fadd v0.4s, v1.4s, v2.4s");
    assert_eq!(disas(0x4e31_b820), "addv b0, v1.16b");
    assert_eq!(disas(0x4e20_b820), "abs v0.16b, v1.16b");
    assert_eq!(disas(0x4f00_e400), "movi v0.16b, #0x0");
    assert_eq!(disas(0x4f09_5420), "shl v0.16b, v1.16b, #1");
    assert_eq!(disas(0x1e62_2820), "fadd d0, d1, d2");
    assert_eq!(disas(0x1e61_4020), "fneg d0, d1");
    assert_eq!(disas(0x1e62_2020), "fcmp d1, d2");
    assert_eq!(disas(0x1e60_2028), "fcmp d1, #0.0");

    // Fallback for unallocated/unknown encodings
    assert_eq!(disas(0xffff_ffff), ".inst 0xffffffff");
}

#[test]
fn populates_indirect_targets_for_register_branches_and_returns() {
    let mut decoder = Decoder::new();
    let mut regs = RegisterFile::new([
        (DwarfRegister::new(16), 0x1_0000_4000),
        (DwarfRegister::new(17), 0x1_0000_5000),
        (DwarfRegister::new(30), 0x0080_0001_0000_6000),
    ]);

    // BR X16
    let br = 0xd61f_0200_u32.to_le_bytes();
    assert!(matches!(
        decoder.decode(0x1000, &br, None),
        RawDecode::Instruction {
            flow: ControlFlow::IndirectJump,
            indirect: Some(RawIndirect::NeedsRegisters),
            ..
        }
    ));
    assert!(matches!(
        decoder.decode(0x1000, &br, Some(&regs)),
        RawDecode::Instruction {
            flow: ControlFlow::IndirectJump,
            indirect: Some(RawIndirect::Value(0x1_0000_4000)),
            ..
        }
    ));

    // BLR X17
    let blr = 0xd63f_0220_u32.to_le_bytes();
    assert!(matches!(
        decoder.decode(0x1000, &blr, Some(&regs)),
        RawDecode::Instruction {
            flow: ControlFlow::IndirectCall,
            indirect: Some(RawIndirect::Value(0x1_0000_5000)),
            ..
        }
    ));

    // RET (X30) and RETAA (PAC stripped)
    let ret = 0xd65f_03c0_u32.to_le_bytes();
    assert!(matches!(
        decoder.decode(0x1000, &ret, Some(&regs)),
        RawDecode::Instruction {
            flow: ControlFlow::Return,
            indirect: Some(RawIndirect::Value(0x0080_0001_0000_6000)),
            ..
        }
    ));
    let retaa = 0xd65f_0bff_u32.to_le_bytes();
    assert!(matches!(
        decoder.decode(0x1000, &retaa, Some(&regs)),
        RawDecode::Instruction {
            flow: ControlFlow::Return,
            indirect: Some(RawIndirect::Value(0x1_0000_6000)),
            ..
        }
    ));

    // Missing register -> NeedsRegisters
    regs.remove(DwarfRegister::new(16));
    assert!(matches!(
        decoder.decode(0x1000, &br, Some(&regs)),
        RawDecode::Instruction {
            indirect: Some(RawIndirect::NeedsRegisters),
            ..
        }
    ));
}
