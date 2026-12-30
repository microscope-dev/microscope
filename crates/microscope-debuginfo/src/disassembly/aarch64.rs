use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

use yaxpeax_arch::{Decoder as _, U8Reader};
use yaxpeax_arm::armv8::a64::{InstDecoder, Instruction, Opcode, Operand};

use super::{
    ControlFlow, InstructionReferenceKind, InstructionToken, InstructionTokenKind, RawDecode,
    RawIndirect,
};
use crate::unwind::{DwarfRegister, RegisterFile};
use microscope_core::ByteOrder;

const A64_LEN: usize = 4;

pub struct Decoder {
    decoder: InstDecoder,
    texts: HashSet<Arc<str>>,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            decoder: InstDecoder::default(),
            texts: HashSet::new(),
        }
    }

    fn intern(&mut self, text: &str) -> Arc<str> {
        if let Some(shared) = self.texts.get(text) {
            Arc::clone(shared)
        } else {
            let shared: Arc<str> = text.into();
            self.texts.insert(Arc::clone(&shared));
            shared
        }
    }
}

impl super::InstructionDecoder for Decoder {
    fn max_instruction_length(&self) -> usize {
        A64_LEN
    }

    fn byte_order(&self) -> ByteOrder {
        ByteOrder::Little
    }

    fn decode(
        &mut self,
        address: u64,
        bytes: &[u8],
        registers: Option<&RegisterFile>,
    ) -> RawDecode {
        let Some(word_bytes) = bytes
            .get(..A64_LEN)
            .and_then(|slice| <[u8; A64_LEN]>::try_from(slice).ok())
        else {
            return RawDecode::Incomplete;
        };

        let Ok(inst) = self.decoder.decode(&mut U8Reader::new(&word_bytes)) else {
            let word = u32::from_le_bytes(word_bytes);
            let tokens = vec![
                InstructionToken {
                    kind: InstructionTokenKind::Mnemonic,
                    text: self.intern(".inst"),
                },
                InstructionToken {
                    kind: InstructionTokenKind::Text,
                    text: self.intern(" "),
                },
                InstructionToken {
                    kind: InstructionTokenKind::Number,
                    text: format!("{word:#010x}").into(),
                },
            ];
            return RawDecode::Instruction {
                length: A64_LEN,
                tokens,
                flow: ControlFlow::Sequential,
                references: Vec::new(),
                indirect: None,
            };
        };

        let formatted = format_instruction(address, &inst);
        let tokens = tokenize(&formatted, |text| self.intern(text));
        RawDecode::Instruction {
            length: A64_LEN,
            tokens,
            flow: flow(&inst),
            references: references(address, &inst),
            indirect: indirect_target(&inst, registers),
        }
    }
}

fn tokenize(text: &str, mut intern: impl FnMut(&str) -> Arc<str>) -> Vec<InstructionToken> {
    let mut tokens = Vec::with_capacity(4);
    if let Some((mnemonic, operands)) = text.split_once(' ') {
        tokens.push(InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: intern(mnemonic),
        });
        tokens.push(InstructionToken {
            kind: InstructionTokenKind::Text,
            text: intern(" "),
        });
        tokens.push(InstructionToken {
            kind: InstructionTokenKind::Text,
            text: operands.into(),
        });
    } else {
        tokens.push(InstructionToken {
            kind: InstructionTokenKind::Mnemonic,
            text: intern(text),
        });
    }
    tokens
}

fn format_instruction(address: u64, inst: &Instruction) -> String {
    match inst.opcode {
        Opcode::HINT => {
            if let [Operand::ControlReg(crm), Operand::Immediate(op2), ..] = inst.operands {
                let hint_num = (crm << 3) | u16::try_from(op2).unwrap_or(0);
                return match hint_num {
                    0x00 => "nop".to_owned(),
                    0x01 => "yield".to_owned(),
                    0x02 => "wfe".to_owned(),
                    0x03 => "wfi".to_owned(),
                    0x04 => "sev".to_owned(),
                    0x05 => "sevl".to_owned(),
                    0x10 => "esb".to_owned(),
                    0x11 => "psb csync".to_owned(),
                    0x12 => "tsb csync".to_owned(),
                    0x14 => "csdb".to_owned(),
                    0x20 => "bti".to_owned(),
                    0x22 => "bti c".to_owned(),
                    0x24 => "bti j".to_owned(),
                    0x26 => "bti jc".to_owned(),
                    _ => format!("hint #{hint_num:#x}"),
                };
            }
        }
        Opcode::CLREX => {
            return match inst.operands[0] {
                Operand::Imm16(15) | Operand::Nothing => "clrex".to_owned(),
                Operand::Imm16(crm) => format!("clrex #{crm:#x}"),
                other => format!("clrex {other}"),
            };
        }
        _ => {}
    }

    if inst
        .operands
        .iter()
        .any(|op| matches!(op, Operand::PCOffset(_)))
    {
        let mut out = inst.opcode.to_string();
        for (index, operand) in inst.operands.iter().enumerate() {
            if *operand == Operand::Nothing {
                break;
            }
            out.push_str(if index == 0 { " " } else { ", " });
            match *operand {
                Operand::PCOffset(offset) => {
                    let target = pc_rel_target(address, inst.opcode, offset);
                    let _ = write!(out, "{target:#x}");
                }
                other => {
                    let _ = write!(out, "{other}");
                }
            }
        }
        return out;
    }

    inst.to_string()
}

const fn pc_rel_target(address: u64, opcode: Opcode, offset: i64) -> u64 {
    let base = match opcode {
        Opcode::ADRP => address & !0xfff,
        _ => address,
    };
    base.wrapping_add_signed(offset)
}

const fn flow(inst: &Instruction) -> ControlFlow {
    match inst.opcode {
        Opcode::B => ControlFlow::Jump,
        Opcode::Bcc(_)
        | Opcode::BCcc(_)
        | Opcode::CBZ
        | Opcode::CBNZ
        | Opcode::TBZ
        | Opcode::TBNZ => ControlFlow::ConditionalJump,
        Opcode::BL => ControlFlow::Call,
        Opcode::BR | Opcode::BRAA | Opcode::BRAAZ | Opcode::BRAB | Opcode::BRABZ => {
            ControlFlow::IndirectJump
        }
        Opcode::BLR | Opcode::BLRAA | Opcode::BLRAAZ | Opcode::BLRAB | Opcode::BLRABZ => {
            ControlFlow::IndirectCall
        }
        Opcode::RET
        | Opcode::RETAA
        | Opcode::RETAB
        | Opcode::RETAASPPC
        | Opcode::RETABSPPC
        | Opcode::RETAASPPCR
        | Opcode::RETABSPPCR
        | Opcode::ERET
        | Opcode::ERETAA
        | Opcode::ERETAB => ControlFlow::Return,
        Opcode::SVC
        | Opcode::HVC
        | Opcode::SMC
        | Opcode::BRK
        | Opcode::HLT
        | Opcode::UDF
        | Opcode::DCPS1
        | Opcode::DCPS2
        | Opcode::DCPS3 => ControlFlow::Interrupt,
        _ => ControlFlow::Sequential,
    }
}

fn references(address: u64, inst: &Instruction) -> Vec<(InstructionReferenceKind, u64)> {
    let kind = match inst.opcode {
        Opcode::B
        | Opcode::BL
        | Opcode::Bcc(_)
        | Opcode::BCcc(_)
        | Opcode::CBZ
        | Opcode::CBNZ
        | Opcode::TBZ
        | Opcode::TBNZ => InstructionReferenceKind::BranchTarget,
        Opcode::ADR | Opcode::ADRP | Opcode::LDR | Opcode::LDRSW | Opcode::PRFM => {
            InstructionReferenceKind::MemoryOperand
        }
        _ => return Vec::new(),
    };

    let mut refs = Vec::new();
    for &operand in &inst.operands {
        if let Operand::PCOffset(offset) = operand {
            refs.push((kind, pc_rel_target(address, inst.opcode, offset)));
        }
    }
    refs
}

fn indirect_target(inst: &Instruction, registers: Option<&RegisterFile>) -> Option<RawIndirect> {
    let (reg, is_pac) = match inst.opcode {
        Opcode::BR | Opcode::BLR | Opcode::RET => match inst.operands[0] {
            Operand::Register(_, reg) => (reg, false),
            _ => return None,
        },
        Opcode::BRAA
        | Opcode::BRAAZ
        | Opcode::BRAB
        | Opcode::BRABZ
        | Opcode::BLRAA
        | Opcode::BLRAAZ
        | Opcode::BLRAB
        | Opcode::BLRABZ => match inst.operands[0] {
            Operand::Register(_, reg) => (reg, true),
            _ => return None,
        },
        Opcode::RETAA
        | Opcode::RETAB
        | Opcode::RETAASPPC
        | Opcode::RETABSPPC
        | Opcode::RETAASPPCR
        | Opcode::RETABSPPCR => (30, true),
        _ => return None,
    };

    let Some(registers) = registers else {
        return Some(RawIndirect::NeedsRegisters);
    };
    let value = if reg == 31 {
        0
    } else {
        let Some(raw) = registers.get(DwarfRegister::new(reg)) else {
            return Some(RawIndirect::NeedsRegisters);
        };
        raw
    };
    let value = if is_pac {
        value & 0x0000_7fff_ffff_ffff
    } else {
        value
    };
    Some(RawIndirect::Value(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disassembly::InstructionDecoder;

    fn disas(word: u32) -> String {
        let mut decoder = Decoder::new();
        match decoder.decode(0x1000, &word.to_le_bytes(), None) {
            RawDecode::Instruction { tokens, .. } => {
                tokens.iter().map(|t| t.text.as_ref()).collect()
            }
            RawDecode::Invalid => "(invalid)".to_owned(),
            RawDecode::Incomplete => "(incomplete)".to_owned(),
        }
    }

    #[test]
    fn decodes_neon_simd_and_scalar_extensions() {
        let cases = [
            (0xd503_245f, "bti c"),
            (0x385f_f4f3, "ldrb w19, [x7], #-0x1"),
            (0x4e01_0e40, "dup v0.16b, w18"),
            (0xad7e_08e1, "ldp q1, q2, [x7, #-0x40]"),
            (0x6e20_8c21, "cmeq v1.16b, v1.16b, v0.16b"),
            (0x4ea2_1c21, "orr v1.16b, v1.16b, v2.16b"),
            (0x6e25_a4a5, "umaxp v5.16b, v5.16b, v5.16b"),
            (0x9e66_00b4, "fmov x20, d5"),
            (0x9240_1c20, "and x0, x1, #0xff"),
            (0xd344_fc20, "lsr x0, x1, #0x4"),
            (0xd37d_f020, "lsl x0, x1, #0x3"),
            (0x1a9f_17e0, "cset w0, eq"),
            (0x9b02_7c20, "mul x0, x1, x2"),
            (0xc8df_fc20, "ldar x0, [x1]"),
            (0xc89f_fc20, "stlr x0, [x1]"),
            (0xc8e0_fc41, "casal x0, x1, [x2]"),
            (0x0000_0000, "udf #0x0"),
            (0xd65f_0bff, "retaa"),
            (0xd65f_0fff, "retab"),
            (0xd71f_0a11, "braa x16, x17"),
            (0xd61f_0a1f, "braaz x16"),
        ];
        for (word, expected) in cases {
            assert_eq!(disas(word), expected, "word={word:#010x}");
        }
    }

    #[test]
    fn decodes_all_instruction_groups_consistently() {
        let cases = [
            // Branches, PC-relative, traps, system hints, barriers, MRS/MSR
            (0x1400_0004, "b 0x1010"),
            (0x9400_0004, "bl 0x1010"),
            (0x5400_0080, "b.eq 0x1010"),
            (0xb400_0080, "cbz x0, 0x1010"),
            (0x3500_0081, "cbnz w1, 0x1010"),
            (0xb608_0082, "tbz x2, #0x21, 0x1010"),
            (0xd420_0020, "brk #0x1"),
            (0xd400_0001, "svc #0x0"),
            (0x1000_0080, "adr x0, 0x1010"),
            (0x9000_0000, "adrp x0, 0x1000"),
            (0xd503_201f, "nop"),
            (0xd503_233f, "paciasp"),
            (0xd503_203f, "yield"),
            (0xd503_3f5f, "clrex"),
            (0xd503_3bbf, "dmb ish"),
            (0xd503_3fdf, "isb"),
            (0xd53b_d040, "mrs x0, tpidr_el0"),
            // Data processing immediate
            (0x9100_43e0, "add x0, sp, #0x10"),
            (0x9100_03fd, "mov x29, sp"),
            (0xf100_401f, "cmp x0, #0x10"),
            (0xd280_0540, "mov x0, #0x2a"),
            (0xf2a0_0020, "movk x0, #0x1, lsl #16"),
            (0x9280_0000, "mov x0, #0xffffffffffffffff"),
            (0x93c1_1020, "ror x0, x1, #0x4"),
            // Data processing register
            (0x8b02_0020, "add x0, x1, x2"),
            (0xcb02_03e0, "neg x0, x2"),
            (0xaa01_03e0, "mov x0, x1"),
            (0xeb02_003f, "cmp x1, x2"),
            (0xfa42_0020, "ccmp x1, x2, #0x0, eq"),
            (0x9a82_0020, "csel x0, x1, x2, eq"),
            (0x9b02_0c20, "madd x0, x1, x2, x3"),
            (0x9ac2_0820, "udiv x0, x1, x2"),
            (0xdac0_1020, "clz x0, x1"),
            // GP loads/stores & atomics
            (0x5800_0080, "ldr x0, 0x1010"),
            (0x9800_0080, "ldrsw x0, 0x1010"),
            (0xa9bf_7bfd, "stp x29, x30, [sp, #-0x10]!"),
            (0xa8c1_7bfd, "ldp x29, x30, [sp], #0x10"),
            (0xa800_0be0, "stnp x0, x2, [sp]"),
            (0xf940_0820, "ldr x0, [x1, #0x10]"),
            (0xf841_0020, "ldur x0, [x1, #0x10]"),
            (0xf862_7820, "ldr x0, [x1, x2, lsl #3]"),
            (0xf8e2_0020, "ldaddal x2, x0, [x1]"),
            // SIMD/FP loads/stores, vector, and scalar FP
            (0x6d01_27e8, "stp d8, d9, [sp, #0x10]"),
            (0x6c40_27e8, "ldnp d8, d9, [sp]"),
            (0xfd40_0820, "ldr d0, [x1, #0x10]"),
            (0x5c00_0080, "ldr d0, 0x1010"),
            (0x4c40_7020, "ld1 {v0.16b}, [x1]"),
            (0x4e22_8420, "add v0.16b, v1.16b, v2.16b"),
            (0x4e22_d420, "fadd v0.4s, v1.4s, v2.4s"),
            (0x4e31_b820, "addv b0, v1.16b"),
            (0x4e20_b820, "abs v0.16b, v1.16b"),
            (0x4f00_e400, "movi v0.16b, #0x0"),
            (0x4f09_5420, "shl v0.16b, v1.16b, #0x1"),
            (0x1e62_2820, "fadd d0, d1, d2"),
            (0x1e61_4020, "fneg d0, d1"),
            (0x1e62_2020, "fcmp d1, d2"),
            (0x1e60_2028, "fcmp d1, #0.0"),
            // Fallback for unallocated/unknown encodings
            (0xffff_ffff, ".inst 0xffffffff"),
        ];
        for (word, expected) in cases {
            assert_eq!(disas(word), expected, "word={word:#010x}");
        }
    }

    #[test]
    fn reports_control_flow_references_and_incomplete_input() {
        let mut decoder = Decoder::new();
        assert!(matches!(
            decoder.decode(0x1000, &[0x1f, 0x20], None),
            RawDecode::Incomplete
        ));

        let cases = [
            (
                0x1400_0004_u32,
                ControlFlow::Jump,
                vec![(InstructionReferenceKind::BranchTarget, 0x1010)],
            ),
            (
                0x9400_0004_u32,
                ControlFlow::Call,
                vec![(InstructionReferenceKind::BranchTarget, 0x1010)],
            ),
            (
                0x5400_0080_u32,
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, 0x1010)],
            ),
            (
                0x1000_0080_u32,
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, 0x1010)],
            ),
            (
                0x9000_0000_u32,
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, 0x1000)],
            ),
            (
                0x5800_0080_u32,
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, 0x1010)],
            ),
            (0xd420_0020_u32, ControlFlow::Interrupt, vec![]),
        ];
        for (word, expected_flow, expected_refs) in cases {
            let RawDecode::Instruction {
                length,
                flow,
                references,
                ..
            } = decoder.decode(0x1004, &word.to_le_bytes(), None)
            else {
                panic!("expected decoded instruction for {word:#010x}");
            };
            assert_eq!(length, 4);
            assert_eq!(flow, expected_flow, "word={word:#010x}");
            let expected_refs: Vec<_> = expected_refs
                .into_iter()
                .map(|(kind, addr)| {
                    if word == 0x9000_0000 {
                        (kind, addr)
                    } else {
                        (kind, addr + 4)
                    }
                })
                .collect();
            assert_eq!(references, expected_refs, "word={word:#010x}");
        }

        let adrp_nonzero = 0xd000_0000_u32.to_le_bytes();
        let RawDecode::Instruction {
            references: adrp_refs,
            ..
        } = decoder.decode(0x1004, &adrp_nonzero, None)
        else {
            panic!("expected ADRP instruction");
        };
        assert_eq!(
            adrp_refs,
            vec![(InstructionReferenceKind::MemoryOperand, 0x3000)]
        );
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
}
