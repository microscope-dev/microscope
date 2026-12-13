//! End-to-end integration tests for the Shrike backfill audit profiler fixes:
//! - 1A: Zero-privilege `--syscalls sampled` via `/proc/<pid>/task/<tid>/syscall`
//! - 1B: `record.syscall-cap` under `ptrace` (with `Loss::Capped` accounting) & seccomp fd filtering
//! - 2A: Frame-pointer auto-detection for dynamically linked attached processes & FP exhaustion hint
//! - 2B: Parallel DWARF sample unwinding in `Processor`
//! - 3A: Dynamic CPU budgeting in `--preset prod` without static `nproc` rate clamping

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn microscope_bin() -> PathBuf {
    crate::support::microscope_bin()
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
    assert!(
        !stdout.contains("in_child"),
        "pre-exec launcher child must not be sampled:\n{stdout}"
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
            "--set",
            "record.syscall-cap=5",
            "-o",
        ])
        .arg(&out)
        .args(["--", "/bin/sh", "-c", "ls /dev/null >/dev/null"])
        .output()
        .expect("run microscope record with a syscall cap");
    assert!(
        record.status.success(),
        "ptrace record.syscall-cap failed: {}",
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
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("build/test-programs")
        .join(name)
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn attached_frame_pointer_detection_distinguishes_fp_on_and_dynamic_fp_off() {
    let musl_fp = fixture("profile-stacks-musl");
    let clang_nofp = fixture("profile-stacks-clang-o2-nofp");
    assert!(
        musl_fp.exists() && clang_nofp.exists(),
        "missing fixtures; run `just build-test-programs`"
    );

    let dir = TempDir::new("fp-attach");

    for (tag, binary, expected_bytes, expected_substr) in [
        (
            "attach_fp_on",
            &musl_fp,
            "512",
            "keeps the frame-pointer chain",
        ),
        (
            "attach_dyn_fp_off",
            &clang_nofp,
            "32768",
            "without keeping the frame-pointer chain",
        ),
    ] {
        // Run with a huge iteration count so the target stays alive until we kill it
        // even when heavy CPU load delays `microscope record -p` startup.
        let child = KillOnDrop(
            Command::new(binary)
                .arg("1000000000000")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn target for attach"),
        );
        let pid = child.0.id().to_string();
        let out = dir.path().join(format!("{tag}.usprof"));

        let record = Command::new(microscope_bin())
            .args([
                "record",
                "--preset",
                "prod",
                "--duration",
                "300ms",
                "--syscalls",
                "off",
                "-p",
                &pid,
                "-o",
            ])
            .arg(&out)
            .output()
            .expect("run microscope record -p");

        drop(child);

        assert!(
            record.status.success(),
            "attach record ({tag}) failed: {}",
            String::from_utf8_lossy(&record.stderr)
        );

        let read = microscope::profiler::Profile::read(&out).expect("read attached capture");
        assert_eq!(
            read.profile.setting("stack bytes"),
            Some(expected_bytes),
            "{tag}"
        );
        let reason = read.profile.setting("stack copy").unwrap_or_default();
        assert!(
            reason.contains(expected_substr),
            "{tag}: expected stack copy reason containing {expected_substr:?}, got {reason:?}"
        );
    }
}
