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
