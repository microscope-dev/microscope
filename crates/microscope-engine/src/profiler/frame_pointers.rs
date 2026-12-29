//! Scans executable ELF sections for `call` instructions and checks DWARF unwind
//! info to decide whether a binary preserves frame pointers reliably enough to
//! use `SMALL_STACK_COPY`.

use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic};
use microscope_debuginfo::aarch64::Insn;
use object::{Object, ObjectSection, ReadRef, SectionFlags};

use crate::debug_info::UnwindInfo;
use crate::unwind::FramePointerRule;
use crate::{CodeRole, ImageAddress, ModuleImage};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallSites {
    pub kept: u32,

    pub not_kept: u32,

    pub first_not_kept: Option<u64>,
}

impl CallSites {
    /// Allows up to 0.1% of call sites without frame pointers (such as hand-written
    /// assembly stubs) before falling back to a deep stack copy.
    pub const fn keep_the_chain(self) -> bool {
        self.not_kept as u64 * 1000 <= self.kept as u64 + self.not_kept as u64
    }
}

pub fn call_sites<'data, R: ReadRef<'data>>(
    file: &object::File<'data, R>,
    image: &ModuleImage,
    unwind: &dyn UnwindInfo,
) -> CallSites {
    const SHF_EXECINSTR: u64 = 0x4;
    const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0000;
    const S_ATTR_SOME_INSTRUCTIONS: u32 = 0x0000_0400;
    let mut sites = CallSites::default();
    let arch = file.architecture();
    if !matches!(
        arch,
        object::Architecture::X86_64 | object::Architecture::Aarch64
    ) {
        return sites;
    }
    for section in file.sections() {
        let executable = match section.flags() {
            SectionFlags::Elf { sh_flags } => sh_flags & SHF_EXECINSTR != 0,
            SectionFlags::MachO { flags } => {
                flags & (S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS) != 0
            }
            _ => false,
        };
        if !executable {
            continue;
        }
        let Ok(code) = section.data() else { continue };
        if code.is_empty() {
            continue;
        }

        if arch == object::Architecture::Aarch64 {
            for (index, chunk) in code.as_chunks::<4>().0.iter().enumerate() {
                let pc = section.address().wrapping_add((index * 4) as u64);
                let insn = Insn::decode(u32::from_le_bytes(*chunk));
                let target = match insn {
                    Insn::Bl { offset } => Some(pc.wrapping_add_signed(offset)),
                    Insn::Blr { .. } => None,
                    _ => continue,
                };
                let address = ImageAddress::new(pc);
                if matches!(
                    image.code_role(address),
                    CodeRole::Outermost | CodeRole::StackSwitch
                ) {
                    continue;
                }
                if let Some(target_pc) = target
                    && !returns_plainly(image, target_pc)
                {
                    continue;
                }
                match unwind.frame_pointer_rule(address) {
                    FramePointerRule::Kept | FramePointerRule::Outermost => sites.kept += 1,
                    FramePointerRule::NotKept => {
                        sites.not_kept += 1;
                        sites.first_not_kept.get_or_insert(pc);
                    }
                    FramePointerRule::NoUnwindInfo => {}
                }
            }
            continue;
        }

        let mut decoder = Decoder::with_ip(64, code, section.address(), DecoderOptions::NONE);

        for instruction in &mut decoder {
            if instruction.mnemonic() != Mnemonic::Call {
                continue;
            }

            let address = ImageAddress::new(instruction.ip());
            if matches!(
                image.code_role(address),
                CodeRole::Outermost | CodeRole::StackSwitch
            ) {
                continue;
            }

            if instruction.flow_control() == FlowControl::Call
                && !returns_plainly(image, instruction.near_branch_target())
            {
                continue;
            }

            match unwind.frame_pointer_rule(address) {
                FramePointerRule::Kept | FramePointerRule::Outermost => sites.kept += 1,
                FramePointerRule::NotKept => {
                    sites.not_kept += 1;
                    sites.first_not_kept.get_or_insert_with(|| instruction.ip());
                }
                FramePointerRule::NoUnwindInfo => {}
            }
        }
    }

    sites
}

fn returns_plainly(image: &ModuleImage, target: u64) -> bool {
    matches!(
        image.code_role(ImageAddress::new(target)),
        CodeRole::Ordinary | CodeRole::Library
    )
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use iced_x86::{Code, Decoder, DecoderOptions, Register};

    #[inline(never)]
    const fn leaf(value: u64) -> u64 {
        std::hint::black_box(value).wrapping_add(1)
    }

    #[test]
    fn microscope_keeps_the_frame_pointer_chain() {
        use std::io::{Read, Seek, SeekFrom};

        assert_eq!(leaf(1), 2);
        let address = leaf as fn(u64) -> u64 as usize as u64;
        let mut code = [0; 16];
        let mut memory = std::fs::File::open("/proc/self/mem").expect("open /proc/self/mem");
        memory
            .seek(SeekFrom::Start(address))
            .expect("seek to the code");
        memory.read_exact(&mut code).expect("read the code");

        let mut decoder = Decoder::with_ip(64, &code, address, DecoderOptions::NONE);
        let push = decoder.decode();
        let link = decoder.decode();
        assert!(
            push.code() == Code::Push_r64 && push.op0_register() == Register::RBP,
            "{push}"
        );
        assert!(
            link.code() == Code::Mov_rm64_r64
                && link.op0_register() == Register::RBP
                && link.op1_register() == Register::RSP,
            "{link}"
        );
    }
}
