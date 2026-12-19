//! Container- and architecture-dispatched thread-local storage (`ThreadLocal`)
//! symbol and accessor decoding across ELF (`x86_64` Variant II and `AArch64`
//! Variant I) and Mach-O (`AArch64` TLV).

use std::collections::BTreeMap;
use std::sync::Arc;

use object::read::elf::ProgramHeader as _;
use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, ObjectSymbolTable, SectionKind,
    SymbolSection, elf,
};

use crate::ThreadLocal;
use microscope_core::ImageAddress;

/// Maps defined TLS symbol names to their [`ThreadLocal`] runtime location.
///
/// - Mach-O `64-bit`: delegates to `__DATA,__thread_vars` TLV descriptor parsing.
/// - ELF `x86-64` (Variant II): prefers `R_X86_64_TPOFF64` GOT slots; otherwise
///   uses negative static TP offsets (`offset - aligned_tls_block`) for main
///   executables or dynamic module offsets for shared libraries.
/// - ELF `AArch64` (Variant I): prefers `R_AARCH64_TLS_TPREL64` GOT slots;
///   otherwise uses positive static TP offsets (`max(16, p_align) + offset`)
///   for main executables or dynamic module offsets for shared libraries.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "resolves ELF x86-64/AArch64 static, GOT, and dynamic TLS entries alongside Mach-O TLVs"
)]
pub fn load_thread_locals<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> BTreeMap<Arc<str>, Result<ThreadLocal, Arc<str>>> {
    if matches!(object, object::File::MachO64(_)) {
        return crate::debug_info::macho::load_thread_locals(object);
    }

    let object::File::Elf64(elf) = object else {
        return BTreeMap::new();
    };

    let arch = object.architecture();
    let tprel_reloc = match arch {
        object::Architecture::X86_64 => elf::R_X86_64_TPOFF64,
        object::Architecture::Aarch64 => elf::R_AARCH64_TLS_TPREL,
        _ => return BTreeMap::new(),
    };

    let endian = elf.endian();
    let mut offsets = BTreeMap::<Arc<str>, Option<u64>>::new();

    for symbol in object.symbols().chain(object.dynamic_symbols()) {
        if symbol.kind() != object::SymbolKind::Tls
            || !matches!(symbol.section(), SymbolSection::Section(_))
        {
            continue;
        }

        let Ok(name) = symbol.name() else {
            continue;
        };

        let address = symbol.address();
        offsets
            .entry(name.into())
            .and_modify(|offset| {
                if *offset != Some(address) {
                    *offset = None;
                }
            })
            .or_insert(Some(address));
    }

    if offsets.is_empty() {
        return BTreeMap::new();
    }

    let mut slots = BTreeMap::new();

    for (address, relocation) in object.dynamic_relocations().into_iter().flatten() {
        if relocation.flags()
            != (object::RelocationFlags::Elf {
                r_type: tprel_reloc,
            })
        {
            continue;
        }

        let base = match relocation.target() {
            object::RelocationTarget::Absolute => Some(0),
            object::RelocationTarget::Symbol(index) => object
                .dynamic_symbol_table()
                .and_then(|table| table.symbol_by_index(index).ok())
                .filter(|symbol| matches!(symbol.section(), SymbolSection::Section(_)))
                .map(|symbol| symbol.address()),
            _ => None,
        };

        if let Some(offset) = base.and_then(|base| base.checked_add_signed(relocation.addend())) {
            slots.insert(offset, ImageAddress::new(address));
        }
    }

    let tls = elf
        .elf_program_headers()
        .iter()
        .find(|header| header.p_type(endian) == elf::PT_TLS)
        .map(|header| {
            (
                header.p_vaddr(endian),
                header.p_memsz(endian),
                header.p_align(endian).max(1),
            )
        });
    let executable = super::elf::is_executable(elf);
    let fixed = |offset: u64| -> Result<ThreadLocal, Arc<str>> {
        if !executable {
            return Ok(ThreadLocal::Dynamic(offset));
        }

        let (start, size, align) = tls.ok_or("the image has no thread-local storage")?;
        if start % align != 0 {
            return Err("the image's thread-local storage is misaligned".into());
        }

        match arch {
            object::Architecture::X86_64 => {
                // Variant II: static TLS block sits immediately below TP (`FS:0`).
                let block = size
                    .checked_next_multiple_of(align)
                    .and_then(|block| i64::try_from(block).ok())
                    .ok_or("the image's thread-local storage is too large")?;
                let offset = i64::try_from(offset).map_err(|_| "its offset is too large")?;
                Ok(ThreadLocal::Offset(offset - block))
            }
            object::Architecture::Aarch64 => {
                // Variant I: static TLS block sits above `TPIDR_EL0` after the
                // 2-pointer (16-byte) TCB padded up to `max(16, p_align)`.
                let tcb = 16_u64.max(align);
                let total = tcb
                    .checked_add(offset)
                    .and_then(|v| i64::try_from(v).ok())
                    .ok_or("its offset is too large")?;
                Ok(ThreadLocal::Offset(total))
            }
            _ => Err("unsupported ELF TLS architecture".into()),
        }
    };

    offsets
        .into_iter()
        .map(|(name, offset)| {
            let place = offset.map_or_else(
                || Err("several thread-local variables have its name".into()),
                |offset| {
                    slots
                        .get(&offset)
                        .map_or_else(|| fixed(offset), |slot| Ok(ThreadLocal::Slot(*slot)))
                },
            );

            (name, place)
        })
        .collect()
}

/// Decodes a compiler-emitted TLS accessor function into the [`ThreadLocal`]
/// descriptor it reads, dispatching cleanly on `(object.format(), object.architecture())`.
pub fn accessor_thread_local<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    address: u64,
) -> Result<ThreadLocal, Arc<str>> {
    match (object.format(), object.architecture()) {
        (BinaryFormat::MachO, object::Architecture::Aarch64) => {
            macho_aarch64_tlv_accessor(object, address)
        }
        (BinaryFormat::Elf, object::Architecture::Aarch64) => {
            let relocations: BTreeMap<u64, object::Relocation> =
                object.dynamic_relocations().into_iter().flatten().collect();
            elf_aarch64_tls_accessor(object, &relocations, address)
        }
        (BinaryFormat::Elf, object::Architecture::X86_64) => {
            let relocations: BTreeMap<u64, object::Relocation> =
                object.dynamic_relocations().into_iter().flatten().collect();
            match elf_x86_64_tls_access(object, &relocations, address)? {
                TlsAccess::Found(place) => Ok(place),
                TlsAccess::Jump(target) => {
                    match elf_x86_64_tls_access(object, &relocations, target)? {
                        TlsAccess::Found(place) => Ok(place),
                        TlsAccess::Jump(_) => Err("the accessor jumps more than once".into()),
                    }
                }
            }
        }
        (fmt, arch) => Err(format!(
            "unsupported TLS accessor container/architecture ({fmt:?}/{arch:?})"
        )
        .into()),
    }
}

fn text_window<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    address: u64,
) -> Result<&'data [u8], Arc<str>> {
    object
        .sections()
        .find_map(|section| {
            let start = section.address();
            let end = start.checked_add(section.size())?;
            if section.kind() != SectionKind::Text || !(start..end).contains(&address) {
                return None;
            }
            let len = (end - address).min(64);
            section.data_range(address, len).ok()?
        })
        .ok_or_else(|| "the accessor's code is not in the image".into())
}

/// Decodes an `AArch64` Mach-O TLV accessor (`v8::Isolate::GetCurrent()`):
/// ```text
/// adrp x0, page
/// add  x0, x0, #lo12     ; Mach-O TLV descriptor address
/// ldr  x8, [x0]          ; load tlv_get_addr thunk
/// blr  x8                ; call thunk -> x0 = &thread_local_var
/// ldr  x0, [x0]          ; load value
/// ```
fn macho_aarch64_tlv_accessor<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    address: u64,
) -> Result<ThreadLocal, Arc<str>> {
    use crate::aarch64::Insn;

    let bytes = text_window(object, address)?;
    let (words, _) = bytes.as_chunks::<4>();
    let mut adrp_pages = [None::<u64>; 32];
    let mut x0_desc: Option<u64> = None;
    let mut loaded_thunk_reg: Option<u8> = None;
    let mut saw_blr = false;

    for (idx, &raw) in words.iter().enumerate() {
        let pc = address.wrapping_add((idx as u64).wrapping_mul(4));
        let word = u32::from_le_bytes(raw);

        if (word & 0x9f00_0000) == 0x9000_0000 {
            let rd = usize::try_from(word & 0x1f).unwrap_or(31);
            let page = decode_adrp_page(pc, word);
            if let Some(slot) = adrp_pages.get_mut(rd) {
                *slot = Some(page);
            }
            continue;
        }

        if (word & 0xffc0_0000) == 0x9100_0000 {
            let rd = (word & 0x1f) as u8;
            let rn = usize::try_from((word >> 5) & 0x1f).unwrap_or(31);
            let imm12 = u64::from((word >> 10) & 0xfff);
            if rd == 0
                && let Some(Some(page)) = adrp_pages.get(rn)
            {
                x0_desc = Some(page.wrapping_add(imm12));
            }
            continue;
        }

        if (word & 0xffc0_0000) == 0xf940_0000 {
            let rt = (word & 0x1f) as u8;
            let rn = (word >> 5) & 0x1f;
            let imm = u64::from((word >> 10) & 0xfff) * 8;
            if !saw_blr && x0_desc.is_some() && rn == 0 && imm == 0 {
                loaded_thunk_reg = Some(rt);
            } else if saw_blr
                && rt == 0
                && rn == 0
                && imm == 0
                && let Some(desc) = x0_desc
            {
                return Ok(ThreadLocal::MachOTlv(ImageAddress::new(desc)));
            }
            continue;
        }

        if (word & 0xffff_fc1f) == 0xd63f_0000 {
            let rn = ((word >> 5) & 0x1f) as u8;
            if loaded_thunk_reg == Some(rn) {
                saw_blr = true;
            }
            continue;
        }

        if matches!(Insn::decode(word), Insn::Ret { .. }) {
            break;
        }
    }

    Err("the AArch64 TLS accessor's instructions are not a recognized Mach-O TLV call".into())
}

/// Decodes an `AArch64` ELF TLS accessor (Local-Exec `mrs tpidr_el0` + `add`/`ldr`,
/// Initial-Exec `adrp+ldr` `R_AARCH64_TLS_TPREL64`, or TLSDESC `R_AARCH64_TLSDESC`).
fn elf_aarch64_tls_accessor<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    address: u64,
) -> Result<ThreadLocal, Arc<str>> {
    use crate::aarch64::Insn;

    let bytes = text_window(object, address)?;
    let (words, _) = bytes.as_chunks::<4>();
    let r_type = |slot: u64| match relocations.get(&slot).map(object::Relocation::flags) {
        Some(object::RelocationFlags::Elf { r_type }) => Some(r_type),
        _ => None,
    };

    let mut adrp_pages = [None::<u64>; 32];
    let mut tp_reg: Option<u8> = None;
    let mut tp_offset: i64 = 0;

    for (idx, &raw) in words.iter().enumerate() {
        let pc = address.wrapping_add((idx as u64).wrapping_mul(4));
        let word = u32::from_le_bytes(raw);

        // Unconditional `B target` tail-jump at entry (`000101_imm26`).
        if idx == 0 && (word >> 26) == 0b00_0101 {
            let imm26 = u64::from(word & 0x03ff_ffff);
            let signed = ((imm26 << 38).cast_signed()) >> 36;
            let target = pc.wrapping_add_signed(signed);
            if target != address {
                return elf_aarch64_tls_accessor(object, relocations, target);
            }
        }

        // `MRS xt, TPIDR_EL0` (`0xd53b_d040 | xt`).
        if (word & 0xffff_ffe0) == 0xd53b_d040 {
            tp_reg = Some((word & 0x1f) as u8);
            tp_offset = 0;
            continue;
        }

        // `ADRP xd, page`.
        if (word & 0x9f00_0000) == 0x9000_0000 {
            let rd = usize::try_from(word & 0x1f).unwrap_or(31);
            if let Some(slot) = adrp_pages.get_mut(rd) {
                *slot = Some(decode_adrp_page(pc, word));
            }
            continue;
        }

        // `ADD xd, xn, #imm12 {, LSL #12}` (`1_00_100010_sh_imm12_rn_rd`).
        if (word & 0xff80_0000) == 0x9100_0000 {
            let rd = (word & 0x1f) as u8;
            let rn = ((word >> 5) & 0x1f) as u8;
            let sh = (word >> 22) & 1;
            let imm = i64::from((word >> 10) & 0xfff) << (sh * 12);
            if Some(rn) == tp_reg {
                tp_reg = Some(rd);
                tp_offset = tp_offset.saturating_add(imm);
                continue;
            }
            // TLSDESC `add x0, xN, :tlsdesc_lo12:sym` referencing `R_AARCH64_TLSDESC` pair.
            if sh == 0
                && rd == 0
                && let Some(Some(page)) = adrp_pages.get(usize::from(rn))
            {
                let slot = page.wrapping_add(imm.cast_unsigned());
                if let Some(rel) = relocations.get(&slot)
                    && rel.flags()
                        == (object::RelocationFlags::Elf {
                            r_type: elf::R_AARCH64_TLSDESC,
                        })
                {
                    let off = block_offset(object, rel)?;
                    return Ok(ThreadLocal::Dynamic(off));
                }
            }
            continue;
        }

        // `LDR xt, [xn, #uimm]` (64-bit unsigned scaled immediate).
        if (word & 0xffc0_0000) == 0xf940_0000 {
            let rn = ((word >> 5) & 0x1f) as u8;
            let uoff = u64::from((word >> 10) & 0xfff) * 8;
            // Initial-Exec GOT load `[page + uoff]` relocated by `R_AARCH64_TLS_TPREL64`.
            if let Some(Some(page)) = adrp_pages.get(usize::from(rn)) {
                let slot = page.wrapping_add(uoff);
                if r_type(slot) == Some(elf::R_AARCH64_TLS_TPREL) {
                    return Ok(ThreadLocal::Slot(ImageAddress::new(slot)));
                }
                if let Some(rel) = relocations.get(&slot)
                    && rel.flags()
                        == (object::RelocationFlags::Elf {
                            r_type: elf::R_AARCH64_TLSDESC,
                        })
                {
                    let off = block_offset(object, rel)?;
                    return Ok(ThreadLocal::Dynamic(off));
                }
            }
            // Local-Exec load directly from `[tp_reg, #uoff]`.
            if Some(rn) == tp_reg {
                return Ok(ThreadLocal::Offset(
                    tp_offset.saturating_add(i64::try_from(uoff).unwrap_or(0)),
                ));
            }
            continue;
        }

        if matches!(Insn::decode(word), Insn::Ret { .. }) {
            if tp_reg == Some(0) && tp_offset > 0 {
                return Ok(ThreadLocal::Offset(tp_offset));
            }
            break;
        }
    }

    Err(
        "the AArch64 ELF TLS accessor reads no thread-local variable in a recognized ABI form"
            .into(),
    )
}

const fn decode_adrp_page(pc: u64, word: u32) -> u64 {
    let immlo = ((word >> 29) & 0x3) as u64;
    let immhi = ((word >> 5) & 0x7_ffff) as u64;
    let imm21 = (immhi << 2) | immlo;
    let signed = ((imm21 << 43).cast_signed()) >> 43;
    (pc & !0xfff).wrapping_add_signed(signed << 12)
}

enum TlsAccess {
    Found(ThreadLocal),
    Jump(u64),
}

fn elf_x86_64_tls_access<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    address: u64,
) -> Result<TlsAccess, Arc<str>> {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

    let bytes = text_window(object, address)?;
    let r_type = |slot: u64| match relocations.get(&slot).map(object::Relocation::flags) {
        Some(object::RelocationFlags::Elf { r_type }) => Some(r_type),
        _ => None,
    };
    let fs_access = |instruction: &iced_x86::Instruction| {
        instruction.segment_prefix() == Register::FS
            && (0..instruction.op_count())
                .any(|operand| instruction.op_kind(operand) == OpKind::Memory)
    };

    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut instructions = std::iter::from_fn(|| decoder.can_decode().then(|| decoder.decode()))
        .filter(|instruction| {
            instruction.mnemonic() != Mnemonic::Endbr64
                && !super::x86_64::is_push_register(instruction, Register::RBP)
                && !super::x86_64::is_register_move(instruction, Register::RBP, Register::RSP)
        });
    let first = instructions.next().ok_or("the accessor has no code")?;

    if first.mnemonic() == Mnemonic::Jmp && first.op0_kind() == OpKind::NearBranch64 {
        return Ok(TlsAccess::Jump(first.near_branch_target()));
    }

    if first.mnemonic() == Mnemonic::Lea
        && first.op0_register() == Register::RDI
        && first.is_ip_rel_memory_operand()
    {
        let pair = first.ip_rel_memory_address();
        if instructions
            .next()
            .is_none_or(|call| call.mnemonic() != Mnemonic::Call)
        {
            return Err("the accessor's lea is not followed by a call".into());
        }
        if r_type(pair) != Some(elf::R_X86_64_DTPMOD64) {
            return Err("the accessor's lea names no module and offset pair".into());
        }
        let at = usize::try_from(first.ip() - address).unwrap_or(usize::MAX);
        if bytes.get(at) == Some(&0x66) {
            let offset = dynamic_pair_offset(object, relocations, pair + 8)?;
            return Ok(TlsAccess::Found(ThreadLocal::Dynamic(offset)));
        }
        let access = instructions
            .find(|instruction| {
                instruction.op_count() == 2
                    && instruction.op1_kind() == OpKind::Memory
                    && instruction.memory_base() == Register::RAX
                    && instruction.memory_index() == Register::None
            })
            .ok_or("the accessor reads nothing in its module's block")?;
        return Ok(TlsAccess::Found(ThreadLocal::Dynamic(
            access.memory_displacement64(),
        )));
    }

    if first.mnemonic() == Mnemonic::Lea
        && first.op0_register() == Register::RAX
        && first.is_ip_rel_memory_operand()
    {
        return tls_descriptor_access(
            object,
            relocations,
            first.ip_rel_memory_address(),
            &mut instructions,
        );
    }

    if first.mnemonic() == Mnemonic::Mov
        && first.op1_kind() == OpKind::Memory
        && first.is_ip_rel_memory_operand()
    {
        let slot = first.ip_rel_memory_address();
        if r_type(slot) != Some(elf::R_X86_64_TPOFF64) {
            return Err("the accessor's slot is not one the loader fills with an offset".into());
        }
        if !instructions.next().is_some_and(|next| fs_access(&next)) {
            return Err("the accessor reads its slot but not through the thread pointer".into());
        }
        return Ok(TlsAccess::Found(ThreadLocal::Slot(ImageAddress::new(slot))));
    }

    if fs_access(&first)
        && first.memory_base() == Register::None
        && first.memory_index() == Register::None
    {
        return Ok(TlsAccess::Found(ThreadLocal::Offset(
            first.memory_displacement64().cast_signed(),
        )));
    }

    Err("the accessor reads no thread-local variable the TLS ABI's way".into())
}

fn tls_descriptor_access<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    descriptor: u64,
    instructions: &mut impl Iterator<Item = iced_x86::Instruction>,
) -> Result<TlsAccess, Arc<str>> {
    use iced_x86::{Mnemonic, OpKind, Register};

    let through_rax = |instruction: &iced_x86::Instruction| {
        instruction.memory_base() == Register::RAX && instruction.memory_index() == Register::None
    };
    let fs_access = |instruction: &iced_x86::Instruction| {
        instruction.segment_prefix() == Register::FS
            && (0..instruction.op_count())
                .any(|operand| instruction.op_kind(operand) == OpKind::Memory)
    };
    if !instructions.next().is_some_and(|call| {
        call.mnemonic() == Mnemonic::Call
            && call.op0_kind() == OpKind::Memory
            && through_rax(&call)
            && call.memory_displacement64() == 0
    }) {
        return Err("the accessor's lea is not followed by a call through it".into());
    }
    let relocation = relocations
        .get(&descriptor)
        .filter(|rel| {
            rel.flags()
                == (object::RelocationFlags::Elf {
                    r_type: elf::R_X86_64_TLSDESC,
                })
        })
        .ok_or("the accessor's lea names no descriptor")?;
    let named = block_offset(object, relocation)?;
    let access = instructions
        .next()
        .filter(|access| fs_access(access) && through_rax(access))
        .ok_or("the accessor does not read through its descriptor")?;
    named
        .checked_add_signed(access.memory_displacement64().cast_signed())
        .map(|offset| TlsAccess::Found(ThreadLocal::Dynamic(offset)))
        .ok_or_else(|| "the accessor's offset overflows".into())
}

fn dynamic_pair_offset<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    slot: u64,
) -> Result<u64, Arc<str>> {
    if let Some(relocation) = relocations.get(&slot) {
        if relocation.flags()
            != (object::RelocationFlags::Elf {
                r_type: elf::R_X86_64_DTPOFF64,
            })
        {
            return Err("the pair's offset is relocated some other way".into());
        }
        return block_offset(object, relocation);
    }

    object
        .sections()
        .find_map(|section| {
            let word = section.data_range(slot, 8).ok()??;
            Some(u64::from_le_bytes(word.try_into().ok()?))
        })
        .ok_or_else(|| "the pair's offset is not in the image".into())
}

fn block_offset<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocation: &object::Relocation,
) -> Result<u64, Arc<str>> {
    let base = match relocation.target() {
        object::RelocationTarget::Absolute => 0,
        object::RelocationTarget::Symbol(index) => object
            .dynamic_symbol_table()
            .and_then(|table| table.symbol_by_index(index).ok())
            .filter(|symbol| matches!(symbol.section(), SymbolSection::Section(_)))
            .ok_or("the relocation names a variable another module defines")?
            .address(),
        _ => return Err("the relocation names no variable".into()),
    };
    base.checked_add_signed(relocation.addend())
        .ok_or_else(|| "the relocation's offset overflows".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::write::{
        Object as WriteObject, StandardSection, Symbol, SymbolSection as WriteSymSec,
    };
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    #[test]
    fn elf_aarch64_local_exec_accessor_decodes_variant_i_tp_offset() {
        // Build a synthetic ELF64 AArch64 object with a Local-Exec TLS accessor at 0x1000:
        //   mrs x8, tpidr_el0      (0xd53b_d048)
        //   add x8, x8, #0x20      (0x9100_8108)
        //   ldr x0, [x8, #0x8]     (0xf940_0500)
        //   ret                    (0xd65f_03c0)
        // Expected Variant I offset: 0x20 + 0x8 = 0x28.
        let mut writer =
            WriteObject::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        let text = writer.section_id(StandardSection::Text);
        let code: [u32; 4] = [0xd53b_d048, 0x9100_8108, 0xf940_0500, 0xd65f_03c0];
        let mut code_bytes = Vec::with_capacity(16);
        for insn in code {
            code_bytes.extend_from_slice(&insn.to_le_bytes());
        }
        let off = writer.append_section_data(text, &code_bytes, 4);
        writer.add_symbol(Symbol {
            name: b"get_tls".to_vec(),
            value: off,
            size: 16,
            kind: SymbolKind::Text,
            scope: SymbolScope::Dynamic,
            weak: false,
            section: WriteSymSec::Section(text),
            flags: SymbolFlags::None,
        });
        let elf_bytes = writer.write().expect("write synthetic ELF");
        let parsed = object::File::parse(elf_bytes.as_slice()).expect("parse ELF");
        let addr = parsed.section_by_name(".text").expect(".text").address() + off;
        assert_eq!(
            accessor_thread_local(&parsed, addr),
            Ok(ThreadLocal::Offset(0x28))
        );
    }
}
