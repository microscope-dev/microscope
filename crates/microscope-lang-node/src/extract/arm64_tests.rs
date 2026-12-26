//! Cross-platform unit tests and live macOS `arm64` oracle tests for `arm64.rs`.

use super::arm64::{
    decode_add_imm, decode_adr, decode_adrp, decode_blr, decode_branch, decode_cbz64,
    decode_get_target_ids_offset, decode_ldp64_offset, decode_ldr32_uimm, decode_ldr64_uimm,
    decode_ldrh_uimm, decode_ldur64, decode_mov_reg, decode_movk, decode_movz, decode_str64_uimm,
    is_ret, scan_start_io_thread_main,
};

#[test]
fn arm64_decoders_agree_with_microscope_debuginfo_insn_and_pac_variants() {
    assert_eq!(
        decode_adrp(0x1_0000_0abc, 0x9000_0028),
        Some((8, 0x1_0000_4000))
    );
    assert_eq!(
        decode_adr(0x1_0000_0100, 0x1000_0201),
        Some((1, 0x1_0000_0140))
    );
    assert_eq!(decode_add_imm(0x9100_a100), Some((0, 8, 0x28)));
    assert_eq!(decode_mov_reg(0xaa00_03f3), Some((19, 0)));
    assert_eq!(decode_movz(0xd280_1009), Some((9, 0x80)));
    assert_eq!(decode_movk(0xf2a0_0029), Some((9, 1, 1)));
    assert_eq!(decode_ldr64_uimm(0xf940_1008), Some((8, 0, 0x20)));
    assert_eq!(decode_ldr32_uimm(0xb940_1808), Some((8, 0, 0x18)));
    // Sign-extending `ldrsw x8, [x0, #0x18]` (`0xb980_1808`) must not match `decode_ldr32_uimm`.
    assert_eq!(decode_ldr32_uimm(0xb980_1808), None);
    assert_eq!(decode_ldrh_uimm(0x7940_9001), Some((1, 0, 0x48)));
    assert_eq!(decode_ldur64(0xf842_f100), Some((0, 8, 0x2f)));
    assert_eq!(decode_str64_uimm(0xf900_0020), Some((0, 1, 0)));
    assert_eq!(decode_branch(0x1000, 0x9400_0010), Some((true, 0x1040)));
    assert_eq!(decode_branch(0x1000, 0x1400_0010), Some((false, 0x1040)));
    assert_eq!(decode_ldp64_offset(0xa941_2509), Some((9, 9, 8, 0x10)));
    assert_eq!(decode_cbz64(0xb400_0048), Some((false, 8)));
    assert_eq!(decode_cbz64(0xb500_0048), Some((true, 8)));

    // Standard + `arm64e` PAC indirect calls (`BLR`, `BLRAAZ`, `BLRAB`) and returns (`RET`, `RETAA`, `RETAB`).
    assert_eq!(decode_blr(0xd63f_0100), Some(8)); // blr x8
    assert_eq!(decode_blr(0xd63f_091f), Some(8)); // blraaz x8
    assert_eq!(decode_blr(0xd73f_0d10), Some(8)); // blrab x8, x16
    assert!(is_ret(0xd65f_03c0)); // ret
    assert!(is_ret(0xd65f_0bff)); // retaa
    assert!(is_ret(0xd65f_0fff)); // retab
}

#[test]
fn get_target_ids_recovers_offset_across_apple_libcxx_linux_libcxx_and_libstdcxx() {
    let ret = (0x1010, 0xd65f_03c0_u32);

    // 1. 128-bit `ldur q0, [x0, #0x18]` (0x3cc1_8000)
    assert_eq!(
        decode_get_target_ids_offset(&[(0x1000, 0x3cc1_8000), ret]),
        Some(0x18)
    );

    // 2. Apple arm64 `libc++` MSB tag load `ldrsb w8, [x0, #0x2f]` -> offset 0x2f - 23 = 0x18
    assert_eq!(
        decode_get_target_ids_offset(&[(0x1000, 0x39c0_bc08), ret]),
        Some(0x18)
    );

    // 3. Linux arm64 `libc++` LSB tag load `ldrb w8, [x0, #0x18]` -> offset 0x18
    assert_eq!(
        decode_get_target_ids_offset(&[(0x1000, 0x3940_6008), ret]),
        Some(0x18)
    );

    // 4. Linux arm64 `libstdc++` paired 64-bit loads (`ldr x9, [x0, #0x20]; ldr x10, [x0, #0x28]`)
    assert_eq!(
        decode_get_target_ids_offset(&[(0x1000, 0xf940_1009), (0x1004, 0xf940_140a), ret]),
        Some(0x20)
    );

    // 5. Linux arm64 `ldp x9, x10, [x0, #0x20]` (`0xa942_2809`)
    assert_eq!(
        decode_get_target_ids_offset(&[(0x1000, 0xa942_2809), ret]),
        Some(0x20)
    );
}

#[test]
fn start_io_thread_main_accepts_ldur_registry_loads() {
    // Official nodejs.org macOS arm64 Node 24/26 emits unscaled `ldur` loads for the
    // `start_io_thread_agents` vector begin/end pointers when the base register is 4-byte aligned:
    //   adrp x19, <page>         ; 0x9000_0033 -> page + 0x4000
    //   add  x19, x19, #0x100    ; 0x9104_0273 -> page + 0x4100
    //   ldur x26, [x19, #0x4]    ; 0xf840_427a -> page + 0x4104
    //   ldur x27, [x19, #0xc]    ; 0xf840_c27b -> page + 0x410c
    //   cmp  x26, x27            ; 0xeb1b_035f
    //   ret                      ; 0xd65f_03c0
    let words = [
        (0x1_002e_e694, 0x9000_0033_u32),
        (0x1_002e_e698, 0x9104_0273_u32),
        (0x1_002e_e69c, 0xf840_427a_u32),
        (0x1_002e_e6a0, 0xf840_c27b_u32),
        (0x1_002e_e6a4, 0xeb1b_035f_u32),
        (0x1_002e_e6a8, 0xd65f_03c0_u32),
    ];
    assert_eq!(decode_ldur64(0xf840_427a), Some((26, 19, 0x4)));
    assert_eq!(decode_ldur64(0xf840_c27b), Some((27, 19, 0xc)));

    let scan = scan_start_io_thread_main(&words, None, 0, None, None, |va, _| {
        (0x1_002f_0000..0x1_0030_0000).contains(&va)
    });
    assert_eq!(scan.registry, Some((0x1_002f_2104, true)));
    assert!(scan.wait_calls.is_empty());

    // Negative signed `ldur` offsets also resolve cleanly:
    //   ldur x26, [x19, #-0x10]  ; imm9 = 0x1f0 -> 0xf85f_027a
    //   ldur x27, [x19, #-0x8]   ; imm9 = 0x1f8 -> 0xf85f_827b
    let neg_words = [
        (0x1_002e_e694, 0x9000_0033_u32),
        (0x1_002e_e698, 0x9104_0273_u32),
        (0x1_002e_e69c, 0xf85f_027a_u32),
        (0x1_002e_e6a0, 0xf85f_827b_u32),
        (0x1_002e_e6a4, 0xeb1b_035f_u32),
        (0x1_002e_e6a8, 0xd65f_03c0_u32),
    ];
    assert_eq!(decode_ldur64(0xf85f_027a), Some((26, 19, -0x10)));
    assert_eq!(decode_ldur64(0xf85f_827b), Some((27, 19, -0x8)));

    let neg_scan = scan_start_io_thread_main(&neg_words, None, 0, None, None, |va, _| {
        (0x1_002f_0000..0x1_0030_0000).contains(&va)
    });
    assert_eq!(neg_scan.registry, Some((0x1_002f_20f0, true)));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn extracts_complete_v8_and_node_runtime_from_host_arm64_node() {
    use std::process::Command;

    use microscope_debuginfo::ThreadLocal;

    use super::symbols::ExtractorSymbols;
    use super::{add_thread_locals, builtin_ranges, carries_runtime, runtime};
    use crate::image::v8::CURRENT_ISOLATE;

    let out = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("invoke node");
    assert!(out.status.success(), "node -p process.execPath failed");
    let node_path = String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned();
    let bytes = std::fs::read(&node_path).expect("read node binary");
    let slice = microscope_debuginfo::debug_info::macho::extract_macho_slice(&bytes)
        .expect("extract Mach-O arm64 slice");
    let obj = object::File::parse(slice).expect("parse Mach-O node");

    assert!(
        carries_runtime(&obj),
        "carries_runtime must be true on macOS arm64 node"
    );

    let mut tls = std::collections::BTreeMap::new();
    add_thread_locals(&obj, &mut tls);
    let isolate_tls = tls
        .get(CURRENT_ISOLATE)
        .expect("CURRENT_ISOLATE TLS entry")
        .as_ref()
        .expect("CURRENT_ISOLATE decoded");
    assert!(
        matches!(isolate_tls, ThreadLocal::MachOTlv(addr) if addr.get() != 0),
        "expected ThreadLocal::MachOTlv, got {isolate_tls:?}"
    );

    let builtins = builtin_ranges(&obj);
    assert!(
        builtins.len() > 100,
        "expected >100 V8 builtin ranges, got {}",
        builtins.len()
    );

    let rt = runtime(&obj).expect("extract V8Runtime from macOS arm64 node");
    assert!(rt.layout.is_ok(), "layout failed: {:?}", rt.layout);
    assert!(
        rt.dispatch_table.as_ref().is_ok_and(Option::is_some),
        "dispatch_table failed: {:?}",
        rt.dispatch_table
    );
    assert!(
        rt.embedded_blob.is_ok(),
        "embedded_blob failed: {:?}",
        rt.embedded_blob
    );
    assert!(
        rt.entry_stack.is_ok(),
        "entry_stack failed: {:?}",
        rt.entry_stack
    );
    let rel = rt.node.as_ref().expect("node release");
    assert_eq!(rel.major, 24);
    let _tasks = rt.tasks.as_ref().expect("node tasks layout");
    let insp = rt.inspector.as_ref().expect("node inspector layout");
    assert!(insp.close.is_some(), "expected inspector close hooks");
    let startup = insp.startup.expect("expected inspector startup hooks");
    let syms = ExtractorSymbols::new(&obj);
    let (check_imm_addr, _) = syms
        .find_cpp_function(
            "CheckImmediate",
            "node::Environment::CheckImmediate(uv_check_s*)",
        )
        .expect("Environment::CheckImmediate symbol");
    assert_eq!(
        startup.check.get(),
        check_imm_addr,
        "startup.check must point to main-thread Environment::CheckImmediate, not StartIoThreadMain"
    );
}
