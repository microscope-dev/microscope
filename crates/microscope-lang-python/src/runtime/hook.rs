//! Synthesizes a minimal `x86_64` ELF shared library loaded by the in-process Python agent.
//!
//! Exports:
//! - `microscope_python_hook`: checks `microscope_python_state.wake_state` (via `SYS_poll`
//!   for `POLLHUP|POLLERR|POLLNVAL` when a wake FIFO fd is registered) before falling through
//!   to `microscope_python_trap`, so killing the debugger (`kill -9`) never traps the target.
//! - `microscope_python_trap`: `nop; ret` target for the debugger's internal companion trap.
//! - `microscope_python_sequence`: fast loader of the 64-bit command sequence word.
//! - `microscope_python_control`: page-aligned writable control slot for debugger commands.
//! - `microscope_python_state`: agent-owned status word (`wake_state`, stopped Python frame).

pub use super::hook_abi::{
    CONTROL_CAPACITY, CONTROL_HEADER, CONTROL_MAGIC, CONTROL_SIZE, CONTROL_SYMBOL, SEQUENCE_SYMBOL,
    STATE_SIZE, STATE_SYMBOL, SYMBOL, TRAP_SYMBOL,
};

pub const CONTROL_OFFSET: usize = 4096;
pub const STATE_OFFSET: usize = CONTROL_OFFSET + CONTROL_SIZE;
const DYNAMIC_OFFSET: usize = STATE_OFFSET + STATE_SIZE;
const DYNAMIC_SIZE: usize = 96;

const HOOK_OFFSET: usize = 512;
const TRAP_OFFSET: usize = 601;
const HOOK_SIZE: usize = 91; // 512..603 (`endbr64` .. `nop; ret`)
const TRAP_SIZE: usize = 2; // 601..603 (`nop; ret`)
const SEQ_OFFSET: usize = 608;
const SEQ_SIZE: usize = 12; // 608..620
const TEXT_SIZE: usize = SEQ_OFFSET + SEQ_SIZE - HOOK_OFFSET; // 108

const DYNSYM_OFFSET: usize = 624;
const DYNSYM_COUNT: usize = 6; // null + 5 exported symbols
const DYNSYM_SIZE: usize = DYNSYM_COUNT * 24; // 144 -> ends at 768

const DYNSTR_OFFSET: usize = 768;
const STR_HOOK: usize = 1;
const STR_TRAP: usize = STR_HOOK + SYMBOL.len() + 1;
const STR_CONTROL: usize = STR_TRAP + TRAP_SYMBOL.len() + 1;
const STR_SEQUENCE: usize = STR_CONTROL + CONTROL_SYMBOL.len() + 1;
const STR_STATE: usize = STR_SEQUENCE + SEQUENCE_SYMBOL.len() + 1;
const DYNSTR_LEN: usize = STR_STATE + STATE_SYMBOL.len() + 1;

const HASH_OFFSET: usize = 912;
const HASH_SIZE: usize = (2 + 1 + DYNSYM_COUNT) * 4; // 36 -> ends at 948

const SHSTRTAB_OFFSET: usize = 952;
const SHSTRTAB_SIZE: usize = 64; // ends at 1016

const EH_FRAME_OFFSET: usize = 1024;
const EH_FRAME_SIZE: usize = 76; // ends at 1100

const SHDR_OFFSET: usize = 1152;
const SHDR_COUNT: usize = 9;
const TEXT_SEG_FILESZ: usize = SHDR_OFFSET + SHDR_COUNT * 64; // 1728

const _: () = assert!(
    CONTROL_OFFSET.is_multiple_of(4096),
    "the control object begins the writable segment's page"
);
const _: () = assert!(
    TEXT_SEG_FILESZ <= CONTROL_OFFSET,
    "the read-only segment ends before the writable page"
);
const _: () = assert!(
    CONTROL_MAGIC.len() == 8,
    "the command sequence follows an 8-byte magic"
);
const _: () = assert!(
    CONTROL_OFFSET + CONTROL_MAGIC.len() == 4104,
    "the sequence reader loads the word after the magic"
);
const _: () = assert!(
    (CONTROL_OFFSET + CONTROL_MAGIC.len()).is_multiple_of(8),
    "the command sequence is one aligned word"
);
const _: () = assert!(
    STATE_OFFSET.is_multiple_of(8),
    "the agent state block is word-aligned"
);
const _: () = assert!(
    DYNAMIC_OFFSET.is_multiple_of(8),
    "the dynamic section is word-aligned"
);
const _: () = assert!(
    DYNAMIC_SIZE == 6 * 16,
    "the dynamic section holds six entries"
);
const _: () = assert!(
    DYNSTR_OFFSET + DYNSTR_LEN <= HASH_OFFSET,
    "the string table ends before the hash table"
);
const _: () = assert!(
    HASH_OFFSET + HASH_SIZE <= SHSTRTAB_OFFSET,
    "the hash table ends before shstrtab"
);
const _: () = assert!(
    SHSTRTAB_OFFSET + SHSTRTAB_SIZE <= EH_FRAME_OFFSET,
    "shstrtab ends before eh_frame"
);
const _: () = assert!(
    EH_FRAME_OFFSET + EH_FRAME_SIZE <= SHDR_OFFSET,
    "eh_frame ends before section headers"
);

#[must_use]
#[expect(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "one fixed ELF layout keeps small offsets (< 128 KiB) auditable together"
)]
#[expect(
    clippy::indexing_slicing,
    reason = "every offset is a constant of the fixed layout, inside the buffer it allocates"
)]
pub fn library() -> Vec<u8> {
    let mut elf = vec![0; DYNAMIC_OFFSET + DYNAMIC_SIZE];
    elf[..16].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    let mut put = |offset: usize, bytes: &[u8]| {
        elf[offset..offset + bytes.len()].copy_from_slice(bytes);
    };

    put(16, &3_u16.to_le_bytes());
    put(18, &62_u16.to_le_bytes());
    put(20, &1_u32.to_le_bytes());
    put(32, &64_u64.to_le_bytes());
    put(40, &(SHDR_OFFSET as u64).to_le_bytes());

    for (offset, value) in [
        (52, 64_u16),
        (54, 56),
        (56, 4),
        (58, 64),
        (60, SHDR_COUNT as u16),
        (62, 6),
    ] {
        put(offset, &value.to_le_bytes());
    }
    let data_segment_size = (CONTROL_SIZE + STATE_SIZE + DYNAMIC_SIZE) as u64;
    for (index, kind, flags, offset, size, alignment) in [
        (0, 1_u32, 5_u32, 0_u64, TEXT_SEG_FILESZ as u64, 4096_u64),
        (1, 1, 6, CONTROL_OFFSET as u64, data_segment_size, 4096),
        (2, 2, 6, DYNAMIC_OFFSET as u64, DYNAMIC_SIZE as u64, 8),
        (3, 0x6474_e551, 6, 0, 0, 16),
    ] {
        let at = 64 + index * 56;
        put(at, &kind.to_le_bytes());
        put(at + 4, &flags.to_le_bytes());
        for displacement in [8, 16, 24] {
            put(at + displacement, &offset.to_le_bytes());
        }
        put(at + 32, &size.to_le_bytes());
        put(at + 40, &size.to_le_bytes());
        put(at + 48, &alignment.to_le_bytes());
    }

    // `microscope_python_hook` @ 512..603 (91 bytes):
    //   Checks `microscope_python_state.wake_state` (u32 at STATE_OFFSET):
    //   - 0          => standalone test (no wake FIFO): jump to `.trap`
    //   - 0xffffffff => detached/dead: jump to `.done` (`ret`)
    //   - fd + 1     => save rdi/rsi/rdx in r8/r9/r10, `SYS_poll({fd,0,0}, 1, 0)`,
    //                   restore rsp and rdi/rsi/rdx; if revents & (POLLERR|POLLHUP|POLLNVAL)
    //                   jump to `.done`, else fall through to `.trap`.
    //   `.trap` @ 601 (`microscope_python_trap`): `nop` (patched with 0xcc by debugger)
    //   `.done` @ 602: `ret`
    let mut hook_code = Vec::with_capacity(HOOK_SIZE);
    hook_code.extend_from_slice(&[0xf3, 0x0f, 0x1e, 0xfa]); // 512: endbr64
    hook_code.extend_from_slice(&[0x8b, 0x05]); // 516: mov eax, [rip + disp32]
    let state_disp = (STATE_OFFSET as i32) - ((HOOK_OFFSET + 10) as i32);
    hook_code.extend_from_slice(&state_disp.to_le_bytes()); // 518..522
    hook_code.extend_from_slice(&[0x85, 0xc0]); // 522: test eax, eax
    hook_code.extend_from_slice(&[0x74, 0x4b]); // 524: jz .trap (526 + 75 = 601)
    hook_code.extend_from_slice(&[0x83, 0xf8, 0xff]); // 526: cmp eax, -1
    hook_code.extend_from_slice(&[0x74, 0x47]); // 529: je .done (531 + 71 = 602)
    hook_code.extend_from_slice(&[0x49, 0x89, 0xf8]); // 531: mov r8, rdi
    hook_code.extend_from_slice(&[0x49, 0x89, 0xf1]); // 534: mov r9, rsi
    hook_code.extend_from_slice(&[0x49, 0x89, 0xd2]); // 537: mov r10, rdx
    hook_code.extend_from_slice(&[0x48, 0x83, 0xec, 0x10]); // 540: sub rsp, 16
    hook_code.extend_from_slice(&[0xff, 0xc8]); // 544: dec eax
    hook_code.extend_from_slice(&[0x89, 0x04, 0x24]); // 546: mov [rsp], eax
    hook_code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x04, 0, 0, 0, 0]); // 549: mov dword [rsp+4], 0
    hook_code.extend_from_slice(&[0x48, 0x89, 0xe7]); // 557: mov rdi, rsp
    hook_code.extend_from_slice(&[0xbe, 0x01, 0x00, 0x00, 0x00]); // 560: mov esi, 1
    hook_code.extend_from_slice(&[0x31, 0xd2]); // 565: xor edx, edx
    hook_code.extend_from_slice(&[0xb8, 0x07, 0x00, 0x00, 0x00]); // 567: mov eax, 7 (SYS_poll)
    hook_code.extend_from_slice(&[0x0f, 0x05]); // 572: syscall
    hook_code.extend_from_slice(&[0x0f, 0xb7, 0x4c, 0x24, 0x06]); // 574: movzx ecx, word [rsp+6]
    hook_code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x10]); // 579: add rsp, 16
    hook_code.extend_from_slice(&[0x4c, 0x89, 0xc7]); // 583: mov rdi, r8
    hook_code.extend_from_slice(&[0x4c, 0x89, 0xce]); // 586: mov rsi, r9
    hook_code.extend_from_slice(&[0x4c, 0x89, 0xd2]); // 589: mov rdx, r10
    hook_code.extend_from_slice(&[0x85, 0xc0]); // 592: test eax, eax
    hook_code.extend_from_slice(&[0x7e, 0x05]); // 594: jle .trap (596 + 5 = 601)
    hook_code.extend_from_slice(&[0xf6, 0xc1, 0x38]); // 596: test cl, POLLERR|POLLHUP|POLLNVAL
    hook_code.extend_from_slice(&[0x75, 0x01]); // 599: jnz .done (601 + 1 = 602)
    debug_assert_eq!(HOOK_OFFSET + hook_code.len(), TRAP_OFFSET);
    hook_code.push(0x90); // 601: .trap: nop
    hook_code.push(0xc3); // 602: .done: ret
    debug_assert_eq!(hook_code.len(), HOOK_SIZE);
    put(HOOK_OFFSET, &hook_code);

    // `microscope_python_sequence` @ 608..620: `endbr64; mov rax, [rip + disp]; ret` reading sequence at 4104.
    put(SEQ_OFFSET, &[0xf3, 0x0f, 0x1e, 0xfa, 0x48, 0x8b, 0x05]);
    put(
        SEQ_OFFSET + 7,
        &(4104_i32 - (SEQ_OFFSET as i32 + 11)).to_le_bytes(),
    );
    put(SEQ_OFFSET + 11, &[0xc3]);

    // `.dynsym` (null entry at 0, then 5 global symbols)
    for (index, (name_off, info, shndx, value, size)) in [
        (
            STR_HOOK as u32,
            0x12_u8,
            1_u16,
            HOOK_OFFSET as u64,
            HOOK_SIZE as u64,
        ),
        (
            STR_TRAP as u32,
            0x12,
            1,
            TRAP_OFFSET as u64,
            TRAP_SIZE as u64,
        ),
        (
            STR_CONTROL as u32,
            0x11,
            8,
            CONTROL_OFFSET as u64,
            CONTROL_SIZE as u64,
        ),
        (
            STR_SEQUENCE as u32,
            0x12,
            1,
            SEQ_OFFSET as u64,
            SEQ_SIZE as u64,
        ),
        (
            STR_STATE as u32,
            0x11,
            8,
            STATE_OFFSET as u64,
            STATE_SIZE as u64,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let at = DYNSYM_OFFSET + (index + 1) * 24;
        put(at, &name_off.to_le_bytes());
        put(at + 4, &[info, 0]);
        put(at + 6, &shndx.to_le_bytes());
        put(at + 8, &value.to_le_bytes());
        put(at + 16, &size.to_le_bytes());
    }

    let strings =
        format!("\0{SYMBOL}\0{TRAP_SYMBOL}\0{CONTROL_SYMBOL}\0{SEQUENCE_SYMBOL}\0{STATE_SYMBOL}\0");
    debug_assert_eq!(strings.len(), DYNSTR_LEN);
    put(DYNSTR_OFFSET, strings.as_bytes());

    // SysV `.hash`: nbucket=1, nchain=6, bucket[0]=1, chain=[0, 2, 3, 4, 5, 0]
    for (index, value) in [1_u32, DYNSYM_COUNT as u32, 1, 0, 2, 3, 4, 5, 0]
        .into_iter()
        .enumerate()
    {
        put(HASH_OFFSET + index * 4, &value.to_le_bytes());
    }

    for (index, (tag, value)) in [
        (4_u64, HASH_OFFSET as u64),
        (5, DYNSTR_OFFSET as u64),
        (6, DYNSYM_OFFSET as u64),
        (10, strings.len() as u64),
        (11, 24),
        (0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        put(DYNAMIC_OFFSET + index * 16, &tag.to_le_bytes());
        put(DYNAMIC_OFFSET + 8 + index * 16, &value.to_le_bytes());
    }

    put(
        SHSTRTAB_OFFSET,
        b"\0.text\0.dynsym\0.dynstr\0.hash\0.dynamic\0.shstrtab\0.eh_frame\0.data\0",
    );

    // `.eh_frame`: 1 CIE (24 bytes) + 2 FDEs (24 bytes each) + 4-byte terminator = 76 bytes.
    // At `.trap` and `.done`, `rsp` is unchanged (CFA = rsp + 8, frameless leaf).
    put(
        EH_FRAME_OFFSET,
        &[
            20, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1, 0x1b, 0x0c, 7, 8, 0x90, 1,
            0, 0,
        ],
    );
    let fde1 = EH_FRAME_OFFSET + 24;
    put(fde1, &20_u32.to_le_bytes());
    put(fde1 + 4, &28_u32.to_le_bytes());
    put(
        fde1 + 8,
        &((HOOK_OFFSET as i32) - ((fde1 + 8) as i32)).to_le_bytes(),
    );
    put(fde1 + 12, &(HOOK_SIZE as u32).to_le_bytes());

    let fde2 = EH_FRAME_OFFSET + 48;
    put(fde2, &20_u32.to_le_bytes());
    put(fde2 + 4, &52_u32.to_le_bytes());
    put(
        fde2 + 8,
        &((SEQ_OFFSET as i32) - ((fde2 + 8) as i32)).to_le_bytes(),
    );
    put(fde2 + 12, &(SEQ_SIZE as u32).to_le_bytes());

    put(CONTROL_OFFSET, CONTROL_MAGIC);
    put(CONTROL_OFFSET + 20, &CONTROL_CAPACITY.to_le_bytes());

    for (index, (name, kind, flags, offset, size, link, alignment, entry)) in [
        (
            1_u32,
            1_u32,
            6_u64,
            HOOK_OFFSET as u64,
            TEXT_SIZE as u64,
            0_u32,
            4_u64,
            0_u64,
        ),
        (7, 11, 2, DYNSYM_OFFSET as u64, DYNSYM_SIZE as u64, 3, 8, 24),
        (
            15,
            3,
            2,
            DYNSTR_OFFSET as u64,
            strings.len() as u64,
            0,
            1,
            0,
        ),
        (23, 5, 2, HASH_OFFSET as u64, HASH_SIZE as u64, 2, 4, 4),
        (
            29,
            6,
            3,
            DYNAMIC_OFFSET as u64,
            DYNAMIC_SIZE as u64,
            3,
            8,
            16,
        ),
        (
            38,
            3,
            0,
            SHSTRTAB_OFFSET as u64,
            SHSTRTAB_SIZE as u64,
            0,
            1,
            0,
        ),
        (
            48,
            1,
            2,
            EH_FRAME_OFFSET as u64,
            EH_FRAME_SIZE as u64,
            0,
            8,
            0,
        ),
        (
            58,
            1,
            3,
            CONTROL_OFFSET as u64,
            (CONTROL_SIZE + STATE_SIZE) as u64,
            0,
            8,
            0,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let at = SHDR_OFFSET + (index + 1) * 64;
        put(at, &name.to_le_bytes());
        put(at + 4, &kind.to_le_bytes());
        put(at + 8, &flags.to_le_bytes());
        if flags != 0 {
            put(at + 16, &offset.to_le_bytes());
        }
        put(at + 24, &offset.to_le_bytes());
        put(at + 32, &size.to_le_bytes());
        put(at + 40, &link.to_le_bytes());
        if kind == 11 {
            put(at + 44, &1_u32.to_le_bytes());
        }
        put(at + 48, &alignment.to_le_bytes());
        put(at + 56, &entry.to_le_bytes());
    }

    elf
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn elf_hook_loads_and_respects_wake_state_and_pipe_eof() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-hook-elf-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("hook.so");
        std::fs::write(&path, library()).expect("write hook.so");

        let python = std::path::Path::new(
            &std::env::var_os("MICROSCOPE_CPYTHON").expect("MICROSCOPE_CPYTHON in dev shell"),
        )
        .join("3.14/python");

        let script = format!(
            r#"
import ctypes, os
lib = ctypes.PyDLL({:?})
hook = lib.microscope_python_hook
hook.argtypes = (ctypes.c_uint64, ctypes.c_uint64, ctypes.c_uint64)
hook.restype = None
seq = lib.microscope_python_sequence
seq.restype = ctypes.c_uint64
ctrl = (ctypes.c_ubyte * 32).in_dll(lib, "microscope_python_control")
state = (ctypes.c_uint32 * 8).in_dll(lib, "microscope_python_state")
assert bytes(ctrl[:8]) == b"MICPYC02"
assert seq() == 0
assert state[0] == 0
# 1. Standalone (wake_state == 0): safe call
hook(1, 42, 99)
# 2. Detached (wake_state == 0xffffffff): safe call
state[0] = 0xffffffff
hook(1, 42, 99)
# 3. Live pipe + closed pipe (POLLHUP): safe calls
r, w = os.pipe()
state[0] = r + 1
hook(1, 42, 99)
os.close(w)
hook(1, 42, 99)
os.close(r)
# 4. Sequence reader
ctypes.c_uint64.from_address(ctypes.addressof(ctrl) + 8).value = 12345
assert seq() == 12345
print("ELF_HOOK_OK")
"#,
            path.to_str().expect("utf8 path")
        );
        let out = std::process::Command::new(python)
            .args(["-I", "-c", &script])
            .output()
            .expect("run python ctypes test");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "hook.so ctypes test failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ELF_HOOK_OK");
    }
}
