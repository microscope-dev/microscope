//! End-to-end integration tests for the Shrike backfill audit profiler fixes:
//! - 1A: Zero-privilege `--syscalls sampled` via `/proc/<pid>/task/<tid>/syscall`
//! - 1B: `--syscall-cap` under `ptrace` (with `Loss::Capped` accounting) & seccomp fd filtering
//! - 2A: Frame-pointer auto-detection for dynamically linked attached processes & FP exhaustion hint
//! - 2B: Parallel DWARF sample unwinding in `Processor`
//! - 3A: Dynamic CPU budgeting in `--preset prod` without static `nproc` rate clamping

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const fn microscope_bin() -> &'static str {
    env!("CARGO_BIN_EXE_microscope")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "microscope-shrike-test-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn sampled_syscalls_works_without_bpf_or_stopping() {
    let dir = TempDir::new("sampled");
    let out = dir.path().join("sampled.usprof");

    let record = Command::new(microscope_bin())
        .args([
            "record",
            "--syscalls",
            "sampled",
            "--snapshots",
            "20ms",
            "-o",
        ])
        .arg(&out)
        .args(["--", "sleep", "0.3"])
        .output()
        .expect("run microscope record");
    assert!(
        record.status.success(),
        "record failed: {}",
        String::from_utf8_lossy(&record.stderr)
    );

    let report = Command::new(microscope_bin())
        .args(["report", "--syscalls", "--summary"])
        .arg(&out)
        .output()
        .expect("run microscope report");
    assert!(
        report.status.success(),
        "report failed: {}",
        String::from_utf8_lossy(&report.stderr)
    );
    let stdout = String::from_utf8_lossy(&report.stdout);
    assert!(
        stdout.contains("clock_nanosleep") || stdout.contains("nanosleep"),
        "expected sampled nanosleep syscall in report:\n{stdout}"
    );
}

#[test]
fn ptrace_syscall_cap_accepts_and_enforces_per_second_cap() {
    let dir = TempDir::new("capped");
    let out = dir.path().join("capped.usprof");

    let record = Command::new(microscope_bin())
        .args([
            "record",
            "--allow-stopping",
            "--syscalls",
            "calls",
            "--syscall-cap",
            "5",
            "-o",
        ])
        .arg(&out)
        .args(["--", "/bin/sh", "-c", "ls /dev/null >/dev/null"])
        .output()
        .expect("run microscope record with --syscall-cap");
    assert!(
        record.status.success(),
        "ptrace --syscall-cap failed: {}",
        String::from_utf8_lossy(&record.stderr)
    );

    let read = microscope::profiler::Profile::read(&out).expect("read capped capture");
    let syscalls = read.profile.syscalls();
    assert!(
        syscalls.lost.capped > 0,
        "expected capped syscalls to be accounted as lost.capped, got {:?}",
        syscalls.lost
    );
    assert_eq!(read.profile.setting("syscall cap"), Some("5/s"));
}

#[test]
fn prod_preset_starts_at_nominal_rate_without_static_nproc_clamp() {
    let dir = TempDir::new("prod");
    let out = dir.path().join("prod.usprof");

    let record = Command::new(microscope_bin())
        .args(["record", "--preset", "prod", "--syscalls", "off", "-o"])
        .arg(&out)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "i=0; while [ $i -lt 80000 ]; do i=$((i+1)); done",
        ])
        .output()
        .expect("run microscope record --preset prod");
    assert!(
        record.status.success(),
        "prod record failed: {}",
        String::from_utf8_lossy(&record.stderr)
    );

    let read = microscope::profiler::Profile::read(&out).expect("read prod capture");
    let source = read.profile.setting("source").unwrap_or_default();
    assert!(
        source.contains("49 Hz"),
        "expected prod preset to start at nominal 49 Hz instead of clamping by nproc; got source={source:?}"
    );
    assert!(
        read.profile.samples() > 0,
        "expected >0 CPU samples on short prod run, got 0"
    );
}
