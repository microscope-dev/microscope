//! Live macOS unit tests for [`MacosTask`], embedded preload handoff,
//! `dyld_all_image_infos`, page-batched code patching, Mach-O TLV resolution,
//! Section 2 refusal diagnostics, and zero Mach port leaks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::protocol::LaunchOptions;

use super::dyld::read_dyld_snapshot;
use super::sys::{self, ReceiveRight};
use super::task::{MacosTask, classify_binary_refusal, classify_pid_refusal};
use super::threads::{list_threads, read_registers};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-task-test-{}-{tag}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn compile_c(dir: &Path, name: &str, src: &str) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let bin = dir.join(name);
    fs::write(&c_path, src).expect("write C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-O0", "-g"])
        .arg(&c_path)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed for {name}");
    bin
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end live preload handoff test"
)]
fn preload_handoff_grants_full_task_control_and_leaks_zero_ports() {
    let dir = temp_dir("handoff");
    let bin = compile_c(
        &dir,
        "hello",
        r"
#include <stdint.h>
volatile uint64_t g_magic = 0x1122334455667788ULL;
__attribute__((noinline)) int add_one(int x) { return x + 1; }
int main(void) {
    return (add_one(41) == 42 && g_magic == 0xdeadbeefcafebabeULL) ? 0 : 7;
}
",
    );

    // Load debuginfo before snapshotting Mach ports so one-time rayon pool
    // thread creation does not pollute MacosTask port-leak accounting.
    let info = crate::debug_info::load_module(
        &bin,
        crate::ModuleImageId::new(1),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load Mach-O debuginfo");

    let before_ports = sys::snapshot_mach_ports();
    {
        let handoff_port = ReceiveRight::allocate().expect("allocate handoff port");
        let super::task::PreloadSpawn {
            mut child,
            task,
            other_handoffs,
        } = MacosTask::spawn_with_preload(&bin, LaunchOptions::default(), &handoff_port, &[], true)
            .expect("spawn with embedded preload");
        assert!(other_handoffs.is_empty());

        // Child is paused inside libmicroscope_preload.dylib constructor before main().
        let threads = list_threads(&task).expect("list threads");
        assert_eq!(threads.len(), 1);
        assert_ne!(threads[0].thread_id, 0);
        assert_ne!(threads[0].tsd_base, 0);

        let regs = read_registers(&threads[0].port).expect("read arm64 registers");
        assert_ne!(regs.program_counter().get(), 0);
        assert_ne!(regs.stack_pointer(), 0);

        // dyld snapshot hides libmicroscope_preload.dylib by default, shows it if requested.
        let hidden = read_dyld_snapshot(&task, false).expect("dyld snapshot (hidden)");
        let shown = read_dyld_snapshot(&task, true).expect("dyld snapshot (shown)");
        assert!(
            !hidden.images.iter().any(|img| img
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("libmicroscope_preload.dylib"))),
            "preload dylib must be hidden from user module lists"
        );
        assert!(
            shown.images.iter().any(|img| img
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("libmicroscope_preload.dylib"))),
            "preload dylib must be loaded in the target"
        );
        assert!(
            hidden.notifier_address.is_some(),
            "dyld_image_notifier present"
        );

        // Locate main binary load address and verify memory read/write + 16 KiB code patch.
        let main_img = hidden
            .images
            .iter()
            .find(|img| img.path.file_name() == bin.file_name())
            .expect("main executable in dyld snapshot");
        let magic_bytes = task
            .read_u32(main_img.load_address)
            .expect("read MH_MAGIC_64");
        assert_eq!(magic_bytes, 0xfeed_facf);

        let slide = main_img
            .load_address
            .wrapping_sub(info.image.address_range().start.get());

        let g_magic_sym = info
            .image
            .symbols_named("g_magic")
            .next()
            .expect("g_magic symbol");
        let g_magic_va = g_magic_sym.address().get().wrapping_add(slide);
        assert_eq!(
            task.read_u64(g_magic_va).expect("read g_magic"),
            0x1122_3344_5566_7788
        );
        task.write_memory(g_magic_va, &0xdead_beef_cafe_babe_u64.to_le_bytes())
            .expect("write g_magic");
        assert_eq!(
            task.read_u64(g_magic_va).expect("re-read g_magic"),
            0xdead_beef_cafe_babe
        );

        // Verify page-batched icache-flushed patch_instructions on add_one (patch -> restore).
        let add_one_sym = info
            .image
            .symbols_named("add_one")
            .next()
            .expect("add_one symbol");
        let add_one_va = add_one_sym.address().get().wrapping_add(slide);
        let orig_insn = task
            .read_u32(add_one_va)
            .expect("read orig insn")
            .to_le_bytes();
        let brk_insn = crate::arch::aarch64::BREAKPOINT_OPCODE_BYTES;
        task.patch_instructions(&[(add_one_va, &brk_insn)])
            .expect("patch brk #0");
        assert_eq!(
            task.read_u32(add_one_va).expect("read brk"),
            u32::from_le_bytes(brk_insn)
        );
        task.patch_instructions(&[(add_one_va, &orig_insn)])
            .expect("restore orig insn");
        assert_eq!(
            task.read_u32(add_one_va).expect("read restored"),
            u32::from_le_bytes(orig_insn)
        );

        // Release preload barrier -> child runs main() and exits 0 (proving g_magic write + restored code).
        task.release_preload().expect("release preload");
        let status = child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {status}");
    }
    let after_ports = sys::snapshot_mach_ports();
    assert_eq!(
        before_ports, after_ports,
        "MacosTask preload handoff leaked Mach port rights or urefs"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A page cannot be executed while it is patched, and the program may be running in it.
#[test]
fn patching_a_page_that_threads_run_in_leaves_them_alive() {
    let dir = temp_dir("patch-running");
    let bin = compile_c(
        &dir,
        "busy",
        r"
#include <pthread.h>
volatile int g_done = 0;
__attribute__((noinline)) int spin(int x) { return x + 1; }
__attribute__((noinline)) int patched(int x) { return x + 2; }
static void *run(void *arg) {
    while (!g_done) spin(1);
    return arg;
}
int main(void) {
    pthread_t threads[3];
    for (int i = 0; i < 3; i++) pthread_create(&threads[i], 0, run, 0);
    for (int i = 0; i < 3; i++) pthread_join(threads[i], 0);
    return patched(1) - 3;
}
",
    );
    let info = crate::debug_info::load_module(
        &bin,
        crate::ModuleImageId::new(1),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load the debug information");

    let handoff_port = ReceiveRight::allocate().expect("allocate handoff port");
    let super::task::PreloadSpawn {
        mut child, task, ..
    } = MacosTask::spawn_with_preload(&bin, LaunchOptions::default(), &handoff_port, &[], true)
        .expect("spawn busy");
    let images = read_dyld_snapshot(&task, false).expect("dyld snapshot");
    let image = images
        .images
        .iter()
        .find(|image| image.path.file_name() == bin.file_name())
        .expect("the main image");
    let slide = image
        .load_address
        .wrapping_sub(info.image.address_range().start.get());
    let address = |name: &str| {
        let symbol = info.image.symbols_named(name).next().expect("a symbol");
        symbol.address().get().wrapping_add(slide)
    };
    let patched = address("patched");
    let original = task.read_u32(patched).expect("read the code").to_le_bytes();

    task.release_preload().expect("release");
    while list_threads(&task).expect("list threads").len() < 4 {
        std::thread::yield_now();
    }

    for _ in 0..20 {
        for bytes in [crate::arch::aarch64::BREAKPOINT_OPCODE_BYTES, original] {
            task.patch_instructions(&[(patched, &bytes)])
                .expect("patch a page in use");
        }
    }

    task.write_memory(address("g_done"), &1_i32.to_le_bytes())
        .expect("end the threads");
    let status = child.wait().expect("wait for the program");
    assert!(status.success(), "the program ended with {status}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn macho_tlv_resolution_matches_live_thread_local_address() {
    let dir = temp_dir("tlv");
    let bin = compile_c(
        &dir,
        "tlv_probe",
        r#"
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>
_Thread_local uint64_t g_tls_val = 0x13572468ace01234ULL;
_Thread_local uint64_t g_tls_second = 0x9988776655443322ULL;
int main(void) {
    g_tls_val += 1;
    g_tls_second += 2;
    printf("%p %p\n", (void*)&g_tls_val, (void*)&g_tls_second);
    fflush(stdout);
    usleep(500000); // sleep-ok: parked
    return 0;
}
"#,
    );

    let handoff_port = ReceiveRight::allocate().expect("allocate handoff port");
    let super::task::PreloadSpawn {
        mut child, task, ..
    } = MacosTask::spawn_with_preload(&bin, LaunchOptions::default(), &handoff_port, &[], true)
        .expect("spawn tlv_probe");

    let hidden = read_dyld_snapshot(&task, false).expect("dyld snapshot");
    let main_img = hidden
        .images
        .iter()
        .find(|img| img.path.file_name() == bin.file_name())
        .expect("main image");
    let info = crate::debug_info::load_module(
        &bin,
        crate::ModuleImageId::new(1),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load tlv_probe debuginfo");
    let slide = main_img
        .load_address
        .wrapping_sub(info.image.address_range().start.get());
    let first_sym = info
        .image
        .symbols_named("g_tls_val")
        .next()
        .expect("g_tls_val TLV descriptor symbol");
    let first_va = first_sym.address().get().wrapping_add(slide);

    let second_sym = info
        .image
        .symbols_named("g_tls_second")
        .next()
        .expect("g_tls_second TLV descriptor symbol");
    let second_va = second_sym.address().get().wrapping_add(slide);

    // Let main() initialize both TLVs and sleep briefly.
    task.release_preload().expect("release");
    std::thread::sleep(std::time::Duration::from_millis(120)); // sleep-ok: workload

    let suspended = task.suspend().expect("suspend tlv_probe");
    let threads = list_threads(&task).expect("list threads");
    let resolved_first = crate::debug_info::macho::resolve_macho_tlv(
        crate::Architecture::Aarch64,
        first_va,
        threads[0].tsd_base,
        |va, buf| task.read_memory_exact(va, buf).is_ok(),
    )
    .expect("resolve Mach-O TLV 1");
    let live_first = task
        .read_u64(resolved_first)
        .expect("read live TLV 1 value");
    assert_eq!(live_first, 0x1357_2468_ace0_1235);

    let resolved_second = crate::debug_info::macho::resolve_macho_tlv(
        crate::Architecture::Aarch64,
        second_va,
        threads[0].tsd_base,
        |va, buf| task.read_memory_exact(va, buf).is_ok(),
    )
    .expect("resolve Mach-O TLV 2");
    let live_second = task
        .read_u64(resolved_second)
        .expect("read live TLV 2 value");
    assert_eq!(live_second, 0x9988_7766_5544_3324);
    drop(suspended);

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn refusal_diagnostics_classify_apple_platform_and_hardened_binaries() {
    // 1. Apple platform binary (/bin/sleep) on disk and live PID.
    let bin_refusal = classify_binary_refusal(std::path::Path::new("/bin/sleep"))
        .expect("/bin/sleep must be refused");
    assert!(
        bin_refusal.contains("CS_PLATFORM_BINARY"),
        "expected CS_PLATFORM_BINARY in: {bin_refusal}"
    );
    let mut sleep_child = Command::new("/bin/sleep")
        .arg("5")
        .spawn()
        .expect("spawn /bin/sleep");
    let pid_refusal = classify_pid_refusal(sleep_child.id());
    assert!(
        pid_refusal.contains("CS_PLATFORM_BINARY")
            && pid_refusal.contains("System Integrity Protection"),
        "unexpected /bin/sleep PID refusal: {pid_refusal}"
    );
    let _ = sleep_child.kill();
    let _ = sleep_child.wait();

    // 2. Hardened ad-hoc binary without get-task-allow.
    let dir = temp_dir("hardened");
    let bin = compile_c(&dir, "hardened_bin", "int main(void) { return 0; }\n");
    let status = Command::new("rcodesign")
        .args(["sign", "--code-signature-flags", "runtime"])
        .arg(&bin)
        .status()
        .expect("rcodesign hardened");
    assert!(status.success(), "rcodesign runtime sign failed");
    let hardened_refusal = classify_binary_refusal(&bin).expect("hardened binary must be refused");
    assert!(
        hardened_refusal.contains("hardened runtime")
            && hardened_refusal.contains("get-task-allow"),
        "unexpected hardened refusal: {hardened_refusal}"
    );

    // 3. Plain ad-hoc binary PID refusal message contains the exact 4-bullet Section 2 remediation.
    let plain_bin = compile_c(
        &dir,
        "plain_bin",
        // sleep-ok: parked
        "#include <unistd.h>\nint main(void) { sleep(5); return 0; }\n",
    );
    let mut plain_child = Command::new(&plain_bin).spawn().expect("spawn plain_bin");
    std::thread::sleep(std::time::Duration::from_millis(30)); // sleep-ok: workload
    let plain_refusal = classify_pid_refusal(plain_child.id());
    assert!(
        plain_refusal.contains("Target is ad-hoc signed without get-task-allow")
            && plain_refusal.contains("sudo microscope debug --pid"),
        "unexpected plain refusal: {plain_refusal}"
    );
    let _ = plain_child.kill();
    let _ = plain_child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn refusal_diagnostics_allow_hardened_binary_with_preload_entitlements() {
    let dir = temp_dir("refusal-preload-entitlements");

    // Hardened binary with allow-dyld-environment-variables + disable-library-validation
    // (like official signed Bun) is allowed for preload launch, while having only one is refused.
    let both_ent = dir.join("both.plist");
    fs::write(
        &both_ent,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-dyld-environment-variables</key><true/>
  <key>com.apple.security.cs.disable-library-validation</key><true/>
</dict></plist>"#,
    )
    .expect("write both entitlements");
    let both_bin = compile_c(
        &dir,
        "hardened_preload_ok",
        "int main(void) { return 0; }\n",
    );
    let status = Command::new("rcodesign")
        .args([
            "sign",
            "--code-signature-flags",
            "runtime",
            "--entitlements-xml-file",
        ])
        .arg(&both_ent)
        .arg(&both_bin)
        .status()
        .expect("rcodesign both entitlements");
    assert!(status.success(), "rcodesign both entitlements failed");
    assert!(
        classify_binary_refusal(&both_bin).is_none(),
        "hardened binary with allow-dyld-environment-variables + disable-library-validation should be launchable"
    );

    let one_ent = dir.join("one.plist");
    fs::write(
        &one_ent,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-dyld-environment-variables</key><true/>
</dict></plist>"#,
    )
    .expect("write one entitlement");
    let one_bin = compile_c(
        &dir,
        "hardened_preload_one",
        "int main(void) { return 0; }\n",
    );
    let status = Command::new("rcodesign")
        .args([
            "sign",
            "--code-signature-flags",
            "runtime",
            "--entitlements-xml-file",
        ])
        .arg(&one_ent)
        .arg(&one_bin)
        .status()
        .expect("rcodesign one entitlement");
    assert!(status.success(), "rcodesign one entitlement failed");
    assert!(
        classify_binary_refusal(&one_bin).is_some(),
        "hardened binary missing disable-library-validation must still be refused"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shebang_env_bypass_resolves_interpreter_directly() {
    let dir = temp_dir("shebang");
    let script = dir.join("run.sh");
    fs::write(&script, "#!/usr/bin/env sh\necho hi\n").expect("write script");
    let (interp, args) =
        crate::backend::resolve_shebang_env_command(&script, &[std::ffi::OsString::from("arg1")])
            .expect("resolve #!/usr/bin/env sh");
    assert_eq!(interp.file_name().and_then(|n| n.to_str()), Some("sh"));
    assert_eq!(args.len(), 2);
    assert_eq!(args[0], script.as_os_str());
    assert_eq!(args[1], "arg1");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dyld_snapshot_reads_main_executable_under_minimal_environment() {
    let dir = temp_dir("minimal-env");
    let bin = compile_c(&dir, "min_env_app", "int main(void) { return 0; }\n");
    let mut cmd = Command::new(&bin);
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    let handoff_port = ReceiveRight::allocate().expect("allocate handoff port");
    let mut launched = MacosTask::spawn_command_with_preload(cmd, &bin, &handoff_port, &[], true)
        .expect("spawn_command_with_preload under minimal env");
    let snap = read_dyld_snapshot(&launched.task, false).expect("read_dyld_snapshot");
    let has_main = snap.images.iter().any(|img| {
        img.path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "min_env_app")
    });
    let _ = launched.task.release_preload();
    let status = launched.child.wait().expect("wait child");
    assert!(status.success(), "child exited with {status:?}");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        has_main,
        "main executable must be present in dyld snapshot even when its stack path is near a page boundary; got {:?}",
        snap.images
    );
}

#[test]
fn dyld_snapshot_includes_dyld_loader_image() {
    let dir = temp_dir("dyld-self");
    let bin = compile_c(&dir, "dyld_self_app", "int main(void) { return 0; }\n");
    let handoff_port = ReceiveRight::allocate().expect("allocate handoff port");
    let mut launched =
        MacosTask::spawn_command_with_preload(Command::new(&bin), &bin, &handoff_port, &[], true)
            .expect("spawn_command_with_preload");
    let snap = read_dyld_snapshot(&launched.task, false).expect("read_dyld_snapshot");
    let has_dyld = snap.images.iter().any(|img| {
        img.load_address != 0
            && img
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "dyld")
    });
    let _ = launched.task.release_preload();
    let status = launched.child.wait().expect("wait child");
    assert!(status.success(), "child exited with {status:?}");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        has_dyld,
        "dyld snapshot must include dyld itself so outermost start frames symbolize; got {:?}",
        snap.images
    );
}

#[test]
fn sign_sh_debugger_hardened_preserves_dyld_environment_variables() {
    let dir = temp_dir("dyld-env");
    let bin = compile_c(
        &dir,
        "print_dyld_env",
        r#"
#include <stdio.h>
#include <stdlib.h>
int main(void) {
    const char *v = getenv("DYLD_LIBRARY_PATH");
    printf("%s\n", v ? v : "");
    return 0;
}
"#,
    );
    let sign_sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/sign.sh");
    let sign_status = Command::new(&sign_sh)
        .args(["--debugger", "--hardened"])
        .arg(&bin)
        .status()
        .expect("run scripts/sign.sh --debugger --hardened");
    assert!(sign_status.success(), "scripts/sign.sh failed");

    let output = Command::new(&bin)
        .env("DYLD_LIBRARY_PATH", "/tmp/microscope-dyld-test")
        .output()
        .expect("run signed hardened binary");
    assert!(output.status.success(), "signed binary failed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        stdout.trim(),
        "/tmp/microscope-dyld-test",
        "hardened binary signed with --debugger must preserve DYLD_* env vars"
    );
}
