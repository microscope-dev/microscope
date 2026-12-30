//! Shared fixture compilation, temporary directory, and ad-hoc signing helpers
//! for live macOS arm64 backend tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn temp_dir(prefix: &str, tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-{prefix}-{}-{tag}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::canonicalize(&dir).unwrap_or(dir)
}

pub(super) fn compile_c(dir: &Path, name: &str, src: &str, flags: &[&str]) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let bin = dir.join(name);
    fs::write(&c_path, src).expect("write C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-g"])
        .args(flags)
        .arg(&c_path)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed for {name}");
    bin
}

pub(super) fn compile_dylib(dir: &Path, name: &str, src: &str) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let dylib = dir.join(format!("lib{name}.dylib"));
    fs::write(&c_path, src).expect("write dylib C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-dynamiclib", "-O0", "-g"])
        .arg(&c_path)
        .arg("-o")
        .arg(&dylib)
        .status()
        .expect("run clang -dynamiclib");
    assert!(status.success(), "clang -dynamiclib failed for {name}");
    dylib
}

pub(super) fn sign_get_task_allow(bin: &Path) {
    let plist_path = bin.with_extension("entitlements.plist");
    fs::write(
        &plist_path,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>\n",
    )
    .expect("write entitlements plist");
    let status = Command::new("rcodesign")
        .args(["sign", "--entitlements-xml-file"])
        .arg(&plist_path)
        .arg(bin)
        .status()
        .expect("invoke rcodesign");
    assert!(status.success(), "rcodesign get-task-allow failed");
}
