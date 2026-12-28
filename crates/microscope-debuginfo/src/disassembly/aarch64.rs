mod branch_sys;
mod dp_imm;
mod dp_reg;
mod load_store;
mod simd;

use std::sync::Arc;

use super::{
    ControlFlow, InstructionReferenceKind, InstructionToken, InstructionTokenKind, RawDecode,
    RawIndirect,
};
use crate::aarch64::{Insn, PairIndex};
use crate::unwind::{DwarfRegister, RegisterFile};
use microscope_core::ByteOrder;

const A64_LEN: usize = 4;

pub(super) type Decoded = (
    String,
    String,
    ControlFlow,
    Vec<(InstructionReferenceKind, u64)>,
);

pub struct Decoder;

impl Decoder {
    pub const fn new() -> Self {
        Self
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
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
        else {
            return RawDecode::Incomplete;
        };
        let word = u32::from_le_bytes(word_bytes);
        let insn = Insn::decode(word);
        let (mnemonic, operands, flow, references) = decode_a64(address, word, insn);
        let indirect = indirect_target(insn, registers);
        let mut tokens = Vec::with_capacity(4);
        tokens.push(tok(InstructionTokenKind::Mnemonic, mnemonic));
        if !operands.is_empty() {
            tokens.push(tok(InstructionTokenKind::Text, " "));
            tokens.push(tok(InstructionTokenKind::Text, operands));
        }
        RawDecode::Instruction {
            length: A64_LEN,
            tokens,
            flow,
            references,
            indirect,
        }
    }
}

fn indirect_target(insn: Insn, registers: Option<&RegisterFile>) -> Option<RawIndirect> {
    let reg = insn.indirect_target_reg()?;
    let Some(registers) = registers else {
        return Some(RawIndirect::NeedsRegisters);
    };
    let value = if reg == 31 {
        0
    } else {
        let Some(raw) = registers.get(DwarfRegister::new(u16::from(reg))) else {
            return Some(RawIndirect::NeedsRegisters);
        };
        raw
    };
    let value = if insn.is_pac_branch() {
        value & 0x0000_7fff_ffff_ffff
    } else {
        value
    };
    Some(RawIndirect::Value(value))
}

fn tok(kind: InstructionTokenKind, text: impl Into<Arc<str>>) -> InstructionToken {
    InstructionToken {
        kind,
        text: text.into(),
    }
}

pub(super) fn seq(mn: &str, ops: String) -> Decoded {
    (mn.to_owned(), ops, ControlFlow::Sequential, Vec::new())
}

pub(super) fn reg_x(r: u32, sp: bool) -> &'static str {
    const X: [&str; 31] = [
        "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
        "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26",
        "x27", "x28", "x29", "x30",
    ];
    X.get(r as usize)
        .copied()
        .unwrap_or(if sp { "sp" } else { "xzr" })
}

pub(super) fn reg_w(r: u32, sp: bool) -> &'static str {
    const W: [&str; 31] = [
        "w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w10", "w11", "w12", "w13",
        "w14", "w15", "w16", "w17", "w18", "w19", "w20", "w21", "w22", "w23", "w24", "w25", "w26",
        "w27", "w28", "w29", "w30",
    ];
    W.get(r as usize)
        .copied()
        .unwrap_or(if sp { "wsp" } else { "wzr" })
}

pub(super) fn reg(sf: bool, r: u32, sp: bool) -> &'static str {
    if sf { reg_x(r, sp) } else { reg_w(r, sp) }
}

pub(super) fn cond_name(c: u32) -> &'static str {
    const C: [&str; 16] = [
        "eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al",
        "nv",
    ];
    C.get((c & 0xf) as usize).copied().unwrap_or("al")
}

pub(super) fn sign_extend(value: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    (i64::from(value) << shift) >> shift
}

pub(super) const fn branch_target(address: u64, offset: i64) -> u64 {
    address.wrapping_add_signed(offset)
}

pub(super) fn format_pair_addr(base: &str, mode: PairIndex, off: i64) -> String {
    match mode {
        PairIndex::PostIndex => format!("[{base}], #{off}"),
        PairIndex::PreIndex => format!("[{base}, #{off}]!"),
        PairIndex::SignedOffset if off == 0 => format!("[{base}]"),
        PairIndex::SignedOffset => format!("[{base}, #{off}]"),
    }
}

fn decode_a64(address: u64, w: u32, insn: Insn) -> Decoded {
    branch_sys::decode(address, w, insn)
        .or_else(|| dp_imm::decode(w, insn))
        .or_else(|| dp_reg::decode(w))
        .or_else(|| load_store::decode(address, w, insn))
        .or_else(|| simd::decode_simd_or_fp(address, w, insn))
        .unwrap_or_else(|| {
            // Fallback: valid 4-byte A64 word not in the decoded subset
            (
                ".inst".into(),
                format!("{w:#010x}"),
                ControlFlow::Sequential,
                Vec::new(),
            )
        })
}

#[cfg(test)]
mod tests;
