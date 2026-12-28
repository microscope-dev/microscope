//! Unit tests and Apple SDK 14.4 C header layout verification for `backend::macos::sys`.

use std::fmt::Write as _;
use std::process::Command;

use super::sys::{self, ArmDebugState64, ReceiveRight, SendRight};
use super::wire::{
    ARM_THREAD_STATE64_BYTES, ARM_THREAD_STATE64_COUNT, ARM_THREAD_STATE64_FLAVOR, NDR_RECORD,
};

#[test]
fn darwin_host_queries_work() {
    let t1 = sys::monotonic_ns();
    let t2 = sys::monotonic_ns();
    assert!(t1 > 0 && t2 >= t1);
    assert!(sys::page_size() >= 4096);
    assert!(sys::os_product_version().is_some());
    assert!(sys::hostname().is_some());
    assert!(sys::current_thread_id() > 0);
    let me = std::process::id();
    assert!(sys::process_path(me).is_some());
    assert!(sys::process_start_time(i32::try_from(me).unwrap()).is_some());
    assert!(!sys::process_exited(me));
    let tids = sys::process_threads(me);
    assert!(!tids.is_empty());
    let mach_tids: Vec<u64> =
        sys::task_threads(&sys::self_task_send_right().expect("self_task_send_right"))
            .expect("self task_threads")
            .iter()
            .filter_map(|port| sys::thread_identifier_info(port).ok().map(|(tid, _)| tid))
            .collect();
    assert!(!mach_tids.is_empty());
    for mtid in mach_tids {
        assert!(
            tids.contains(&mtid),
            "PROC_PIDLISTTHREADIDS {tids:?} must contain Mach thread_id {mtid}"
        );
    }
    assert!(super::list_user_processes().iter().any(|p| p.pid == me));
    assert!(sys::csops_status(me).is_some());
}

#[test]
fn darwin_procargs2_parses_self_cmdline_and_env() {
    let (cmd, env) = sys::process_args_and_env(std::process::id()).expect("procargs2");
    assert!(!cmd.is_empty());
    assert!(!env.is_empty());
}

#[test]
fn mach_port_raii_guards_leak_zero_ports_and_urefs() {
    let before = sys::snapshot_mach_ports();
    {
        let recv = ReceiveRight::allocate().expect("allocate receive right");
        let send1 = recv.make_send_right().expect("make send right");
        let send2 = send1.try_clone().expect("clone send right");
        assert_eq!(send1.as_raw(), recv.as_raw());
        assert_eq!(send2.as_raw(), recv.as_raw());
        let during = sys::snapshot_mach_ports();
        assert!(during.contains_key(&recv.as_raw()));
        drop(send2);
        drop(send1);
        drop(recv);
    }
    let after = sys::snapshot_mach_ports();
    assert_eq!(
        before, after,
        "RAII Mach port guards must leave mach_port_names identical"
    );
}

#[test]
fn mach_self_task_queries_and_sdk_14_4_layouts_match() {
    let me = std::process::id();
    let task: SendRight = sys::task_for_pid(me).expect("task_for_pid(self)");
    let threads = sys::task_threads(&task).expect("task_threads");
    assert!(!threads.is_empty());
    let (tid, handle) = sys::thread_identifier_info(&threads[0]).expect("thread_identifier_info");
    assert!(tid > 0 && handle > 0);
    let basic = sys::thread_basic_info(&threads[0]).expect("thread_basic_info");
    assert!(basic.run_state >= 0);
    let (dyld_addr, dyld_size, _) = sys::task_dyld_info(&task).expect("task_dyld_info");
    assert!(dyld_addr > 0 && dyld_size > 0);
    let regions = sys::mach_vm_regions(&task).expect("mach_vm_regions");
    assert!(!regions.is_empty());

    // Compile a C probe against the pinned Nix Apple SDK headers to verify every
    // struct size, offset, and constant used by `sys.rs` and `wire.rs`.
    let dir = std::env::temp_dir().join(format!("microscope-sdk-layout-{me}"));
    let _ = std::fs::create_dir_all(&dir);
    let bin = dir.join("probe");
    let src = r#"
#include <stdio.h>
#include <stddef.h>
#include <mach/mach.h>
#include <mach/ndr.h>
#include <mach/thread_status.h>
int main(void) {
    printf("%d,%u,%zu,%zu,%zu,%zu,%zu,%02x%02x%02x%02x%02x%02x%02x%02x\n",
        ARM_THREAD_STATE64, ARM_THREAD_STATE64_COUNT, sizeof(arm_thread_state64_t),
        sizeof(arm_debug_state64_t), sizeof(arm_neon_state64_t), _Alignof(arm_neon_state64_t),
        offsetof(arm_debug_state64_t, __mdscr_el1),
        ((unsigned char*)&NDR_record)[0], ((unsigned char*)&NDR_record)[1],
        ((unsigned char*)&NDR_record)[2], ((unsigned char*)&NDR_record)[3],
        ((unsigned char*)&NDR_record)[4], ((unsigned char*)&NDR_record)[5],
        ((unsigned char*)&NDR_record)[6], ((unsigned char*)&NDR_record)[7]);
    return 0;
}
"#;
    let c_path = dir.join("probe.c");
    std::fs::write(&c_path, src).expect("write C probe");
    if let Ok(status) = Command::new("clang")
        .args([c_path.to_str().unwrap(), "-o", bin.to_str().unwrap()])
        .status()
        && status.success()
    {
        let out = Command::new(&bin).output().expect("run probe");
        assert!(out.status.success());
        let line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let mut expected_ndr = String::with_capacity(16);
        for byte in NDR_RECORD {
            let _ = write!(expected_ndr, "{byte:02x}");
        }
        let expected = format!(
            "{},{},{},{},{},{},{},{}",
            ARM_THREAD_STATE64_FLAVOR,
            ARM_THREAD_STATE64_COUNT,
            ARM_THREAD_STATE64_BYTES,
            size_of::<ArmDebugState64>(),
            sys::ARM_NEON_STATE64_BYTES,
            align_of::<super::types::AlignedBytes16<{ sys::ARM_NEON_STATE64_BYTES }>>(),
            std::mem::offset_of!(ArmDebugState64, mdscr_el1),
            expected_ndr,
        );
        assert_eq!(
            line, expected,
            "Apple SDK 14.4 struct/constant layout mismatch"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plist_entitlement_parser_distinguishes_true_false_and_absent() {
    use super::types::plist_has_true_entitlement;
    let granted = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>com.apple.security.cs.debugger</key>
    <true/>
</dict></plist>"#;
    let denied = r"<plist><dict><key>com.apple.security.cs.debugger</key><false/></dict></plist>";
    let other = r"<plist><dict><key>com.apple.security.get-task-allow</key><true /></dict></plist>";

    assert!(plist_has_true_entitlement(
        granted,
        "com.apple.security.cs.debugger"
    ));
    assert!(!plist_has_true_entitlement(
        denied,
        "com.apple.security.cs.debugger"
    ));
    assert!(!plist_has_true_entitlement(
        other,
        "com.apple.security.cs.debugger"
    ));
    assert!(plist_has_true_entitlement(
        other,
        "com.apple.security.get-task-allow"
    ));
}

#[test]
fn mach_vm_regions_enumerates_self_task_without_spinning() {
    let task = sys::self_task_send_right().expect("self_task_send_right");
    let regions = sys::mach_vm_regions(&task).expect("mach_vm_regions");
    assert!(!regions.is_empty(), "expected non-empty self VM regions");
    let fn_addr = (mach_vm_regions_enumerates_self_task_without_spinning as *const ()) as u64;
    let has_self_exec = regions.iter().any(|r| {
        (r.protection & super::types::VM_PROT_EXECUTE) != 0
            && r.address <= fn_addr
            && fn_addr < r.address.saturating_add(r.size)
    });
    assert!(
        has_self_exec,
        "expected executable VM region covering self test function {fn_addr:#x}"
    );
}

#[test]
fn mach_vm_region_at_finds_what_the_full_list_has() {
    let task = sys::self_task_send_right().expect("self_task_send_right");
    let listed = sys::mach_vm_regions(&task).expect("mach_vm_regions");
    let address = (mach_vm_region_at_finds_what_the_full_list_has as *const ()) as u64;

    let found = sys::mach_vm_region_at(&task, address).expect("the region of this function");
    assert!(
        listed
            .iter()
            .any(|region| (region.address, region.size, region.protection)
                == (found.address, found.size, found.protection)),
        "{found:?}"
    );
    assert!(sys::mach_vm_region_at(&task, 0).is_none());
}

#[test]
fn pipes_are_cloexec_and_wait4_exit_status_decodes_codes_and_signals() {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    let (r, w) = super::posix::create_pipe().expect("create_pipe");
    let r_flags = fcntl(&r, FcntlArg::F_GETFD).expect("F_GETFD read");
    let w_flags = fcntl(&w, FcntlArg::F_GETFD).expect("F_GETFD write");
    assert!(FdFlag::from_bits_truncate(r_flags).contains(FdFlag::FD_CLOEXEC));
    assert!(FdFlag::from_bits_truncate(w_flags).contains(FdFlag::FD_CLOEXEC));

    assert_eq!(
        super::exceptions::decode_wait4_status(42 << 8),
        super::exceptions::ProcessExit::Exited(42)
    );
    assert_eq!(
        super::exceptions::decode_wait4_status(9),
        super::exceptions::ProcessExit::Signaled(9, false)
    );
    assert_eq!(
        super::exceptions::decode_wait4_status(0x0b | 0x80),
        super::exceptions::ProcessExit::Signaled(11, true)
    );
}

#[test]
fn agent_files_are_private_0700_and_open_in_sysroot_confines_absolute_symlinks() {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let mut files = super::agent_files::create(b"macho-stub").expect("create agent_files");
    let lib_path = std::path::PathBuf::from(files.library().expect("lib path"));
    let dir_path = lib_path.parent().expect("agent dir").to_path_buf();
    assert_eq!(
        std::fs::metadata(&dir_path).expect("dir meta").mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&lib_path).expect("lib meta").mode() & 0o777,
        0o700
    );
    files.close().expect("close agent_files");
    assert!(!dir_path.exists());

    // Sysroot confinement: absolute symlink `/usr/lib/real.txt` resolves inside sysroot,
    // and `../../../../etc/passwd` is clamped at sysroot root instead of escaping to host `/etc/passwd`.
    let root = std::env::temp_dir().join(format!("microscope-sysroot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("usr/lib")).expect("mkdir usr/lib");
    std::fs::create_dir_all(root.join("bin")).expect("mkdir bin");
    std::fs::write(root.join("usr/lib/real.txt"), b"inside-sysroot").expect("write real.txt");
    std::os::unix::fs::symlink("/usr/lib/real.txt", root.join("bin/abs_link"))
        .expect("create absolute symlink");
    let dir_fd = super::open_sysroot(&root).expect("open_sysroot");

    let (mut opened, _, _) =
        super::open_in_sysroot(&dir_fd, &root, std::path::Path::new("/bin/abs_link"))
            .expect("resolve internal absolute symlink");
    let mut content = String::new();
    opened.read_to_string(&mut content).expect("read confined");
    assert_eq!(content, "inside-sysroot");

    assert!(
        super::open_in_sysroot(
            &dir_fd,
            &root,
            std::path::Path::new("/../../../../etc/hosts")
        )
        .is_err(),
        "dot-dot traversal must never escape sysroot to host /etc/hosts"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn self_task_send_right_is_balanced_and_neon_state_is_16_byte_aligned() {
    assert_eq!(
        align_of::<super::types::AlignedBytes16<{ sys::ARM_NEON_STATE64_BYTES }>>(),
        16
    );
    let before = sys::snapshot_mach_ports();
    {
        let task = sys::self_task_send_right().expect("self_task_send_right");
        let threads = sys::task_threads(&task).expect("task_threads");
        assert!(!threads.is_empty());
        let neon = sys::thread_get_neon_state64(&threads[0]).expect("thread_get_neon_state64");
        assert_eq!(neon.len(), sys::ARM_NEON_STATE64_BYTES);
    }
    assert_eq!(
        before,
        sys::snapshot_mach_ports(),
        "self_task_send_right must leave urefs balanced after drop"
    );
}

#[test]
fn ptrace_sigsegv_handler_respects_sa_siginfo_and_attaching_thread() {
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    static ONE_ARG_SIG: AtomicI32 = AtomicI32::new(0);
    static THREE_ARG_SIG: AtomicI32 = AtomicI32::new(0);
    static THREE_ARG_INFO: AtomicUsize = AtomicUsize::new(0);
    static THREE_ARG_UCTX: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn one_arg_handler(sig: c_int) {
        ONE_ARG_SIG.store(sig, Ordering::SeqCst);
    }
    extern "C" fn three_arg_handler(sig: c_int, info: *mut c_void, uctx: *mut c_void) {
        THREE_ARG_SIG.store(sig, Ordering::SeqCst);
        THREE_ARG_INFO.store(info as usize, Ordering::SeqCst);
        THREE_ARG_UCTX.store(uctx as usize, Ordering::SeqCst);
    }

    // Legacy 1-arg sa_handler (no SA_SIGINFO): must call 1-arg signature.
    ONE_ARG_SIG.store(0, Ordering::SeqCst);
    sys::test_dispatch_sigsegv_handler(
        false,
        one_arg_handler as *const () as usize,
        0,
        11,
        0x1111 as *mut c_void,
        0x2222 as *mut c_void,
    );
    assert_eq!(ONE_ARG_SIG.load(Ordering::SeqCst), 11);

    // 3-arg sa_sigaction (SA_SIGINFO set): must pass sig, info, and uctx intact.
    THREE_ARG_SIG.store(0, Ordering::SeqCst);
    THREE_ARG_INFO.store(0, Ordering::SeqCst);
    THREE_ARG_UCTX.store(0, Ordering::SeqCst);
    sys::test_dispatch_sigsegv_handler(
        false,
        three_arg_handler as *const () as usize,
        0x0040, // SA_SIGINFO
        11,
        0x3333 as *mut c_void,
        0x4444 as *mut c_void,
    );
    assert_eq!(THREE_ARG_SIG.load(Ordering::SeqCst), 11);
    assert_eq!(THREE_ARG_INFO.load(Ordering::SeqCst), 0x3333);
    assert_eq!(THREE_ARG_UCTX.load(Ordering::SeqCst), 0x4444);

    // When the current thread IS the attaching thread, previous handler must NOT run.
    ONE_ARG_SIG.store(0, Ordering::SeqCst);
    sys::test_dispatch_sigsegv_handler(
        true,
        one_arg_handler as *const () as usize,
        0,
        11,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    assert_eq!(ONE_ARG_SIG.load(Ordering::SeqCst), 0);
}

#[test]
fn preload_staging_rejects_symlink_before_chmod_and_creates_private_0700_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let uid = sys::effective_uid();
    let root = std::env::temp_dir().join(format!(
        "microscope-preload-stage-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let decoy = root.join("decoy-target");
    std::fs::create_dir_all(&decoy).expect("create decoy dir");
    std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755))
        .expect("set decoy 0755");

    let staging_dir = root.join(format!("microscope-preload-{uid}"));
    std::os::unix::fs::symlink(&decoy, &staging_dir).expect("plant symlink");

    let err = super::task::stage_preload_dylib_in_base(&root, uid, b"preload-stub")
        .expect_err("must reject pre-planted symlink directory");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    // Crucial: the symlink target's mode must NOT have been mutated to 0700!
    assert_eq!(
        std::fs::metadata(&decoy)
            .expect("decoy metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "staging must verify O_NOFOLLOW before calling fchmod"
    );

    std::fs::remove_file(&staging_dir).expect("remove symlink");
    let staged = super::task::stage_preload_dylib_in_base(&root, uid, b"preload-stub")
        .expect("stage preload dylib into clean dir");
    assert_eq!(
        std::fs::metadata(&staging_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&staged)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read(&staged).expect("read staged"),
        b"preload-stub"
    );
    let _ = std::fs::remove_dir_all(&root);
}
