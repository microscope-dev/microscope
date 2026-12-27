//! Synthesizes a 16 KiB-aligned, ad-hoc signed `arm64` Mach-O `MH_DYLIB`
//! companion library loaded by the in-process Python agent on macOS.
//!
//! Exports `_microscope_python_hook` (`ret`), `_microscope_python_sequence`
//! (`adrp + ldr + ret` reading the 64-bit command sequence), and writable
//! `_microscope_python_control` (`MICPYC02`, 64 KiB payload) with an embedded
//! SHA-256 `LC_CODE_SIGNATURE` (`CS_ADHOC | CS_LINKER_SIGNED`) so `dlopen(3)`
//! loads it directly on Apple Silicon without invoking external signing tools.

use super::hook_abi::{
    CONTROL_CAPACITY, CONTROL_MAGIC, CONTROL_SIZE, CONTROL_SYMBOL, SEQUENCE_SYMBOL, STATE_SIZE,
    STATE_SYMBOL, SYMBOL, TRAP_SYMBOL,
};

const PAGE_SIZE: usize = 0x4000;
const HOOK_ADDR: u64 = 0x1000;
const TRAP_ADDR: u64 = 0x1000;
const SEQ_ADDR: u64 = 0x1010;
const UNWIND_INFO_ADDR: u64 = 0x1040;
const DATA_ADDR: u64 = 0x4000;
const STATE_ADDR: u64 = DATA_ADDR + CONTROL_SIZE as u64;
const DATA_VMSIZE: usize = 0x14000; // 80 KiB (5 x 16 KiB pages) > CONTROL_SIZE + STATE_SIZE (65600)
const LINKEDIT_ADDR: u64 = DATA_ADDR + DATA_VMSIZE as u64; // 0x18000

const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_SUBTYPE_ARM64_ALL: u32 = 0;
const MH_DYLIB: u32 = 6;
const MH_NOUNDEFS: u32 = 0x1;
const MH_DYLDLINK: u32 = 0x4;
const MH_TWOLEVEL: u32 = 0x80;

const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x2;
const LC_DYSYMTAB: u32 = 0xb;
const LC_LOAD_DYLIB: u32 = 0xc;
const LC_ID_DYLIB: u32 = 0xd;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_UUID: u32 = 0x1b;
const LC_BUILD_VERSION: u32 = 0x32;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;

const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0000;
const S_ATTR_SOME_INSTRUCTIONS: u32 = 0x0000_0400;

const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CS_ADHOC: u32 = 0x0000_0002;
const CS_LINKER_SIGNED: u32 = 0x0002_0000;
const CODE_HASH_PAGE_SIZE: usize = 4096;

const _: () = assert!(
    DATA_VMSIZE >= CONTROL_SIZE + STATE_SIZE && DATA_VMSIZE.is_multiple_of(PAGE_SIZE),
    "__DATA segment holds CONTROL_SIZE + STATE_SIZE and is 16 KiB aligned"
);

#[expect(
    clippy::too_many_lines,
    reason = "single self-contained arm64 MH_DYLIB + ad-hoc LC_CODE_SIGNATURE builder"
)]
#[must_use]
pub fn library() -> Vec<u8> {
    // 1. Build __LINKEDIT payloads: exports trie, nlist_64 symtab, strtab.
    let exports_trie = build_exports_trie(&[
        (format!("_{SYMBOL}"), HOOK_ADDR),
        (format!("_{TRAP_SYMBOL}"), TRAP_ADDR),
        (format!("_{SEQUENCE_SYMBOL}"), SEQ_ADDR),
        (format!("_{CONTROL_SYMBOL}"), DATA_ADDR),
        (format!("_{STATE_SYMBOL}"), STATE_ADDR),
    ]);

    let mut strtab = Vec::new();
    strtab.push(0);
    let sym_hook_off = u32::try_from(strtab.len()).unwrap_or(0);
    strtab.extend_from_slice(format!("_{SYMBOL}\0").as_bytes());
    let sym_trap_off = u32::try_from(strtab.len()).unwrap_or(0);
    strtab.extend_from_slice(format!("_{TRAP_SYMBOL}\0").as_bytes());
    let sym_seq_off = u32::try_from(strtab.len()).unwrap_or(0);
    strtab.extend_from_slice(format!("_{SEQUENCE_SYMBOL}\0").as_bytes());
    let sym_ctrl_off = u32::try_from(strtab.len()).unwrap_or(0);
    strtab.extend_from_slice(format!("_{CONTROL_SYMBOL}\0").as_bytes());
    let sym_state_off = u32::try_from(strtab.len()).unwrap_or(0);
    strtab.extend_from_slice(format!("_{STATE_SYMBOL}\0").as_bytes());
    while !strtab.len().is_multiple_of(8) {
        strtab.push(0);
    }

    let mut symtab = Vec::with_capacity(5 * 16);
    push_nlist64(&mut symtab, sym_hook_off, 0x0f, 1, HOOK_ADDR);
    push_nlist64(&mut symtab, sym_trap_off, 0x0f, 1, TRAP_ADDR);
    push_nlist64(&mut symtab, sym_seq_off, 0x0f, 1, SEQ_ADDR);
    // Section 1 = __TEXT,__text; section 2 = __TEXT,__unwind_info; section 3 = __DATA,__data.
    push_nlist64(&mut symtab, sym_ctrl_off, 0x0f, 3, DATA_ADDR);
    push_nlist64(&mut symtab, sym_state_off, 0x0f, 3, STATE_ADDR);

    let linkedit_base = usize::try_from(LINKEDIT_ADDR).unwrap_or(0x18000);
    let exports_off = linkedit_base;
    let symtab_off = align_up(exports_off + exports_trie.len(), 8);
    let strtab_off = align_up(symtab_off + symtab.len(), 8);
    let sig_off = align_up(strtab_off + strtab.len(), 16);

    // Precompute signature size (depends only on sig_off and identifier).
    let ident = "libmicroscope_python_hook";
    let sig_placeholder = build_adhoc_signature(&[], sig_off, ident, PAGE_SIZE as u64);
    let sig_size = sig_placeholder.len();
    let linkedit_filesize = (sig_off - linkedit_base) + sig_size;
    let linkedit_vmsize = align_up(linkedit_filesize, PAGE_SIZE);
    let total_file_len = sig_off + sig_size;

    // 2. Build load commands.
    let mut cmds = Vec::new();
    let mut ncmds = 0_u32;

    // LC_SEGMENT_64 __TEXT + __text and __unwind_info sections
    let unwind_info = build_compact_unwind_info();
    push_segment64(
        &mut cmds,
        b"__TEXT",
        0,
        PAGE_SIZE as u64,
        0,
        PAGE_SIZE as u64,
        5,
        5,
        &[
            SectionSpec {
                sectname: b"__text",
                segname: b"__TEXT",
                addr: HOOK_ADDR,
                size: 0x20,
                offset: u32::try_from(HOOK_ADDR).unwrap_or(0x1000),
                align: 2,
                flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
            },
            SectionSpec {
                sectname: b"__unwind_info",
                segname: b"__TEXT",
                addr: UNWIND_INFO_ADDR,
                size: unwind_info.len() as u64,
                offset: u32::try_from(UNWIND_INFO_ADDR).unwrap_or(0x1040),
                align: 2,
                flags: 0,
            },
        ],
    );
    ncmds += 1;

    // LC_SEGMENT_64 __DATA + __data section
    push_segment64(
        &mut cmds,
        b"__DATA",
        DATA_ADDR,
        DATA_VMSIZE as u64,
        DATA_ADDR,
        DATA_VMSIZE as u64,
        3,
        3,
        &[SectionSpec {
            sectname: b"__data",
            segname: b"__DATA",
            addr: DATA_ADDR,
            size: (CONTROL_SIZE + STATE_SIZE) as u64,
            offset: u32::try_from(DATA_ADDR).unwrap_or(0x4000),
            align: 3,
            flags: 0,
        }],
    );
    ncmds += 1;

    // LC_SEGMENT_64 __LINKEDIT
    push_segment64(
        &mut cmds,
        b"__LINKEDIT",
        LINKEDIT_ADDR,
        linkedit_vmsize as u64,
        LINKEDIT_ADDR,
        linkedit_filesize as u64,
        1,
        1,
        &[],
    );
    ncmds += 1;

    // LC_ID_DYLIB
    push_dylib_cmd(
        &mut cmds,
        LC_ID_DYLIB,
        "@rpath/libmicroscope_python_hook.dylib",
        0x0001_0000,
        0x0001_0000,
    );
    ncmds += 1;

    // LC_LOAD_DYLIB /usr/lib/libSystem.B.dylib
    push_dylib_cmd(
        &mut cmds,
        LC_LOAD_DYLIB,
        "/usr/lib/libSystem.B.dylib",
        0x0541_0000,
        0x0001_0000,
    );
    ncmds += 1;

    // LC_UUID (deterministic non-zero UUID required by modern Apple dyld)
    cmds.extend_from_slice(&LC_UUID.to_le_bytes());
    cmds.extend_from_slice(&24_u32.to_le_bytes());
    cmds.extend_from_slice(b"USCOPEPYHOOK0001");
    ncmds += 1;

    // LC_BUILD_VERSION (macOS 14.0 / SDK 14.4)
    cmds.extend_from_slice(&LC_BUILD_VERSION.to_le_bytes());
    cmds.extend_from_slice(&24_u32.to_le_bytes());
    cmds.extend_from_slice(&1_u32.to_le_bytes()); // PLATFORM_MACOS
    cmds.extend_from_slice(&0x000e_0000_u32.to_le_bytes()); // minos 14.0.0
    cmds.extend_from_slice(&0x000e_0400_u32.to_le_bytes()); // sdk 14.4.0
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // ntools = 0
    ncmds += 1;

    // LC_DYLD_EXPORTS_TRIE
    cmds.extend_from_slice(&LC_DYLD_EXPORTS_TRIE.to_le_bytes());
    cmds.extend_from_slice(&16_u32.to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(exports_off).unwrap_or(0).to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(exports_trie.len()).unwrap_or(0).to_le_bytes());
    ncmds += 1;

    // LC_SYMTAB
    cmds.extend_from_slice(&LC_SYMTAB.to_le_bytes());
    cmds.extend_from_slice(&24_u32.to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(symtab_off).unwrap_or(0).to_le_bytes());
    cmds.extend_from_slice(&5_u32.to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(strtab_off).unwrap_or(0).to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(strtab.len()).unwrap_or(0).to_le_bytes());
    ncmds += 1;

    // LC_DYSYMTAB
    cmds.extend_from_slice(&LC_DYSYMTAB.to_le_bytes());
    cmds.extend_from_slice(&80_u32.to_le_bytes());
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // ilocalsym
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // nlocalsym
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // iextdefsym
    cmds.extend_from_slice(&5_u32.to_le_bytes()); // nextdefsym
    cmds.extend_from_slice(&5_u32.to_le_bytes()); // iundefsym
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // nundefsym
    cmds.extend_from_slice(&[0_u8; 48]); // remaining tables empty
    ncmds += 1;

    // LC_CODE_SIGNATURE
    cmds.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
    cmds.extend_from_slice(&16_u32.to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(sig_off).unwrap_or(0).to_le_bytes());
    cmds.extend_from_slice(&u32::try_from(sig_size).unwrap_or(0).to_le_bytes());
    ncmds += 1;

    // 3. Assemble file buffer.
    let mut image = vec![0_u8; total_file_len];
    let put = |buf: &mut [u8], at: usize, data: &[u8]| {
        if let Some(dst) = buf.get_mut(at..at + data.len()) {
            dst.copy_from_slice(data);
        }
    };

    // mach_header_64 (32 bytes)
    put(&mut image, 0, &MH_MAGIC_64.to_le_bytes());
    put(&mut image, 4, &CPU_TYPE_ARM64.to_le_bytes());
    put(&mut image, 8, &CPU_SUBTYPE_ARM64_ALL.to_le_bytes());
    put(&mut image, 12, &MH_DYLIB.to_le_bytes());
    put(&mut image, 16, &ncmds.to_le_bytes());
    put(
        &mut image,
        20,
        &u32::try_from(cmds.len()).unwrap_or(0).to_le_bytes(),
    );
    put(
        &mut image,
        24,
        &(MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL).to_le_bytes(),
    );
    put(&mut image, 28, &0_u32.to_le_bytes());
    put(&mut image, 32, &cmds);

    // _microscope_python_hook / _microscope_python_trap @ 0x1000: `nop; ret`
    put(&mut image, 0x1000, &0xd503_201f_u32.to_le_bytes());
    put(&mut image, 0x1004, &0xd65f_03c0_u32.to_le_bytes());

    // _microscope_python_sequence @ 0x1010:
    //   adrp x8, +3 pages (0x1000 -> 0x4000): 0xf000_0008
    //   ldr  x0, [x8, #8]:                    0xf940_0500
    //   ret:                                  0xd65f_03c0
    put(&mut image, 0x1010, &0xf000_0008_u32.to_le_bytes());
    put(&mut image, 0x1014, &0xf940_0500_u32.to_le_bytes());
    put(&mut image, 0x1018, &0xd65f_03c0_u32.to_le_bytes());

    // __TEXT,__unwind_info @ 0x1040 (frameless leaf compact unwind for hook & sequence)
    put(
        &mut image,
        usize::try_from(UNWIND_INFO_ADDR).unwrap_or(0x1040),
        &unwind_info,
    );

    // _microscope_python_control @ 0x4000
    let data_off = usize::try_from(DATA_ADDR).unwrap_or(0x4000);
    put(&mut image, data_off, CONTROL_MAGIC);
    put(&mut image, data_off + 20, &CONTROL_CAPACITY.to_le_bytes());

    // __LINKEDIT tables
    put(&mut image, exports_off, &exports_trie);
    put(&mut image, symtab_off, &symtab);
    put(&mut image, strtab_off, &strtab);

    // Compute and write real ad-hoc SHA-256 LC_CODE_SIGNATURE covering [0..sig_off).
    let sig = build_adhoc_signature(
        image.get(..sig_off).unwrap_or_default(),
        sig_off,
        ident,
        PAGE_SIZE as u64,
    );
    debug_assert_eq!(sig.len(), sig_size);
    put(&mut image, sig_off, &sig);

    image
}

/// Builds a minimal Apple `__TEXT,__unwind_info` section (version 1, regular
/// 2nd-level page) describing `_microscope_python_hook` (`0x1000`) and
/// `_microscope_python_sequence` (`0x1010`) as frameless leaf functions
/// (`UNWIND_ARM64_MODE_FRAMELESS`, stack size 0 -> return address in `LR`).
fn build_compact_unwind_info() -> Vec<u8> {
    const UNWIND_SECTION_VERSION: u32 = 1;
    const UNWIND_SECOND_LEVEL_REGULAR: u32 = 2;
    const UNWIND_ARM64_MODE_FRAMELESS: u32 = 0x0200_0000;

    let mut out = Vec::with_capacity(76);
    // Header (28 bytes @ 0..28)
    out.extend_from_slice(&UNWIND_SECTION_VERSION.to_le_bytes());
    out.extend_from_slice(&28_u32.to_le_bytes()); // common_encodings_offset
    out.extend_from_slice(&0_u32.to_le_bytes()); // common_encodings_count
    out.extend_from_slice(&28_u32.to_le_bytes()); // personality_offset
    out.extend_from_slice(&0_u32.to_le_bytes()); // personality_count
    out.extend_from_slice(&28_u32.to_le_bytes()); // index_offset
    out.extend_from_slice(&2_u32.to_le_bytes()); // index_count (1 page + sentinel)

    // First-level index (24 bytes @ 28..52)
    out.extend_from_slice(&u32::try_from(HOOK_ADDR).unwrap_or(0x1000).to_le_bytes());
    out.extend_from_slice(&52_u32.to_le_bytes()); // second_level_page_offset
    out.extend_from_slice(&76_u32.to_le_bytes()); // lsda_offset
    // Sentinel entry covering end of `__text` (`0x1020`)
    out.extend_from_slice(&0x1020_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&76_u32.to_le_bytes());

    // Regular second-level page (24 bytes @ 52..76)
    out.extend_from_slice(&UNWIND_SECOND_LEVEL_REGULAR.to_le_bytes());
    out.extend_from_slice(&8_u16.to_le_bytes()); // entry_page_offset
    out.extend_from_slice(&2_u16.to_le_bytes()); // entry_count
    out.extend_from_slice(&u32::try_from(HOOK_ADDR).unwrap_or(0x1000).to_le_bytes());
    out.extend_from_slice(&UNWIND_ARM64_MODE_FRAMELESS.to_le_bytes());
    out.extend_from_slice(&u32::try_from(SEQ_ADDR).unwrap_or(0x1010).to_le_bytes());
    out.extend_from_slice(&UNWIND_ARM64_MODE_FRAMELESS.to_le_bytes());
    out
}

struct SectionSpec<'a> {
    sectname: &'a [u8],
    segname: &'a [u8],
    addr: u64,
    size: u64,
    offset: u32,
    align: u32,
    flags: u32,
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches Mach-O segment_command_64 fields"
)]
fn push_segment64(
    out: &mut Vec<u8>,
    segname: &[u8],
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    maxprot: u32,
    initprot: u32,
    sections: &[SectionSpec<'_>],
) {
    let cmdsize = 72 + u32::try_from(sections.len()).unwrap_or(0) * 80;
    out.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
    out.extend_from_slice(&cmdsize.to_le_bytes());
    push_fixed16(out, segname);
    out.extend_from_slice(&vmaddr.to_le_bytes());
    out.extend_from_slice(&vmsize.to_le_bytes());
    out.extend_from_slice(&fileoff.to_le_bytes());
    out.extend_from_slice(&filesize.to_le_bytes());
    out.extend_from_slice(&maxprot.to_le_bytes());
    out.extend_from_slice(&initprot.to_le_bytes());
    out.extend_from_slice(&u32::try_from(sections.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // flags
    for sec in sections {
        push_fixed16(out, sec.sectname);
        push_fixed16(out, sec.segname);
        out.extend_from_slice(&sec.addr.to_le_bytes());
        out.extend_from_slice(&sec.size.to_le_bytes());
        out.extend_from_slice(&sec.offset.to_le_bytes());
        out.extend_from_slice(&sec.align.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes()); // reloff
        out.extend_from_slice(&0_u32.to_le_bytes()); // nreloc
        out.extend_from_slice(&sec.flags.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes()); // reserved1
        out.extend_from_slice(&0_u32.to_le_bytes()); // reserved2
        out.extend_from_slice(&0_u32.to_le_bytes()); // reserved3
    }
}

fn push_dylib_cmd(out: &mut Vec<u8>, cmd: u32, name: &str, cur_ver: u32, compat_ver: u32) {
    let raw_len = 24 + name.len() + 1;
    let cmdsize = align_up(raw_len, 8);
    out.extend_from_slice(&cmd.to_le_bytes());
    out.extend_from_slice(&u32::try_from(cmdsize).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&24_u32.to_le_bytes()); // name offset
    out.extend_from_slice(&0_u32.to_le_bytes()); // timestamp
    out.extend_from_slice(&cur_ver.to_le_bytes());
    out.extend_from_slice(&compat_ver.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    for _ in raw_len..cmdsize {
        out.push(0);
    }
}

fn push_nlist64(out: &mut Vec<u8>, strx: u32, n_type: u8, n_sect: u8, n_value: u64) {
    out.extend_from_slice(&strx.to_le_bytes());
    out.push(n_type);
    out.push(n_sect);
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&n_value.to_le_bytes());
}

fn push_fixed16(out: &mut Vec<u8>, name: &[u8]) {
    let mut buf = [0_u8; 16];
    let n = name.len().min(16);
    if let (Some(dst), Some(src)) = (buf.get_mut(..n), name.get(..n)) {
        dst.copy_from_slice(src);
    }
    out.extend_from_slice(&buf);
}

const fn align_up(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

fn push_uleb128(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

/// Builds a minimal flat Mach-O export trie with a root node branching to one
/// leaf node per exported symbol (all symbols have unique prefixes at depth 1).
fn build_exports_trie(exports: &[(String, u64)]) -> Vec<u8> {
    // Encode each leaf node first to know exact byte lengths.
    let mut leaves: Vec<Vec<u8>> = Vec::with_capacity(exports.len());
    for &(_, addr) in exports {
        let mut info = Vec::new();
        push_uleb128(&mut info, 0); // EXPORT_SYMBOL_FLAGS_KIND_REGULAR
        push_uleb128(&mut info, addr);
        let mut leaf = Vec::new();
        push_uleb128(&mut leaf, info.len() as u64);
        leaf.extend_from_slice(&info);
        leaf.push(0); // 0 children
        leaves.push(leaf);
    }

    // Iteratively resolve root size since ULEB128 child offsets depend on root length.
    let mut root_len = 2_usize;
    loop {
        let mut root = Vec::new();
        root.push(0); // terminal size = 0
        root.push(u8::try_from(exports.len()).unwrap_or(0));
        let mut offset = root_len;
        for ((name, _), leaf) in exports.iter().zip(&leaves) {
            root.extend_from_slice(name.as_bytes());
            root.push(0);
            push_uleb128(&mut root, offset as u64);
            offset += leaf.len();
        }
        if root.len() == root_len {
            let mut trie = root;
            for leaf in leaves {
                trie.extend_from_slice(&leaf);
            }
            while !trie.len().is_multiple_of(8) {
                trie.push(0);
            }
            return trie;
        }
        root_len = root.len();
    }
}

/// Builds an embedded Apple `SuperBlob` containing one SHA-256 `CodeDirectory`
/// (`version 0x20400`, `CS_ADHOC | CS_LINKER_SIGNED`) over `code[..code_limit]`.
fn build_adhoc_signature(
    code: &[u8],
    code_limit: usize,
    ident: &str,
    exec_seg_limit: u64,
) -> Vec<u8> {
    const CD_HEADER_SIZE: usize = 88;
    let n_code_slots = code_limit.div_ceil(CODE_HASH_PAGE_SIZE);
    let ident_off = CD_HEADER_SIZE;
    let hash_off = ident_off + ident.len() + 1;
    let cd_len = hash_off + n_code_slots * 32;

    let mut cd = Vec::with_capacity(cd_len);
    cd.extend_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
    cd.extend_from_slice(&u32::try_from(cd_len).unwrap_or(0).to_be_bytes());
    cd.extend_from_slice(&0x0002_0400_u32.to_be_bytes()); // version (includes execSeg)
    cd.extend_from_slice(&(CS_ADHOC | CS_LINKER_SIGNED).to_be_bytes());
    cd.extend_from_slice(&u32::try_from(hash_off).unwrap_or(0).to_be_bytes());
    cd.extend_from_slice(&u32::try_from(ident_off).unwrap_or(0).to_be_bytes());
    cd.extend_from_slice(&0_u32.to_be_bytes()); // nSpecialSlots
    cd.extend_from_slice(&u32::try_from(n_code_slots).unwrap_or(0).to_be_bytes());
    cd.extend_from_slice(&u32::try_from(code_limit).unwrap_or(0).to_be_bytes());
    cd.push(32); // hashSize (SHA-256)
    cd.push(2); // hashType (CS_HASHTYPE_SHA256)
    cd.push(0); // platform
    cd.push(12); // pageSize (log2(4096) = 12)
    cd.extend_from_slice(&0_u32.to_be_bytes()); // spare2
    cd.extend_from_slice(&0_u32.to_be_bytes()); // scatterOffset
    cd.extend_from_slice(&0_u32.to_be_bytes()); // teamOffset
    cd.extend_from_slice(&0_u32.to_be_bytes()); // spare3
    cd.extend_from_slice(&0_u64.to_be_bytes()); // codeLimit64
    cd.extend_from_slice(&0_u64.to_be_bytes()); // execSegBase
    cd.extend_from_slice(&exec_seg_limit.to_be_bytes()); // execSegLimit
    cd.extend_from_slice(&0_u64.to_be_bytes()); // execSegFlags
    debug_assert_eq!(cd.len(), CD_HEADER_SIZE);

    cd.extend_from_slice(ident.as_bytes());
    cd.push(0);
    debug_assert_eq!(cd.len(), hash_off);

    for slot in 0..n_code_slots {
        let start = slot * CODE_HASH_PAGE_SIZE;
        let end = (start + CODE_HASH_PAGE_SIZE).min(code_limit);
        let digest = if code.is_empty() {
            [0_u8; 32]
        } else {
            sha256(code.get(start..end).unwrap_or_default())
        };
        cd.extend_from_slice(&digest);
    }

    // SuperBlob header (12 bytes) + 1 BlobIndex (8 bytes) + CodeDirectory.
    let super_off = 20_u32;
    let total_len = super_off as usize + cd.len();
    let mut sb = Vec::with_capacity(total_len);
    sb.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    sb.extend_from_slice(&u32::try_from(total_len).unwrap_or(0).to_be_bytes());
    sb.extend_from_slice(&1_u32.to_be_bytes()); // count = 1
    sb.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
    sb.extend_from_slice(&super_off.to_be_bytes());
    sb.extend_from_slice(&cd);
    sb
}

/// Minimal FIPS 180-4 SHA-256 (zero external dependencies).
#[expect(
    clippy::unreadable_literal,
    reason = "standard FIPS 180-4 SHA-256 initial state and round constants"
)]
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = padded.as_chunks::<64>();
    for block in blocks {
        let mut sched = [0_u32; 64];
        for (idx, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            if let Some(slot) = sched.get_mut(idx) {
                *slot = u32::from_be_bytes(*chunk);
            }
        }
        for i in 16..64 {
            let w15 = sched.get(i - 15).copied().unwrap_or(0);
            let w2 = sched.get(i - 2).copied().unwrap_or(0);
            let w16 = sched.get(i - 16).copied().unwrap_or(0);
            let w7 = sched.get(i - 7).copied().unwrap_or(0);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            if let Some(slot) = sched.get_mut(i) {
                *slot = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
            }
        }

        let [
            mut va,
            mut vb,
            mut vc,
            mut vd,
            mut ve,
            mut vf,
            mut vg,
            mut vh,
        ] = state;
        for (round_k, round_w) in K.iter().copied().zip(sched.iter().copied()) {
            let s1 = ve.rotate_right(6) ^ ve.rotate_right(11) ^ ve.rotate_right(25);
            let ch = (ve & vf) ^ ((!ve) & vg);
            let temp1 = vh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(round_k)
                .wrapping_add(round_w);
            let s0 = va.rotate_right(2) ^ va.rotate_right(13) ^ va.rotate_right(22);
            let maj = (va & vb) ^ (va & vc) ^ (vb & vc);
            let temp2 = s0.wrapping_add(maj);

            vh = vg;
            vg = vf;
            vf = ve;
            ve = vd.wrapping_add(temp1);
            vd = vc;
            vc = vb;
            vb = va;
            va = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(va);
        state[1] = state[1].wrapping_add(vb);
        state[2] = state[2].wrapping_add(vc);
        state[3] = state[3].wrapping_add(vd);
        state[4] = state[4].wrapping_add(ve);
        state[5] = state[5].wrapping_add(vf);
        state[6] = state[6].wrapping_add(vg);
        state[7] = state[7].wrapping_add(vh);
    }

    let mut out = [0_u8; 32];
    for (idx, word) in state.iter().enumerate() {
        if let Some(dst) = out.get_mut(idx * 4..idx * 4 + 4) {
            dst.copy_from_slice(&word.to_be_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use object::{Object as _, ObjectSymbol as _};

    use super::*;

    #[test]
    fn arm64_macho_hook_parses_and_exports_all_three_symbols() {
        let bytes = library();
        let file = object::File::parse(bytes.as_slice()).expect("parse arm64 MH_DYLIB");
        assert_eq!(file.architecture(), object::Architecture::Aarch64);

        let names: Vec<String> = file
            .symbols()
            .filter_map(|s| s.name().ok().map(str::to_owned))
            .collect();
        assert!(
            names.iter().any(|n| n == "_microscope_python_hook"),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n == "_microscope_python_sequence"),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n == "_microscope_python_control"),
            "{names:?}"
        );

        let exports = file.exports().expect("parse export trie");
        assert_eq!(exports.len(), 5, "{exports:?}");

        // Verify SHA-256 test vector ("abc").
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn arm64_macho_hook_loads_in_real_python_ctypes_and_reads_sequence() {
        let dir =
            std::env::temp_dir().join(format!("microscope-hook-macho-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("hook.dylib");
        std::fs::write(&path, library()).expect("write hook.dylib");

        let script = format!(
            r#"
import ctypes
lib = ctypes.CDLL({:?})
lib.microscope_python_hook.restype = None
lib.microscope_python_sequence.restype = ctypes.c_uint64
lib.microscope_python_hook()
ctrl = ctypes.c_uint64.in_dll(lib, "microscope_python_control")
# Initial magic "MICPYC02" and sequence 0, then mutate sequence to 77 and read via function!
assert bytes(ctypes.string_at(ctypes.addressof(ctrl), 8)) == b"MICPYC02"
assert lib.microscope_python_sequence() == 0
seq_ptr = ctypes.c_uint64.from_address(ctypes.addressof(ctrl) + 8)
seq_ptr.value = 77
assert lib.microscope_python_sequence() == 77
print("OK")
"#,
            path.to_str().expect("utf8 path")
        );
        let out = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .expect("run python3 ctypes test");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "python3 ctypes dlopen/dlsym failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OK");
    }
}
