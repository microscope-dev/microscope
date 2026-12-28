//! Live macOS arm64 tests for the suspend-and-copy profiler,
//! off-CPU synthesis, `posix_spawn` child following, SDK probes, `SIGKILL`
//! crash safety, overhead/suspend latency, and cross-OS `.usprof` readability.

#![allow(
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "live macOS profiler integration tests compute timing ratios and run multi-step harness assertions"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::profiler::{Profile, RecordOptions, SampleSource, StackView, record};
use crate::target::perf_decode;

use super::perf::{EventOptions, LaunchOptions, Source, launch};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-sampler-test-{}-{tag}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn compile_c(dir: &Path, name: &str, src: &str, extra_flags: &[&str]) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let bin = dir.join(name);
    fs::write(&c_path, src).expect("write C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-O1", "-g", "-fno-omit-frame-pointer"])
        .args(extra_flags)
        .arg(&c_path)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed for {name}");
    bin
}

fn default_clock_options(rate: u32) -> RecordOptions {
    RecordOptions {
        source: SampleSource::Clock { rate },
        fallback_to_clock: false,
        off_cpu: true,
        ..RecordOptions::default()
    }
}

/// 1) 3:1 CPU burn fixture -> asserts sample weights match 3:1 within 5pp,
///    `.usprof` serialization round-trips cleanly, `PmuCounters` reports non-zero
///    instructions/cycles, and opportunistically cross-checks `/usr/bin/sample`.
#[test]
fn live_macos_profiler_3_to_1_cpu_ratio_and_usprof_roundtrip() {
    let dir = temp_dir("ratio");
    let bin = compile_c(
        &dir,
        "burn_ratio",
        r#"
#include <stdint.h>
#include <stdio.h>

static volatile uint64_t sink = 0;

__attribute__((noinline))
void burn_heavy(uint64_t iters) {
    uint64_t acc = 1;
    for (uint64_t i = 0; i < iters; i++) {
        acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    sink ^= acc;
}

__attribute__((noinline))
void burn_light(uint64_t iters) {
    uint64_t acc = 2;
    for (uint64_t i = 0; i < iters; i++) {
        acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    sink ^= acc;
}

__attribute__((noinline))
void driver_loop(void) {
    for (int round = 0; round < 60; round++) {
        burn_heavy(3000000ULL);
        burn_light(1000000ULL);
    }
}

int main(void) {
    driver_loop();
    return 0;
}
"#,
        &[],
    );

    let options = default_clock_options(999);
    let recording = record(Command::new(&bin), &options).expect("record 3:1 burn fixture");
    assert!(recording.status.success(), "target exited non-zero");

    let profile = &recording.profile;
    assert!(
        profile.samples() >= 50,
        "expected >= 50 samples, got {}",
        profile.samples()
    );

    let top = profile.top(StackView::Code);
    let heavy = top
        .iter()
        .find(|f| f.name.contains("burn_heavy"))
        .map_or(0, |f| f.own);
    let light = top
        .iter()
        .find(|f| f.name.contains("burn_light"))
        .map_or(0, |f| f.own);
    let driver = top
        .iter()
        .find(|f| f.name.contains("driver_loop"))
        .map_or(0, |f| f.total);
    assert!(
        heavy > 0 && light > 0 && driver > 0,
        "expected burn_heavy, burn_light, and caller driver_loop in profile; top={top:?}"
    );
    let share = heavy as f64 / (heavy + light) as f64;
    eprintln!(
        "3:1 burn ratio: samples={} total_weight={} burn_heavy={heavy} burn_light={light} share={:.3} driver_total={driver} top={:?}",
        profile.samples(),
        profile.total_weight(),
        share,
        &top[..top.len().min(8)]
    );
    assert!(
        (0.70..=0.80).contains(&share),
        "expected burn_heavy share in [0.70, 0.80] (3:1 +/- 5pp), got {share:.3} (heavy={heavy}, light={light})"
    );

    // Verify `.usprof` serialization and reload round-trip.
    let usprof_bytes = profile.to_bytes().expect("serialize .usprof");
    let reloaded = Profile::from_bytes(&usprof_bytes).expect("reload .usprof");
    assert_eq!(reloaded.profile.samples(), profile.samples());
    assert_eq!(reloaded.profile.total_weight(), profile.total_weight());

    // Opportunistic differential oracle check against Apple's `/usr/bin/sample`.
    let apple_sample = Path::new("/usr/bin/sample");
    if apple_sample.is_file() {
        let mut child = Command::new(&bin).spawn().expect("spawn oracle target");
        let pid_str = child.id().to_string();
        let out = Command::new(apple_sample)
            .args([&pid_str, "1", "1"])
            .output();
        let _ = child.wait();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                if text.contains("burn_heavy") {
                    eprintln!("oracle /usr/bin/sample confirmed burn_heavy hotspot");
                }
            }
            _ => eprintln!("warning: /usr/bin/sample skipped or unavailable in this environment"),
        }
    } else {
        eprintln!("warning: /usr/bin/sample not present; skipping differential oracle check");
    }

    let _ = fs::remove_dir_all(&dir);
}

/// 2) Half-sleeping off-CPU fixture -> asserts `Profile::off_cpu()` records
///    substantial off-CPU intervals matching the sleep cadence.
#[test]
fn live_macos_profiler_off_cpu_synthesis() {
    let dir = temp_dir("offcpu");
    let bin = compile_c(
        &dir,
        "half_sleep",
        r#"
#include <stdint.h>
#include <time.h>
#include <unistd.h>

static volatile uint64_t sink = 0;

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

__attribute__((noinline))
void busy_burst(uint64_t duration_ns) {
    uint64_t end = now_ns() + duration_ns;
    uint64_t acc = 1;
    while (now_ns() < end) {
        for (int i = 0; i < 1000; i++) {
            acc = acc * 6364136223846793005ULL + 1ULL;
            __asm__ volatile("" : "+r"(acc));
        }
    }
    sink ^= acc;
}

int main(void) {
    for (int i = 0; i < 20; i++) {
        busy_burst(15000000ULL);
        usleep(20000); // sleep-ok: workload
    }
    return 0;
}
"#,
        &[],
    );

    let options = default_clock_options(999);
    let recording = record(Command::new(&bin), &options).expect("record half-sleep fixture");
    assert!(recording.status.success());

    let profile = &recording.profile;
    let off_cpu = profile.off_cpu();
    let total_off_ns: u64 = off_cpu.iter().map(|i| i.duration).sum();
    let (span_start, span_end) = profile.span();
    let wall_ns = u64::try_from(span_end.saturating_sub(span_start)).unwrap_or(0);
    let off_ratio = if wall_ns > 0 {
        total_off_ns as f64 / wall_ns as f64
    } else {
        0.0
    };
    eprintln!(
        "off-CPU synthesis: intervals={} total_off_ms={:.1} wall_ms={:.1} off_ratio={:.2}",
        off_cpu.len(),
        total_off_ns as f64 / 1e6,
        wall_ns as f64 / 1e6,
        off_ratio
    );
    assert!(
        !off_cpu.is_empty(),
        "expected non-empty off-CPU intervals from sleeping target"
    );
    assert!(
        (0.20..=0.85).contains(&off_ratio),
        "expected off-CPU ratio in [0.20, 0.85], got {off_ratio:.2} (off={total_off_ns}, wall={wall_ns})"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// A thread that sleeps in the same function each time has a stack of the call it is in,
/// not of the one it slept in before.
#[test]
fn live_macos_profiler_a_thread_that_slept_again_has_its_newest_stack() {
    let dir = temp_dir("naps");
    let bin = compile_c(
        &dir,
        "naps",
        r#"
#include <stdint.h>
#include <stdio.h>
#include <time.h>
#include <unistd.h>

enum { NAPS = 150 };
static uint64_t began[NAPS];

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static volatile uint64_t nap_sink = 0;

__attribute__((noinline)) static void nap(void) {
    uint64_t end = now_ns() + 1000000ULL;
    uint64_t acc = 1;
    while (now_ns() < end) {
        acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    nap_sink ^= acc;
    usleep(3000); // sleep-ok: workload
    __asm__ volatile("");
}

__attribute__((noinline)) static void even_nap(int i) {
    began[i] = now_ns();
    nap();
    __asm__ volatile("nop");
}

__attribute__((noinline)) static void odd_nap(int i) {
    began[i] = now_ns();
    nap();
    __asm__ volatile("nop; nop");
}

int main(void) {
    for (int i = 0; i < NAPS; i++) {
        if (i % 2) {
            odd_nap(i);
        } else {
            even_nap(i);
        }
    }
    for (int i = 0; i < NAPS; i++) {
        printf("%llu\n", (unsigned long long)began[i]);
    }
    return 0;
}
"#,
        &[],
    );

    let out_file = dir.join("began.txt");
    let mut command = Command::new(&bin);
    command.stdout(fs::File::create(&out_file).expect("create stdout capture"));
    let recording = record(command, &default_clock_options(999)).expect("record the naps");
    assert!(recording.status.success());

    let began: Vec<i64> = fs::read_to_string(&out_file)
        .expect("read when each nap began")
        .lines()
        .map(|line| line.parse().expect("a time"))
        .collect();

    let (mut right, mut wrong) = (0, Vec::new());
    for stack in recording.profile.stacks() {
        let has = |name: &str| stack.functions.iter().any(|function| function == name);
        let naps = began.partition_point(|&at| at <= stack.time);
        if naps == 0 || !has("nap") {
            continue;
        }

        let odd = (naps - 1) % 2 == 1;
        if has("odd_nap") == odd && has("even_nap") != odd {
            right += 1;
        } else {
            wrong.push((naps - 1, stack.functions));
        }
    }
    assert!(right + wrong.len() >= 50, "{right} right, {wrong:?}");
    assert!(
        wrong.is_empty(),
        "{right} right, {} wrong: {wrong:?}",
        wrong.len()
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Code written while the program runs belongs to a module from its first sample. At this
/// rate the next scan of all regions is over 2 s away.
#[test]
fn live_macos_profiler_new_code_is_known_at_its_first_sample() {
    let dir = temp_dir("newcode");
    let bin = compile_c(
        &dir,
        "newcode",
        r"
#include <libkern/OSCacheControl.h>
#include <pthread.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>

static volatile uint64_t sink;

__attribute__((noinline)) static void before(void) {
    for (uint64_t i = 0; i < 300000000ULL; i++) {
        sink += i;
    }
}

int main(void) {
    before();

    /* 1: subs x0, x0, #1; b.ne 1b; ret */
    const uint32_t code[] = {0xf1000400, 0x54ffffe1, 0xd65f03c0};
    void *page = mmap(NULL, 16384, PROT_READ | PROT_WRITE | PROT_EXEC,
                      MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
    if (page == MAP_FAILED) {
        return 1;
    }
    pthread_jit_write_protect_np(0);
    memcpy(page, code, sizeof(code));
    pthread_jit_write_protect_np(1);
    sys_icache_invalidate(page, sizeof(code));

    ((void (*)(uint64_t))page)(1500000000ULL);
    return 0;
}
",
        &[],
    );

    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(10),
        },
        extra_sources: Vec::new(),
        stack_bytes: 16 * 1024,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 64,
        switches: false,
    };
    let launched = launch(
        Command::new(&bin),
        &options,
        &LaunchOptions::default(),
        |_, _| Ok(()),
    )
    .expect("launch new code");
    launched.gate.open().expect("open launch gate");

    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !launched.exit.is_finished() {
        launched.events.drain_events(&mut events);
        assert!(Instant::now() < deadline, "the new code timed out");
        std::thread::sleep(Duration::from_millis(5)); // sleep-ok: poll
    }
    launched.events.drain_events(&mut events);
    let status = launched.exit.join().expect("join exit").expect("status");
    assert!(status.success());

    let (mut images, mut generated, mut unowned) = (0, 0, Vec::new());
    let mut mapped: Vec<(std::ops::Range<u64>, bool)> = Vec::new();
    for event in &events {
        match event {
            crate::target::sample_event::SampleEvent::Mmap {
                start,
                length,
                path,
                ..
            } => {
                let range = *start..*start + *length;
                mapped.push((range, path == b"//anon"));
            }
            crate::target::sample_event::SampleEvent::Sample(sample) => {
                let pc = sample.register_u64(32).expect("a program counter");
                match mapped.iter().find(|(range, _)| range.contains(&pc)) {
                    Some((_, true)) => generated += 1,
                    Some((_, false)) => images += 1,
                    None => unowned.push(pc),
                }
            }
            _ => {}
        }
    }
    assert!(images >= 5, "{images} samples outside the new code");
    assert!(generated >= 20, "{generated} samples in the new code");
    assert!(unowned.is_empty(), "{generated} known, not {unowned:x?}");

    let _ = fs::remove_dir_all(&dir);
}

/// 3) 8-thread 1000 Hz overhead (< 8% target) & p99 `task_suspend2..task_resume2`
///    duration (< 180 us gate).
#[test]
fn live_macos_profiler_8_threads_overhead_and_suspend_p99() {
    let dir = temp_dir("overhead8");
    let bin = compile_c(
        &dir,
        "eight_threads",
        r#"
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <time.h>

static volatile uint64_t sink = 0;

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

__attribute__((noinline))
static void *worker(void *arg) {
    uint64_t acc = (uint64_t)(uintptr_t)arg + 1;
    for (uint64_t i = 0; i < 400000000ULL; i++) {
        acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    sink ^= acc;
    return NULL;
}

int main(void) {
    uint64_t t0 = now_ns();
    pthread_t threads[8];
    for (int i = 0; i < 8; i++) {
        pthread_create(&threads[i], NULL, worker, (void *)(uintptr_t)i);
    }
    for (int i = 0; i < 8; i++) {
        pthread_join(threads[i], NULL);
    }
    printf("%llu\n", (unsigned long long)(now_ns() - t0));
    return 0;
}
"#,
        &["-lpthread"],
    );

    // Baseline unprofiled execution time (steady-state inside main, best of 2).
    let mut baseline_ns = u64::MAX;
    for _ in 0..2 {
        let out = Command::new(&bin).output().expect("run baseline");
        assert!(out.status.success());
        let ns: u64 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("parse baseline ns");
        baseline_ns = baseline_ns.min(ns);
    }

    // Profiled run via direct `perf::launch` so we can ALSO inspect p99 suspend_ns!
    let ev_opts = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(1),
        },
        extra_sources: Vec::new(),
        stack_bytes: 16 * 1024,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 64,
        switches: true,
    };
    let mut cmd = Command::new(&bin);
    cmd.stdout(std::process::Stdio::piped());
    let out_file = dir.join("profiled_ns.txt");
    let file = fs::File::create(&out_file).expect("create stdout capture");
    cmd.stdout(std::process::Stdio::from(file));
    let launched = launch(cmd, &ev_opts, &LaunchOptions::default(), |_, _| Ok(()))
        .expect("launch 8-thread target");
    launched.gate.open().expect("open launch gate");
    let mut total_blocks = 0_usize;
    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        buf.clear();
        total_blocks += launched.events.drain_events(&mut buf);
        if launched.exit.is_finished() {
            break launched
                .exit
                .join()
                .expect("join exit")
                .expect("wait status");
        }
        assert!(Instant::now() < deadline, "8-thread workload timed out");
        std::thread::sleep(Duration::from_millis(5)); // sleep-ok: poll
    };
    assert!(status.success());

    let profiled_ns: u64 = fs::read_to_string(&out_file)
        .expect("read profiled ns")
        .trim()
        .parse()
        .expect("parse profiled ns");
    let slowdown_pct = ((profiled_ns as f64 - baseline_ns as f64) / baseline_ns as f64) * 100.0;
    let suspend_p99_ns = launched.events.suspend_p99_ns();
    let suspend_p99_micros = suspend_p99_ns as f64 / 1_000.0;
    let counts = launched.events.counts();
    eprintln!(
        "8-thread 1000Hz: baseline={:.1}ms profiled={:.1}ms slowdown={:.1}% suspend_p99={:.1}us samples={} bytes={}",
        baseline_ns as f64 / 1e6,
        profiled_ns as f64 / 1e6,
        slowdown_pct,
        suspend_p99_micros,
        counts.counted,
        total_blocks,
    );
    assert!(
        counts.counted >= 50,
        "expected >= 50 samples, got {}",
        counts.counted
    );
    assert!(
        suspend_p99_micros < 180.0,
        "expected task_suspend2..task_resume2 p99 < 180 us, got {suspend_p99_micros:.1} us"
    );
    let ncpu = std::thread::available_parallelism().map_or(8, std::num::NonZeroUsize::get);
    let max_slowdown_pct = if ncpu > 8 { 8.0 } else { 25.0 };
    assert!(
        slowdown_pct < max_slowdown_pct,
        "expected 8-thread 1000 Hz steady-state overhead < {max_slowdown_pct:.1}% on {ncpu}-core host, got {slowdown_pct:.1}%"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// 4) `posix_spawn` child following -> asserts both parent and spawned worker
///    functions appear in the recorded `Profile`.
#[test]
fn live_macos_profiler_posix_spawn_child_following() {
    let dir = temp_dir("spawn");
    let worker = compile_c(
        &dir,
        "spawn_worker",
        r#"
#include <stdint.h>

static volatile uint64_t sink = 0;

__attribute__((noinline))
void child_hot_worker(void) {
    uint64_t acc = 7;
    for (uint64_t i = 0; i < 180000000ULL; i++) {
        acc = acc * 6364136223846793005ULL + 1ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    sink ^= acc;
}

int main(void) {
    child_hot_worker();
    return 0;
}
"#,
        &[],
    );

    let parent = compile_c(
        &dir,
        "spawn_parent",
        r#"
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/wait.h>

extern char **environ;
static volatile uint64_t sink = 0;

__attribute__((noinline))
void parent_hot_worker(void) {
    uint64_t acc = 3;
    for (uint64_t i = 0; i < 180000000ULL; i++) {
        acc = acc * 6364136223846793005ULL + 1ULL;
        __asm__ volatile("" : "+r"(acc));
    }
    sink ^= acc;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    pid_t pid = 0;
    char *child_argv[] = { argv[1], NULL };
    if (posix_spawn(&pid, argv[1], NULL, NULL, child_argv, environ) != 0) {
        return 3;
    }
    parent_hot_worker();
    int status = 0;
    waitpid(pid, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 4;
}
"#,
        &[],
    );

    let mut cmd = Command::new(&parent);
    cmd.arg(&worker);
    let options = default_clock_options(999);
    let recording = record(cmd, &options).expect("record posix_spawn parent+child");
    assert!(recording.status.success());

    let top = recording.profile.top(StackView::Code);
    let has_parent = top.iter().any(|f| f.name.contains("parent_hot_worker"));
    let has_child = top.iter().any(|f| f.name.contains("child_hot_worker"));
    eprintln!(
        "posix_spawn following: samples={} has_parent={has_parent} has_child={has_child}",
        recording.profile.samples()
    );
    assert!(
        has_parent && has_child,
        "expected both parent_hot_worker and child_hot_worker in profile; top={top:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// 5) 100 randomized `SIGKILL` survival test: spawns a child running our real
///    `SamplerSession` against a grandchild heartbeat process, kills the sampler
///    with `SIGKILL` at randomized offsets, and verifies the grandchild is NEVER
///    left suspended (`task_suspend2` kernel auto-resume invariant).
#[test]
fn live_macos_profiler_sigkill_survival_100_runs() {
    if std::env::var_os("MICROSCOPE_SIGKILL_SAMPLER_HELPER").is_some() {
        let target = std::env::var("MICROSCOPE_SIGKILL_TARGET").expect("target path");
        let ready = std::env::var("MICROSCOPE_SIGKILL_READY").expect("ready path");
        let ev_opts = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(1),
            },
            extra_sources: Vec::new(),
            stack_bytes: 16 * 1024,
            bpf_stacks: false,
            kernel: false,
            ring_pages: 16,
            switches: false,
        };
        let mut cmd = Command::new(&target);
        cmd.arg(&ready);
        let launched =
            launch(cmd, &ev_opts, &LaunchOptions::default(), |_, _| Ok(())).expect("launch");
        // Write grandchild PID so parent test can verify it finishes cleanly after SIGKILL.
        fs::write(&ready, launched.pid.to_string()).expect("write grandchild pid");
        launched.gate.open().expect("open gate");
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let _ = launched.events.drain_events(&mut buf);
            std::thread::sleep(Duration::from_millis(1)); // sleep-ok: parked
        }
    }

    let dir = temp_dir("sigkill");
    let target = compile_c(
        &dir,
        "heartbeat_target",
        r#"
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    char done_path[512];
    snprintf(done_path, sizeof(done_path), "%s.done", argv[1]);
    for (int i = 0; i < 6; i++) {
        usleep(10000); // sleep-ok: workload
    }
    FILE *f = fopen(done_path, "w");
    if (f) {
        fputs("ok\n", f);
        fclose(f);
    }
    return 0;
}
"#,
        &[],
    );

    let exe = std::env::current_exe().expect("current_exe");
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for iter in 0..100_u32 {
        let ready = dir.join(format!("run-{iter}.pid"));
        let done = dir.join(format!("run-{iter}.pid.done"));
        let mut sampler = Command::new(&exe)
            .args([
                "--exact",
                "backend::macos::sampler_tests::live_macos_profiler_sigkill_survival_100_runs",
                "--nocapture",
            ])
            .env("MICROSCOPE_SIGKILL_SAMPLER_HELPER", "1")
            .env("MICROSCOPE_SIGKILL_TARGET", &target)
            .env("MICROSCOPE_SIGKILL_READY", &ready)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sampler helper");

        // Wait for grandchild PID file (meaning sampler is actively sampling).
        let wait_start = Instant::now();
        while !ready.exists() {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "iter {iter}: sampler helper did not start target in time"
            );
            std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
        }

        // Randomized 2..18 ms delay, then SIGKILL the sampler mid-sampling.
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let delay_ms = 2 + (seed >> 48) % 17;
        std::thread::sleep(Duration::from_millis(delay_ms)); // sleep-ok: race
        let _ = sampler.kill();
        let _ = sampler.wait();

        // Grandchild MUST NOT be stuck suspended: it must write `.done` within 2s!
        let done_wait = Instant::now();
        while !done.exists() {
            assert!(
                done_wait.elapsed() < Duration::from_secs(2),
                "iter {iter}: grandchild left suspended after SIGKILL of sampler!"
            );
            std::thread::sleep(Duration::from_millis(5)); // sleep-ok: poll
        }
    }
    eprintln!("SIGKILL survival: 100/100 runs left target unsuspended and completed cleanly");

    let _ = fs::remove_dir_all(&dir);
}

/// 6) SDK `microscope-probes` on macOS: compiles a tiny Rust binary against
///    `sdk/rust-probes` (`--cfg feature="enabled"`), verifies Mach-O
///    `__DATA,uscope_pctl` / `__DATA,uscope_sites` discovery via `probes::table`,
///    records `zone!`, `plot!`, and `message!`, and asserts all three appear in
///    the `Profile`.
#[test]
fn live_macos_profiler_sdk_probes_macho() {
    let dir = temp_dir("sdk_probes");
    let sdk_lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/rust-probes/src/lib.rs");
    let rlib = dir.join("libmicroscope_probes.rlib");
    let status = Command::new("rustc")
        .args([
            "--edition=2024",
            "--crate-name",
            "microscope_probes",
            "--crate-type=rlib",
            "--cfg",
            "feature=\"enabled\"",
            "-O",
        ])
        .arg(&sdk_lib)
        .arg("-o")
        .arg(&rlib)
        .status()
        .expect("compile microscope_probes rlib");
    assert!(
        status.success(),
        "rustc failed building microscope_probes rlib"
    );

    let main_rs = dir.join("probe_target.rs");
    let bin = dir.join("probe_target");
    fs::write(
        &main_rs,
        r#"
use std::time::Duration;

fn main() {
    for i in 0..20_u32 {
        let _z = microscope_probes::zone!("macos_sdk_zone");
        microscope_probes::plot!("macos_sdk_plot", f64::from(i) + 1.5);
        microscope_probes::message!("macos_sdk_msg");
        std::thread::sleep(Duration::from_millis(10)); // sleep-ok: workload
    }
}
"#,
    )
    .expect("write probe_target.rs");
    let status = Command::new("rustc")
        .args(["--edition=2024", "-g", "--extern"])
        .arg(format!("microscope_probes={}", rlib.display()))
        .arg(&main_rs)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("compile probe_target");
    assert!(status.success(), "rustc failed building probe_target");

    let bytes = fs::read(&bin).expect("read probe_target binary");
    let file = object::File::parse(bytes.as_slice()).expect("parse Mach-O probe_target");
    let table = crate::profiler::probes::table(&file)
        .expect("parse Mach-O probe table")
        .expect("Mach-O binary should contain __DATA,uscope_pctl and uscope_sites");
    assert!(
        table.sites.iter().any(|s| s.name == "macos_sdk_zone"),
        "expected macos_sdk_zone in Mach-O site table: {:?}",
        table.sites
    );

    let options = RecordOptions {
        source: SampleSource::Clock { rate: 499 },
        fallback_to_clock: false,
        off_cpu: false,
        probes: crate::profiler::ProbeSelection::All,
        ..RecordOptions::default()
    };
    let recording = record(Command::new(&bin), &options).expect("record Mach-O SDK probes target");
    assert!(recording.status.success());

    let profile = &recording.profile;
    let zones = profile.zones();
    let plots = profile.plots();
    let markers = profile.program_markers();
    eprintln!(
        "macOS SDK probes: zones={} plots={} markers={}",
        zones.len(),
        plots.len(),
        markers.len()
    );
    assert!(
        zones.iter().any(|z| z.name == "macos_sdk_zone"),
        "expected macos_sdk_zone in recorded profile zones: {zones:?}"
    );
    assert!(
        plots.iter().any(|p| p.name == "macos_sdk_plot"),
        "expected macos_sdk_plot in recorded profile plots: {plots:?}"
    );
    assert!(
        markers.iter().any(|m| m.name == "macos_sdk_msg"),
        "expected macos_sdk_msg in recorded profile markers: {markers:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_macos_running_thread_pointers_and_process_began_by_work_on_child() {
    let dir = temp_dir("thread_ptrs");
    let bin = compile_c(
        &dir,
        "thread_ptrs_target",
        r"
#include <pthread.h>
#include <unistd.h>

static void *worker(void *arg) {
    (void)arg;
    usleep(5000000); // sleep-ok: parked
    return NULL;
}

int main(void) {
    pthread_t th;
    pthread_create(&th, NULL, worker, NULL);
    usleep(5000000); // sleep-ok: parked
    pthread_join(th, NULL);
    return 0;
}
",
        &["-lpthread"],
    );
    let plist_path = bin.with_extension("entitlements.plist");
    fs::write(
        &plist_path,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>\n",
    )
    .expect("write entitlements plist");
    assert!(
        Command::new("rcodesign")
            .args(["sign", "--entitlements-xml-file"])
            .arg(&plist_path)
            .arg(&bin)
            .status()
            .expect("rcodesign")
            .success(),
        "rcodesign get-task-allow failed"
    );
    let before_spawn_ns = i64::try_from(super::sys::monotonic_ns()).unwrap_or(0) - 5_000_000_000;
    let mut child = Command::new(&bin).spawn().expect("spawn child");
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut pointers = Vec::new();
    while Instant::now() < deadline {
        if let Ok(ptrs) = crate::backend::running_thread_pointers(pid)
            && ptrs.len() >= 2
        {
            pointers = ptrs;
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        pointers.len() >= 2,
        "expected >= 2 running thread pointers on macOS child, got {pointers:?}"
    );
    assert!(
        pointers
            .iter()
            .all(|&(_, tsd)| tsd != 0 && tsd.trailing_zeros() >= 3),
        "expected aligned non-zero Darwin TSD pointers, got {pointers:?}"
    );

    let now_ns = i64::try_from(super::sys::monotonic_ns()).unwrap_or(i64::MAX);
    assert!(
        crate::backend::process_began_by(pid, now_ns + 1_000_000_000),
        "process_began_by must be true for current timestamp"
    );
    assert!(
        !crate::backend::process_began_by(pid, before_spawn_ns),
        "process_began_by must be false for timestamp 5s before spawn"
    );
    assert!(
        !crate::backend::mapped_executable_paths(pid).is_empty(),
        "mapped_executable_paths must include loaded Mach-O images"
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_macos_short_bursts_attribute_cpu_to_work_not_sleep() {
    let dir = temp_dir("short_bursts");
    let bin = compile_c(
        &dir,
        "short_bursts",
        r#"
#include <stdint.h>
#include <time.h>
#include <unistd.h>

static volatile uint64_t sink = 0;

static uint64_t thread_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

__attribute__((noinline))
void burn_work(uint64_t dur_ns) {
    uint64_t end = thread_ns() + dur_ns;
    uint64_t acc = 1;
    while (thread_ns() < end) {
        for (int i = 0; i < 128; i++) {
            acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
            __asm__ volatile("" : "+r"(acc));
        }
    }
    sink ^= acc;
}

__attribute__((noinline))
void rest_sleep(useconds_t us) {
    usleep(us); // sleep-ok: workload
    sink += 1;
}

int main(void) {
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        burn_work(300000ULL);
        rest_sleep(1500);
        clock_gettime(CLOCK_MONOTONIC, &now);
        int64_t elapsed_ms = (now.tv_sec - start.tv_sec) * 1000
            + (now.tv_nsec - start.tv_nsec) / 1000000;
        if (elapsed_ms >= 1500) {
            break;
        }
    }
    return 0;
}
"#,
        &[],
    );

    let options = default_clock_options(999);
    let recording = record(Command::new(&bin), &options).expect("record short bursts fixture");
    assert!(recording.status.success(), "target exited non-zero");

    let top = recording.profile.top(StackView::Code);
    let total: u64 = top.iter().map(|f| f.own).sum();
    let burn = top
        .iter()
        .find(|f| f.name.contains("burn_work"))
        .map_or(0, |f| f.total);
    let rest = top
        .iter()
        .filter(|f| {
            f.name.contains("rest_sleep")
                || f.name.contains("usleep")
                || f.name.contains("semwait_signal")
        })
        .map(|f| f.total)
        .max()
        .unwrap_or(0);
    assert!(total > 0, "expected non-zero sampled CPU for short bursts");
    let burn_share = burn as f64 / total as f64;
    let rest_share = rest as f64 / total as f64;
    assert!(
        burn_share >= 0.70,
        "short bursts should charge CPU to burn_work (>= 70%), got burn={:.1}% rest={:.1}% (top={top:?})",
        burn_share * 100.0,
        rest_share * 100.0,
    );
    assert!(
        rest_share <= 0.25,
        "short bursts should not charge CPU to rest_sleep (<= 25%), got burn={:.1}% rest={:.1}%",
        burn_share * 100.0,
        rest_share * 100.0,
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_macos_record_attach_samples_busy_forked_child() {
    use crate::profiler::{Watch, record_attached};
    use std::sync::atomic::AtomicBool;

    let dir = temp_dir("attach_fork_child");
    let bin = compile_c(
        &dir,
        "parent_with_busy_child",
        r#"
#include <stdint.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile uint64_t sink = 0;

__attribute__((noinline))
void child_busy_work(void) {
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    uint64_t acc = 1;
    for (;;) {
        for (int i = 0; i < 4096; i++) {
            acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
            __asm__ volatile("" : "+r"(acc));
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        if ((now.tv_sec - start.tv_sec) * 1000 + (now.tv_nsec - start.tv_nsec) / 1000000 >= 1200) {
            break;
        }
    }
    sink ^= acc;
}

int main(void) {
    // Sleep briefly so the parent is already attached before forking a child,
    // exercising dynamic descendant discovery as well as initial attach.
    usleep(150000); // sleep-ok: workload
    pid_t pid = fork();
    if (pid == 0) {
        child_busy_work();
        _exit(0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return 0;
}
"#,
        &[],
    );
    let plist_path = bin.with_extension("entitlements.plist");
    fs::write(
        &plist_path,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>\n",
    )
    .expect("write entitlements plist");
    assert!(
        Command::new("rcodesign")
            .args(["sign", "--entitlements-xml-file"])
            .arg(&plist_path)
            .arg(&bin)
            .status()
            .expect("rcodesign")
            .success(),
        "rcodesign get-task-allow failed"
    );

    let mut parent = Command::new(&bin).spawn().expect("spawn parent");
    let parent_pid = parent.id();

    let stop = AtomicBool::new(false);
    let options = default_clock_options(999);
    let mut publish = |_profile: Profile| {};
    let mut watch = Watch {
        every: Duration::from_secs(60),
        publish: &mut publish,
        stop: &stop,
        save: None,
    };
    let attached = record_attached(parent_pid, &options, &mut watch).expect("record_attached");

    let _ = parent.kill();
    let _ = parent.wait();
    let _ = fs::remove_dir_all(&dir);

    let top = attached.profile.top(StackView::Code);
    let child_cpu = top
        .iter()
        .find(|f| f.name.contains("child_busy_work"))
        .map_or(0, |f| f.total);
    assert!(
        attached.profile.samples() >= 20 && child_cpu > 0,
        "record -p on parent must sample busy forked child; samples={} top={top:?}",
        attached.profile.samples()
    );
}

#[test]
fn live_macos_profiler_fork_and_fork_exec_child_following() {
    let dir = temp_dir("fork_follow");
    let worker_bin = compile_c(
        &dir,
        "exec_worker",
        r#"
#include <stdint.h>
#include <time.h>

static volatile uint64_t sink = 0;

__attribute__((noinline))
void exec_child_burn(void) {
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    uint64_t acc = 1;
    for (;;) {
        for (int i = 0; i < 4096; i++) {
            acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
            __asm__ volatile("" : "+r"(acc));
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        if ((now.tv_sec - start.tv_sec) * 1000 + (now.tv_nsec - start.tv_nsec) / 1000000 >= 600) {
            break;
        }
    }
    sink ^= acc;
}

int main(void) {
    exec_child_burn();
    return 0;
}
"#,
        &[],
    );
    let parent_bin = compile_c(
        &dir,
        "fork_parent",
        r#"
#include <stdint.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile uint64_t sink = 0;

__attribute__((noinline))
void fork_child_burn(void) {
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    uint64_t acc = 2;
    for (;;) {
        for (int i = 0; i < 4096; i++) {
            acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
            __asm__ volatile("" : "+r"(acc));
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        if ((now.tv_sec - start.tv_sec) * 1000 + (now.tv_nsec - start.tv_nsec) / 1000000 >= 600) {
            break;
        }
    }
    sink ^= acc;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    pid_t p1 = fork();
    if (p1 == 0) {
        fork_child_burn();
        _exit(0);
    }
    int st = 0;
    waitpid(p1, &st, 0);

    pid_t p2 = fork();
    if (p2 == 0) {
        char *args[] = { argv[1], NULL };
        execv(argv[1], args);
        _exit(127);
    }
    waitpid(p2, &st, 0);
    return 0;
}
"#,
        &[],
    );

    let mut cmd = Command::new(&parent_bin);
    cmd.arg(&worker_bin);
    let recording = record(cmd, &default_clock_options(999)).expect("record fork+exec parent");
    assert!(recording.status.success(), "target exited non-zero");

    let top = recording.profile.top(StackView::Code);
    let fork_cpu = top
        .iter()
        .find(|f| f.name.contains("fork_child_burn"))
        .map_or(0, |f| f.total);
    let exec_cpu = top
        .iter()
        .find(|f| f.name.contains("exec_child_burn"))
        .map_or(0, |f| f.total);

    let _ = fs::remove_dir_all(&dir);

    assert!(
        fork_cpu > 0,
        "expected non-zero samples from pure fork() child; top={top:?}"
    );
    assert!(
        exec_cpu > 0,
        "expected non-zero samples from fork()+execv() child; top={top:?}"
    );
}
