#![allow(
    clippy::cast_possible_truncation,
    clippy::decimal_bitwise_operands,
    clippy::field_reassign_with_default,
    clippy::match_wildcard_for_single_variants,
    clippy::similar_names,
    clippy::too_many_lines
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use object::macho;
use proptest::prelude::*;

use crate::arch::aarch64;
use crate::core_file::elf::{CoreDump, CoreError, CoreMemory, CoreMemoryError};
use crate::core_file::macho::writer::{MachoCoreBuilder, TestImageInfo, TestSegment, TestThread};
use crate::core_file::macho::{fuzz, macho_uuid};
use crate::{
    CoreDumpOptions, CoreModuleState, DebugFileOptions, Debugger, Error, ModuleIdentity,
    ScalarValue, StackFrameId, TargetDescription, ThreadId, VariableState, VariableValue,
    VirtualAddress,
};

const GOLDEN_CORE_ZST: &[u8] = include_bytes!("fixtures/clang_c_o0_arm64.core.zst");
const GOLDEN_BIN_ZST: &[u8] = include_bytes!("fixtures/clang_c_o0_arm64.bin.zst");
const GOLDEN_DSYM_ZST: &[u8] = include_bytes!("fixtures/clang_c_o0_arm64.dsym.zst");

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "microscope-macho-core-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn decompress_fixture(zst: &[u8]) -> Vec<u8> {
    crate::symbols::zstd_decompress_bounded(zst, 8 * 1024 * 1024)
        .expect("decompress golden zstd fixture")
}

fn unpack_golden_fixture(prefix: &str) -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new(prefix);
    let core_path = dir.path().join("clang_c_o0_arm64.core");
    let bin_path = dir.path().join("clang-c-o0-dsym");
    let dsym_dir = dir
        .path()
        .join("clang-c-o0-dsym.dSYM/Contents/Resources/DWARF");
    fs::create_dir_all(&dsym_dir).expect("create dSYM dir");
    fs::write(&core_path, decompress_fixture(GOLDEN_CORE_ZST)).expect("write core");
    fs::write(&bin_path, decompress_fixture(GOLDEN_BIN_ZST)).expect("write bin");
    fs::write(
        dsym_dir.join("clang-c-o0-dsym"),
        decompress_fixture(GOLDEN_DSYM_ZST),
    )
    .expect("write dSYM DWARF");
    (dir, core_path, bin_path)
}

fn make_minimal_macho_header(filetype: u32, uuid: [u8; 16], dylib_path: Option<&str>) -> Vec<u8> {
    let mut cmds = Vec::new();
    // LC_UUID (24 bytes)
    cmds.extend_from_slice(&macho::LC_UUID.to_le_bytes());
    cmds.extend_from_slice(&24_u32.to_le_bytes());
    cmds.extend_from_slice(&uuid);

    // LC_SEGMENT_64 for __TEXT (72 bytes)
    let mut text_name = [0_u8; 16];
    text_name[..6].copy_from_slice(b"__TEXT");
    cmds.extend_from_slice(&macho::LC_SEGMENT_64.to_le_bytes());
    cmds.extend_from_slice(&72_u32.to_le_bytes());
    cmds.extend_from_slice(&text_name);
    cmds.extend_from_slice(&0x1_0000_0000_u64.to_le_bytes());
    cmds.extend_from_slice(&0x4000_u64.to_le_bytes());
    cmds.extend_from_slice(&0_u64.to_le_bytes());
    cmds.extend_from_slice(&0x4000_u64.to_le_bytes());
    cmds.extend_from_slice(&5_u32.to_le_bytes());
    cmds.extend_from_slice(&5_u32.to_le_bytes());
    cmds.extend_from_slice(&0_u32.to_le_bytes());
    cmds.extend_from_slice(&0_u32.to_le_bytes());

    let mut ncmds = 2_u32;
    if let Some(path) = dylib_path {
        let mut path_bytes = path.as_bytes().to_vec();
        path_bytes.push(0);
        let cmdsize = (24 + path_bytes.len()).next_multiple_of(8);
        cmds.extend_from_slice(&macho::LC_ID_DYLIB.to_le_bytes());
        cmds.extend_from_slice(&u32::try_from(cmdsize).unwrap().to_le_bytes());
        cmds.extend_from_slice(&24_u32.to_le_bytes()); // name offset
        cmds.extend_from_slice(&0_u32.to_le_bytes());
        cmds.extend_from_slice(&0_u32.to_le_bytes());
        cmds.extend_from_slice(&0_u32.to_le_bytes());
        cmds.extend_from_slice(&path_bytes);
        cmds.resize(cmds.len() + (cmdsize - 24 - path_bytes.len()), 0);
        ncmds += 1;
    }

    let mut out = Vec::with_capacity(32 + cmds.len());
    out.extend_from_slice(&macho::MH_MAGIC_64.to_le_bytes());
    out.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&filetype.to_le_bytes());
    out.extend_from_slice(&ncmds.to_le_bytes());
    out.extend_from_slice(&u32::try_from(cmds.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&cmds);
    out
}

#[test]
fn parses_segments_threads_flavors_and_notes() {
    let mut regs = aarch64::Registers::default();
    for (i, slot) in regs.x.iter_mut().enumerate() {
        *slot = 0x1000 + i as u64;
    }
    regs.fp = 0x1_6fdf_ee30;
    // Signed PAC high bits (bit 55 == 0 for TTBR0 user-space) on pc and lr to verify addrable-bits stripping.
    regs.lr = 0xab2b_0001_0420_3f04;
    regs.sp = 0x1_6fdf_ee10;
    regs.pc = 0xcd4d_0001_0420_3ec0;
    regs.cpsr = 0x6000_0000;

    let mut neon = aarch64::FloatingRegisters::default();
    for (i, slot) in neon.v.iter_mut().enumerate() {
        *slot = [i as u8; 16];
    }
    neon.fpsr = 0x1122_3344;
    neon.fpcr = 0x5566_7788;

    // Pthread page for TPIDRRO_EL0 thread_id recovery.
    let pthread_page = 0x1_f6a2_7000_u64;
    let pthread_self = 0x1_f6a2_7f80_u64;
    let tsd_base = 0x1_f6a2_8060_u64;
    let expected_tid = 0x0000_0002_1234_5678_u64;
    let mut pthread_bytes = vec![0_u8; 0x2000];
    let tsd_off = (tsd_base - pthread_page) as usize;
    let tid_off = ((pthread_self + 0xd8) - pthread_page) as usize;
    pthread_bytes[tsd_off..tsd_off + 8].copy_from_slice(&pthread_self.to_le_bytes());
    pthread_bytes[tid_off..tid_off + 8].copy_from_slice(&expected_tid.to_le_bytes());

    let uuid = [
        0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0, 0xe0, 0xf0,
        0x01,
    ];
    let builder = MachoCoreBuilder {
        threads: vec![
            TestThread {
                regs,
                // Data abort at 0xdeadbeef -> SIGSEGV (11)
                exception: Some((0xdead_beef, 0x9200_0047, 1)),
                neon: Some(neon.clone()),
                tpidrro_flavor: Some(tsd_base | 5),
            },
            TestThread {
                regs: aarch64::Registers {
                    pc: 0x1_0420_4000,
                    ..aarch64::Registers::default()
                },
                exception: None,
                neon: None,
                tpidrro_flavor: None,
            },
        ],
        segments: vec![
            TestSegment::rw(pthread_page, pthread_bytes),
            TestSegment::rx(0x2_0000_0000, vec![0x1f, 0x20, 0x03, 0xd5]),
        ],
        addrable_bits_v3: None,
        addrable_bits_v4: Some((47, 47)),
        image_infos: vec![TestImageInfo {
            path: "/usr/local/bin/demo".to_owned(),
            uuid,
            load_address: u64::MAX,
            segments: vec![("__TEXT".to_owned(), 0x1_0420_0000)],
        }],
        process_metadata: Some(
            br#"{"pid":9876,"name":"demo","argv":["demo","--flag"],"threads":[{"name":"crasher","crashed":true},{"thread_id":777,"name":"idle"}]}"#
                .to_vec(),
        ),
        main_bin_spec: None,
    };

    let core = CoreDump::from_bytes(builder.build().into()).expect("parse Mach-O core");
    assert_eq!(core.target(), TargetDescription::AARCH64_MACOS);
    assert_eq!(core.address_bits(), Some(47));
    assert_eq!(core.process.pid, 9876);
    assert_eq!(core.process.name.as_ref(), "demo");
    assert_eq!(core.process.arguments.as_ref(), "demo --flag");
    assert_eq!(core.threads.len(), 2);

    let t0 = &core.threads[0];
    assert_eq!(t0.tid, expected_tid);
    assert_eq!(t0.name.as_deref(), Some("crasher"));
    let parsed_regs = t0.registers.as_aarch64().expect("aarch64 registers");
    assert_eq!(parsed_regs.x[0], 0x1000);
    assert_eq!(parsed_regs.x[28], 0x101c);
    assert_eq!(parsed_regs.pc, 0x1_0420_3ec0);
    assert_eq!(parsed_regs.lr, 0x1_0420_3f04);
    assert_eq!(parsed_regs.cpsr, 0x6000_0000);
    assert_eq!(parsed_regs.tpidrro, tsd_base | 5);
    assert_eq!(
        t0.xstate.as_ref().and_then(|fp| fp.as_aarch64()),
        Some(&neon)
    );
    let sig = t0.signal.expect("signal from ARM_EXCEPTION_STATE64");
    assert_eq!(sig.number, 11);
    assert_eq!(sig.fault_address, Some(0xdead_beef));

    let t1 = &core.threads[1];
    assert_eq!(t1.tid, 777);
    assert_eq!(t1.name.as_deref(), Some("idle"));

    assert_eq!(core.macho_images().len(), 1);
    assert_eq!(core.macho_images()[0].load_address, 0x1_0420_0000);
    assert_eq!(core.macho_images()[0].uuid, Some(uuid));
    assert_eq!(
        core.macho_images()[0].path,
        Path::new("/usr/local/bin/demo")
    );

    // Anonymous executable segment reported cleanly.
    let anon = core.anonymous_code();
    assert_eq!(anon, vec![(0x2_0000_0000..0x2_0000_0004, false)]);
    let mut code = [0_u8; 4];
    core.read_saved(0x2_0000_0000, &mut code)
        .expect("read saved segment");
    assert_eq!(code, [0x1f, 0x20, 0x03, 0xd5]);
}

#[test]
fn addrable_bits_v3_and_plist_metadata_and_crashed_thread_reordering() {
    let mut builder = MachoCoreBuilder::default();
    builder.addrable_bits_v3 = Some(48);
    builder.process_metadata = Some(
        b"<plist><dict><key>pid</key><integer>314</integer><key>name</key><string>plist-proc</string><key>signal</key><integer>6</integer></dict></plist>"
            .to_vec(),
    );
    builder.threads = vec![
        TestThread {
            regs: aarch64::Registers {
                pc: 0xab7f_0000_1234_5678,
                ..aarch64::Registers::default()
            },
            exception: None,
            neon: None,
            tpidrro_flavor: None,
        },
        TestThread {
            regs: aarch64::Registers {
                pc: 0xcd7e_0000_8765_4321,
                ..aarch64::Registers::default()
            },
            // Alignment fault -> SIGBUS (10)
            exception: Some((0x1233, (0x24 << 26) | 0x21, 1)),
            neon: None,
            tpidrro_flavor: None,
        },
    ];

    let core = CoreDump::from_macho_bytes(builder.build().into()).expect("parse");
    assert_eq!(core.address_bits(), Some(48));
    assert_eq!(core.process.pid, 314);
    assert_eq!(core.process.name.as_ref(), "plist-proc");
    assert_eq!(
        core.threads[0].registers.program_counter(),
        VirtualAddress::new(0x0000_1234_5678)
    );
    assert_eq!(core.threads[0].signal.map(|s| s.number), Some(6));
    assert_eq!(core.threads[1].signal.map(|s| s.number), Some(10));
    assert_eq!(
        core.threads[1].signal.and_then(|s| s.fault_address),
        Some(0x1233)
    );
}

#[test]
fn kernel_core_fallback_scans_segments_for_macho_headers() {
    let exe_uuid = [0xaa; 16];
    let dyld_uuid = [0xbb; 16];
    let dylib_uuid = [0xcc; 16];

    let mut exe_page = make_minimal_macho_header(macho::MH_EXECUTE, exe_uuid, None);
    exe_page.resize(0x4000, 0);
    let mut dyld_page = make_minimal_macho_header(macho::MH_DYLINKER, dyld_uuid, None);
    dyld_page.resize(0x4000, 0);
    let mut dylib_page = make_minimal_macho_header(
        macho::MH_DYLIB,
        dylib_uuid,
        Some("/usr/lib/libcustom.dylib"),
    );
    dylib_page.resize(0x4000, 0);

    let builder = MachoCoreBuilder {
        threads: vec![TestThread::default()],
        segments: vec![
            TestSegment::rx(0x1_0000_0000, exe_page),
            TestSegment::rx(0x1_0008_0000, dyld_page),
            TestSegment::rx(0x1_0010_0000, dylib_page),
        ],
        ..MachoCoreBuilder::default()
    };

    let core = CoreDump::from_macho_bytes(builder.build().into()).expect("parse kernel core");
    let images = core.macho_images();
    assert_eq!(images.len(), 3);
    assert_eq!(images[0].filetype, Some(macho::MH_EXECUTE));
    assert_eq!(images[0].uuid, Some(exe_uuid));
    assert_eq!(images[1].filetype, Some(macho::MH_DYLINKER));
    assert_eq!(images[1].path, Path::new("/usr/lib/dyld"));
    assert_eq!(images[1].uuid, Some(dyld_uuid));
    assert_eq!(images[2].filetype, Some(macho::MH_DYLIB));
    assert_eq!(images[2].path, Path::new("/usr/lib/libcustom.dylib"));
    assert_eq!(images[2].uuid, Some(dylib_uuid));
}

#[test]
fn truncated_and_malformed_macho_cores_fail_cleanly() {
    // Truncated header
    assert!(matches!(
        CoreDump::from_macho_bytes(vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c].into()),
        Err(CoreError::Invalid(_))
    ));

    // Valid Mach-O executable (not MH_CORE)
    let bin = decompress_fixture(GOLDEN_BIN_ZST);
    assert!(macho_uuid(&bin).is_some());
    assert!(matches!(
        CoreDump::from_macho_bytes(bin.into()),
        Err(CoreError::Invalid(_))
    ));

    // Core with no LC_THREAD commands
    let empty_threads = MachoCoreBuilder {
        segments: vec![TestSegment::rw(0x10000, vec![0; 4096])],
        ..MachoCoreBuilder::default()
    };
    assert!(matches!(
        CoreDump::from_macho_bytes(empty_threads.build().into()),
        Err(CoreError::Invalid(_))
    ));

    // Overlapping segments rejected
    let overlapping = MachoCoreBuilder {
        threads: vec![TestThread::default()],
        segments: vec![
            TestSegment::rw(0x10000, vec![0; 0x2000]),
            TestSegment::rw(0x11000, vec![0; 0x2000]),
        ],
        ..MachoCoreBuilder::default()
    };
    assert!(matches!(
        CoreDump::from_macho_bytes(overlapping.build().into()),
        Err(CoreError::Invalid(_))
    ));

    // Truncated segment payload degrades cleanly to CoreMemoryError::Unavailable
    let valid = MachoCoreBuilder {
        threads: vec![TestThread::default()],
        segments: vec![TestSegment::rw(0x20000, vec![0x42; 0x1000])],
        ..MachoCoreBuilder::default()
    }
    .build();
    let truncated = valid[..valid.len() - 0x800].to_vec();
    let core = CoreDump::from_macho_bytes(truncated.into()).expect("truncated segment parses");
    let mem = CoreMemory::new(Arc::new(core), Vec::new());
    let mut head = [0_u8; 8];
    assert!(mem.read(0x20000, &mut head).is_ok());
    assert_eq!(head, [0x42; 8]);
    let mut tail = [0_u8; 8];
    assert!(matches!(
        mem.read(0x20c00, &mut tail),
        Err(CoreMemoryError::Unavailable)
    ));
}

#[tokio::test]
async fn golden_macho_core_opens_identically_cross_os() {
    let (dir, core_path, bin_path) = unpack_golden_fixture("golden");

    // Open via --module-path (not explicit executable) to test Mach-O UUID discovery!
    let options = CoreDumpOptions {
        core: core_path.clone(),
        executable: None,
        sysroot: None,
        module_paths: vec![dir.path().to_path_buf()],
        allow_module_mismatch: false,
        debug_files: DebugFileOptions::default(),
    };
    let debugger = Debugger::open_core(&options).expect("open golden Mach-O core");
    let handle = debugger.handle();

    let info = handle.core_dump().expect("core dump info");
    assert_eq!(info.process_id.get(), 4242);
    assert_eq!(info.process_name.as_ref(), "clang-c-o0-dsym");
    assert_eq!(info.arguments.as_ref(), "./clang-c-o0-dsym");
    assert_eq!(info.exception.as_ref().map(|e| e.code), Some(5)); // SIGTRAP
    assert_eq!(info.modules.len(), 1);
    match &info.modules[0].state {
        CoreModuleState::Loaded { identity, module } => {
            assert_eq!(*identity, ModuleIdentity::BuildId);
            assert_eq!(module.module.load_bias.get(), 0x0420_0000);
        }
        other => panic!("expected main module loaded via UUID, got {other:?}"),
    }

    // Verify 64-bit Darwin thread_id recovered from struct _pthread via TPIDRRO_EL0 & !7.
    let snap = handle.snapshot().await.expect("snapshot");
    assert_eq!(snap.threads.len(), 1);
    assert_eq!(snap.threads[0].id, ThreadId::new(0x0000_0001_0002_7059));
    assert_eq!(snap.threads[0].name.as_deref(), Some("main-thread"));

    // Verify 3-frame arm64 unwind (leaf_sum -> middle_compute -> main).
    let bt = handle.backtrace().await.expect("backtrace");
    let names: Vec<Option<&str>> = bt
        .frames
        .iter()
        .map(|f| f.function.as_ref().map(|fn_info| fn_info.name.as_ref()))
        .collect();
    assert_eq!(
        names,
        vec![Some("leaf_sum"), Some("middle_compute"), Some("main")]
    );
    assert_eq!(
        bt.frames[0].instruction,
        Some(VirtualAddress::new(0x1_0420_3ec0))
    );
    assert_eq!(
        bt.frames[1].instruction,
        Some(VirtualAddress::new(0x1_0420_3f04))
    );
    assert_eq!(
        bt.frames[2].instruction,
        Some(VirtualAddress::new(0x1_0420_3f74))
    );

    // Verify arm64 GPR + NEON registers.
    let regs = handle.registers().await.expect("registers");
    assert_eq!(regs.target, TargetDescription::AARCH64_MACOS);
    let reg_u64 = |name: &str| {
        let val = regs
            .registers
            .iter()
            .find(|r| r.register.name.as_ref() == name)
            .and_then(|r| r.bytes.as_deref())
            .expect("register present");
        u64::from_le_bytes(val.try_into().expect("8-byte register"))
    };
    let reg_u32 = |name: &str| {
        let val = regs
            .registers
            .iter()
            .find(|r| r.register.name.as_ref() == name)
            .and_then(|r| r.bytes.as_deref())
            .expect("register present");
        u32::from_le_bytes(val.try_into().expect("4-byte register"))
    };
    assert_eq!(reg_u64("x0"), (21 << 32) | 11);
    assert_eq!(reg_u64("x1"), 3);
    assert_eq!(reg_u64("x8"), 54);
    assert_eq!(reg_u64("pc"), 0x1_0420_3ec0);
    assert_eq!(reg_u64("lr"), 0x1_0420_3f04);
    assert_eq!(reg_u64("fp"), 0x1_6fdf_ee30);
    assert_eq!(reg_u64("sp"), 0x1_6fdf_ee10);
    assert_eq!(reg_u32("cpsr"), 0x6000_0000);
    assert_eq!(reg_u32("fpsr"), 0x10);
    assert_eq!(reg_u32("fpcr"), 0x20);
    let v0 = regs
        .registers
        .iter()
        .find(|r| r.register.name.as_ref() == "v0")
        .and_then(|r| r.bytes.as_deref())
        .expect("v0 present");
    let mut expected_v0 = [0_u8; 16];
    expected_v0[..8].copy_from_slice(&1_u64.to_le_bytes());
    expected_v0[8..].copy_from_slice(&0x1000_u64.to_le_bytes());
    assert_eq!(v0, &expected_v0);

    // Verify DWARF local variables in frame 0 (leaf_sum) via .dSYM.
    let vars0 = handle.variables().await.expect("frame 0 variables");
    let int_var = |vars: &crate::VariableSnapshot, name: &str| -> i128 {
        let var = vars
            .variables
            .iter()
            .find(|v| v.name.as_ref() == name)
            .unwrap_or_else(|| panic!("variable {name} not found"));
        match &var.state {
            VariableState::Available {
                value: VariableValue::Scalar(ScalarValue::Signed(n)),
                ..
            } => *n,
            other => panic!("unexpected state for {name}: {other:?}"),
        }
    };
    assert_eq!(int_var(&vars0, "scale"), 3);
    assert_eq!(int_var(&vars0, "acc"), 54);

    // Verify DWARF local variables in frame 1 (middle_compute).
    handle
        .select_frame(StackFrameId::new(1))
        .await
        .expect("select frame 1");
    let vars1 = handle.variables().await.expect("frame 1 variables");
    assert_eq!(int_var(&vars1, "a"), 11);
    assert_eq!(int_var(&vars1, "b"), 21);

    // Verify read-only FileBacking reads __TEXT from the verified binary even though
    // __TEXT pages are omitted from the modified-memory core dump.
    let instr = handle
        .read_memory(VirtualAddress::new(0x1_0420_3ec0), 4)
        .await
        .expect("read backed __TEXT instruction");
    assert_eq!(instr.bytes.as_ref(), &[0xe8, 0x07, 0x40, 0xf9]); // ldr x8, [sp, #0x8]

    debugger.shutdown().await.expect("shutdown");

    // Verify missing binary fails cleanly with CoreExecutableUnavailable.
    let missing_opts = CoreDumpOptions {
        core: core_path.clone(),
        executable: None,
        sysroot: None,
        module_paths: Vec::new(),
        allow_module_mismatch: false,
        debug_files: DebugFileOptions::default(),
    };
    assert!(matches!(
        Debugger::open_core(&missing_opts),
        Err(Error::CoreExecutableUnavailable(_))
    ));

    // Verify mismatched UUID fails cleanly unless allow_module_mismatch is true.
    let mut bad_bin = fs::read(&bin_path).expect("read bin");
    let orig_uuid = macho_uuid(&bad_bin).expect("uuid");
    let uuid_pos = bad_bin
        .windows(16)
        .position(|w| w == orig_uuid)
        .expect("locate uuid bytes");
    bad_bin[uuid_pos] ^= 0xff;
    let bad_path = dir.path().join("bad-uuid-bin");
    fs::write(&bad_path, &bad_bin).expect("write bad uuid bin");

    let mismatch_opts = CoreDumpOptions {
        core: core_path,
        executable: Some(bad_path),
        sysroot: None,
        module_paths: Vec::new(),
        allow_module_mismatch: false,
        debug_files: DebugFileOptions::default(),
    };
    assert!(matches!(
        Debugger::open_core(&mismatch_opts),
        Err(Error::CoreModuleMismatch { .. })
    ));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn golden_macho_core_matches_lldb_oracle_on_macos() {
    let lldb_path = Path::new("/usr/bin/lldb");
    if !lldb_path.exists() {
        eprintln!("warning: /usr/bin/lldb not found; skipping Mach-O core lldb oracle test");
        return;
    }

    let (_dir, core_path, bin_path) = unpack_golden_fixture("lldb-oracle");
    let output = std::process::Command::new("/usr/bin/lldb")
        .env_remove("DEVELOPER_DIR")
        .env_remove("SDKROOT")
        .stdin(std::process::Stdio::null())
        .args(["--no-lldbinit", "--batch"])
        .arg(&bin_path)
        .arg("-c")
        .arg(&core_path)
        .args([
            "-o",
            "bt",
            "-o",
            "register read pc lr fp sp x0 x1 x8",
            "-o",
            "frame variable",
        ])
        .output()
        .expect("run /usr/bin/lldb");
    if !output.status.success() {
        eprintln!(
            "warning: /usr/bin/lldb returned {:?} ({}); skipping oracle comparison",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("leaf_sum"),
        "lldb bt missing leaf_sum:\n{stdout}"
    );
    assert!(
        stdout.contains("middle_compute"),
        "lldb bt missing middle_compute:\n{stdout}"
    );
    assert!(stdout.contains("main"), "lldb bt missing main:\n{stdout}");
    assert!(
        stdout.contains("acc = 54"),
        "lldb locals missing acc = 54:\n{stdout}"
    );
    assert!(
        stdout.contains("scale = 3"),
        "lldb locals missing scale = 3:\n{stdout}"
    );

    // Compare against microscope open_core on the exact same files.
    let options = CoreDumpOptions {
        core: core_path,
        executable: Some(bin_path),
        sysroot: None,
        module_paths: Vec::new(),
        allow_module_mismatch: false,
        debug_files: DebugFileOptions::default(),
    };
    let debugger = Debugger::open_core(&options).expect("open_core");
    let handle = debugger.handle();
    let bt = handle.backtrace().await.expect("backtrace");
    let regs = handle.registers().await.expect("registers");
    let pc = regs
        .registers
        .iter()
        .find(|r| r.register.name.as_ref() == "pc")
        .and_then(|r| r.bytes.as_deref())
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .expect("pc");
    assert!(
        stdout.contains(&format!("{pc:#018x}")),
        "lldb pc mismatch:\n{stdout}"
    );
    assert_eq!(
        bt.frames[0].function.as_ref().map(|f| f.name.as_ref()),
        Some("leaf_sum")
    );
    assert_eq!(
        bt.frames[1].function.as_ref().map(|f| f.name.as_ref()),
        Some("middle_compute")
    );
    assert_eq!(
        bt.frames[2].function.as_ref().map(|f| f.name.as_ref()),
        Some("main")
    );
    debugger.shutdown().await.expect("shutdown");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_lldb_save_core_matches_microscope_open_core() {
    let lldb_path = Path::new("/usr/bin/lldb");
    if !lldb_path.exists() {
        eprintln!("warning: /usr/bin/lldb not found; skipping live lldb save-core test");
        return;
    }

    // Check whether Developer Mode is enabled so debugserver does not hang waiting for
    // an interactive macOS GUI authorization dialog in headless environments.
    if let Ok(status) = std::process::Command::new("/usr/sbin/DevToolsSecurity")
        .arg("-status")
        .output()
    {
        let text = String::from_utf8_lossy(&status.stdout);
        if text.contains("disabled") {
            eprintln!(
                "warning: macOS Developer Mode is disabled (`DevToolsSecurity -status`); \
                 skipping live /usr/bin/lldb process save-core test"
            );
            return;
        }
    }

    let (dir, _, bin_path) = unpack_golden_fixture("live-save-core");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = fs::metadata(&bin_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin_path, perms).expect("chmod +x");
    }

    let live_core = dir.path().join("live.core");
    let save_cmd = format!(
        "process save-core --style modified-memory {}",
        live_core.display()
    );
    let output = std::process::Command::new("/usr/bin/lldb")
        .env_remove("DEVELOPER_DIR")
        .env_remove("SDKROOT")
        .stdin(std::process::Stdio::null())
        .args(["--no-lldbinit", "--batch"])
        .args(["-o", "b leaf_sum"])
        .args(["-o", "run"])
        .args(["-o", "bt"])
        .args(["-o", "register read pc lr fp sp x0 x1"])
        .args(["-o", "frame variable"])
        .args(["-o", &save_cmd])
        .args(["-o", "kill"])
        .arg(&bin_path)
        .output()
        .expect("run /usr/bin/lldb live save-core");

    if !output.status.success() || !live_core.exists() {
        eprintln!(
            "warning: live /usr/bin/lldb process save-core did not produce a core ({:?}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let options = CoreDumpOptions {
        core: live_core,
        executable: Some(bin_path),
        sysroot: None,
        module_paths: Vec::new(),
        allow_module_mismatch: false,
        debug_files: DebugFileOptions::default(),
    };
    let debugger = Debugger::open_core(&options).expect("open live lldb core");
    let handle = debugger.handle();

    let bt = handle.backtrace().await.expect("backtrace");
    assert_eq!(
        bt.frames[0].function.as_ref().map(|f| f.name.as_ref()),
        Some("leaf_sum")
    );
    assert_eq!(
        bt.frames[1].function.as_ref().map(|f| f.name.as_ref()),
        Some("middle_compute")
    );
    assert_eq!(
        bt.frames[2].function.as_ref().map(|f| f.name.as_ref()),
        Some("main")
    );

    let regs = handle.registers().await.expect("registers");
    let pc = regs
        .registers
        .iter()
        .find(|r| r.register.name.as_ref() == "pc")
        .and_then(|r| r.bytes.as_deref())
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .expect("pc");
    assert!(
        stdout.contains(&format!("{pc:#018x}")),
        "live lldb PC does not match microscope open_core PC {pc:#018x}:\n{stdout}"
    );

    let vars = handle.variables().await.expect("frame 0 variables");
    let scale = vars
        .variables
        .iter()
        .find(|v| v.name.as_ref() == "scale")
        .expect("scale local");
    assert!(matches!(
        scale.state,
        VariableState::Available {
            value: VariableValue::Scalar(ScalarValue::Signed(3)),
            ..
        }
    ));

    debugger.shutdown().await.expect("shutdown");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn fuzz_macho_core_never_panics_on_arbitrary_bytes(data in prop::collection::vec(any::<u8>(), 0..2048)) {
        fuzz(&data);
    }

    #[test]
    fn fuzz_macho_core_never_panics_on_mutated_valid_core(
        flips in prop::collection::vec((any::<usize>(), any::<u8>()), 1..16),
        truncate_to in 0_usize..2048,
    ) {
        let mut bytes = MachoCoreBuilder {
            threads: vec![TestThread::default()],
            segments: vec![TestSegment::rw(0x10000, vec![0xaa; 256])],
            addrable_bits_v4: Some((47, 47)),
            process_metadata: Some(br#"{"pid":123,"threads":[{"thread_id":42}]}"#.to_vec()),
            ..MachoCoreBuilder::default()
        }
        .build();
        if !bytes.is_empty() {
            for (idx, val) in flips {
                let pos = idx % bytes.len();
                bytes[pos] = val;
            }
            bytes.truncate(truncate_to.min(bytes.len()));
        }
        fuzz(&bytes);
    }
}
