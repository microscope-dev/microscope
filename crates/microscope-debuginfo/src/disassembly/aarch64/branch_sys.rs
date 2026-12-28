use super::super::{ControlFlow, InstructionReferenceKind};
use super::{Decoded, cond_name, reg, reg_x, seq};
use crate::aarch64::Insn;

pub(super) fn decode(address: u64, w: u32, insn: Insn) -> Option<Decoded> {
    decode_reg_branch_or_trap(insn)
        .or_else(|| decode_pc_rel(address, insn))
        .or_else(|| decode_system(w, insn))
}

fn format_pac_branch(
    base_mn: &str,
    zero_mn: &str,
    rn: u8,
    rm: Option<u8>,
    flow: ControlFlow,
) -> Decoded {
    let (mn, ops) = rm.map_or_else(
        || (zero_mn, reg_x(u32::from(rn), false).into()),
        |m| {
            (
                base_mn,
                format!(
                    "{}, {}",
                    reg_x(u32::from(rn), false),
                    reg_x(u32::from(m), true)
                ),
            )
        },
    );
    (mn.into(), ops, flow, Vec::new())
}

fn decode_reg_branch_or_trap(insn: Insn) -> Option<Decoded> {
    let decoded = match insn {
        Insn::Ret { rn } => {
            let ops = if rn == 30 {
                String::new()
            } else {
                reg_x(u32::from(rn), false).into()
            };
            ("ret".into(), ops, ControlFlow::Return, Vec::new())
        }
        Insn::Retaa => (
            "retaa".into(),
            String::new(),
            ControlFlow::Return,
            Vec::new(),
        ),
        Insn::Retab => (
            "retab".into(),
            String::new(),
            ControlFlow::Return,
            Vec::new(),
        ),
        Insn::Br { rn } => (
            "br".into(),
            reg_x(u32::from(rn), false).into(),
            ControlFlow::IndirectJump,
            Vec::new(),
        ),
        Insn::Blr { rn } => (
            "blr".into(),
            reg_x(u32::from(rn), false).into(),
            ControlFlow::IndirectCall,
            Vec::new(),
        ),
        Insn::Braa { rn, rm } => {
            format_pac_branch("braa", "braaz", rn, rm, ControlFlow::IndirectJump)
        }
        Insn::Brab { rn, rm } => {
            format_pac_branch("brab", "brabz", rn, rm, ControlFlow::IndirectJump)
        }
        Insn::Blraa { rn, rm } => {
            format_pac_branch("blraa", "blraaz", rn, rm, ControlFlow::IndirectCall)
        }
        Insn::Blrab { rn, rm } => {
            format_pac_branch("blrab", "blrabz", rn, rm, ControlFlow::IndirectCall)
        }
        Insn::Brk { imm } => (
            "brk".into(),
            format!("#{imm:#x}"),
            ControlFlow::Interrupt,
            Vec::new(),
        ),
        Insn::Svc { imm } => (
            "svc".into(),
            format!("#{imm:#x}"),
            ControlFlow::Interrupt,
            Vec::new(),
        ),
        _ => return None,
    };
    Some(decoded)
}

fn decode_pc_rel(address: u64, insn: Insn) -> Option<Decoded> {
    let target = insn.branch_target(address);
    let decoded = match insn {
        Insn::B { .. } => {
            let target = target?;
            (
                "b".into(),
                format!("{target:#x}"),
                ControlFlow::Jump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Bl { .. } => {
            let target = target?;
            (
                "bl".into(),
                format!("{target:#x}"),
                ControlFlow::Call,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::BCond { cond, .. } => {
            let target = target?;
            (
                format!("b.{}", cond_name(u32::from(cond))),
                format!("{target:#x}"),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Cbz { sf, rt, .. } => {
            let target = target?;
            (
                "cbz".into(),
                format!("{}, {target:#x}", reg(sf, u32::from(rt), false)),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Cbnz { sf, rt, .. } => {
            let target = target?;
            (
                "cbnz".into(),
                format!("{}, {target:#x}", reg(sf, u32::from(rt), false)),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Tbz { rt, bit, .. } => {
            let target = target?;
            (
                "tbz".into(),
                format!(
                    "{}, #{bit}, {target:#x}",
                    reg(bit >= 32, u32::from(rt), false)
                ),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Tbnz { rt, bit, .. } => {
            let target = target?;
            (
                "tbnz".into(),
                format!(
                    "{}, #{bit}, {target:#x}",
                    reg(bit >= 32, u32::from(rt), false)
                ),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            )
        }
        Insn::Adr { rd, offset } => {
            let target = address.wrapping_add_signed(offset);
            (
                "adr".into(),
                format!("{}, {target:#x}", reg_x(u32::from(rd), false)),
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, target)],
            )
        }
        Insn::Adrp { rd, offset } => {
            let target = (address & !0xfff).wrapping_add_signed(offset);
            (
                "adrp".into(),
                format!("{}, {target:#x}", reg_x(u32::from(rd), false)),
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, target)],
            )
        }
        _ => return None,
    };
    Some(decoded)
}

fn decode_system(w: u32, insn: Insn) -> Option<Decoded> {
    match insn {
        Insn::Nop => return Some(seq("nop", String::new())),
        Insn::Paciasp => return Some(seq("paciasp", String::new())),
        Insn::Pacibsp => return Some(seq("pacibsp", String::new())),
        Insn::Autiasp => return Some(seq("autiasp", String::new())),
        Insn::Autibsp => return Some(seq("autibsp", String::new())),
        Insn::Bti => {
            let target = match (w >> 5) & 0x7f {
                0x20 => String::new(),
                0x22 => "c".into(),
                0x24 => "j".into(),
                _ => "jc".into(),
            };
            return Some(seq("bti", target));
        }
        Insn::ClearExclusive => {
            let crm = (w >> 8) & 0xf;
            let ops = if crm == 0xf {
                String::new()
            } else {
                format!("#{crm:#x}")
            };
            return Some(seq("clrex", ops));
        }
        _ => {}
    }

    // Permanently undefined (UDF)
    if (w & 0xffff_0000) == 0 {
        return Some((
            "udf".into(),
            format!("#{:#x}", w & 0xffff),
            ControlFlow::Interrupt,
            Vec::new(),
        ));
    }

    // Remaining system hints: YIELD / WFE / WFI / SEV / SEVL / HINT
    if (w & 0xffff_f01f) == 0xd503_201f {
        let crm_op2 = (w >> 5) & 0x7f;
        let (mn, ops) = match crm_op2 {
            0x01 => ("yield", String::new()),
            0x02 => ("wfe", String::new()),
            0x03 => ("wfi", String::new()),
            0x04 => ("sev", String::new()),
            0x05 => ("sevl", String::new()),
            _ => ("hint", format!("#{crm_op2:#x}")),
        };
        return Some(seq(mn, ops));
    }

    // Barriers: DSB / DMB / ISB (CLREX is decoded via Insn::ClearExclusive above)
    if (w & 0xffff_f01f) == 0xd503_301f {
        let crm = (w >> 8) & 0xf;
        let op2 = (w >> 5) & 0x7;
        return match op2 {
            4 => Some(seq("dsb", barrier_option(crm))),
            5 => Some(seq("dmb", barrier_option(crm))),
            6 => Some(seq(
                "isb",
                if crm == 0xf {
                    String::new()
                } else {
                    format!("#{crm:#x}")
                },
            )),
            _ => None,
        };
    }

    // MRS / MSR (system register)
    if (w & 0xffd0_0000) == 0xd510_0000 {
        let rd = w & 0x1f;
        let is_mrs = ((w >> 21) & 1) != 0;
        let op0 = 2 + ((w >> 19) & 1);
        let op1 = (w >> 16) & 0x7;
        let crn = (w >> 12) & 0xf;
        let crm = (w >> 8) & 0xf;
        let op2 = (w >> 5) & 0x7;
        let sr = sysreg_name(op0, op1, crn, crm, op2);
        return Some(if is_mrs {
            seq("mrs", format!("{}, {sr}", reg_x(rd, false)))
        } else {
            seq("msr", format!("{sr}, {}", reg_x(rd, false)))
        });
    }

    None
}

fn barrier_option(crm: u32) -> String {
    match crm {
        0xf => "sy".into(),
        0xe => "st".into(),
        0xd => "ld".into(),
        0xb => "ish".into(),
        0xa => "ishst".into(),
        0x9 => "ishld".into(),
        0x7 => "nsh".into(),
        0x6 => "nshst".into(),
        0x5 => "nshld".into(),
        0x3 => "osh".into(),
        0x2 => "oshst".into(),
        0x1 => "oshld".into(),
        _ => format!("#{crm:#x}"),
    }
}

fn sysreg_name(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> String {
    match (op0, op1, crn, crm, op2) {
        (3, 3, 13, 0, 2) => "tpidr_el0".into(),
        (3, 3, 13, 0, 3) => "tpidrro_el0".into(),
        (3, 3, 4, 2, 0) => "nzcv".into(),
        (3, 3, 4, 4, 0) => "fpcr".into(),
        (3, 3, 4, 4, 1) => "fpsr".into(),
        (3, 3, 14, 0, 0) => "cntfrq_el0".into(),
        (3, 3, 14, 0, 2) => "cntvct_el0".into(),
        (3, 3, 0, 0, 7) => "dczid_el0".into(),
        (3, 3, 0, 0, 1) => "ctr_el0".into(),
        _ => format!("s{op0}_{op1}_c{crn}_c{crm}_{op2}"),
    }
}
