use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use microscope::profiler::{
    Granularity, Look, Profile, Query, RecordOptions, Source, StackEnding, Watch, record,
    record_attached, record_watched,
};

#[cfg(target_os = "linux")]
use crate::support::Reaped;
use crate::support::ScratchDir;

const WATCH_EVERY: Duration = Duration::from_millis(50);
// Official stripped Bun 1.4.5 links legacy `__libc_csu_init`, which clobbers
// `%rbp` with no `.eh_frame` and reliably produces one truncated startup sample
// per launch. Keep the sample floor high enough that a single startup sample
// stays well under `TIER_MAX_TRUNCATION_RATE` even under CPU load.
const TIER_MIN_SAMPLES: u16 = 100;
const TIER_MAX_TRUNCATION_RATE: f64 = 0.02;

fn bun_bin(version: &str) -> Option<PathBuf> {
    if version == "latest"
        && let Some(path) = std::env::var_os("MICROSCOPE_BUN_LATEST")
    {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    let root = PathBuf::from(std::env::var_os("MICROSCOPE_BUN")?);
    let p = root.join(version).join("bun");
    p.is_file().then_some(p)
}

fn bun_versions() -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    if let Some(p) = bun_bin("latest") {
        out.push(("latest", p));
        return out;
    }
    for ver in ["1.5.0", "1.4.5"] {
        if let Some(p) = bun_bin(ver) {
            out.push((ver, p));
        }
    }
    out
}

fn record_bun(cmd: Command) -> Profile {
    let options = RecordOptions::default();
    let recording = record(cmd, &options).expect("record bun");
    recording.profile
}

fn record_bun_until(
    cmd: Command,
    timeout: Duration,
    mut ready: impl FnMut(&Profile) -> bool,
) -> Profile {
    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let options = RecordOptions::default();
    let mut publish = |profile: Profile| {
        if ready(&profile) || started.elapsed() >= timeout {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut watch = Watch {
        every: WATCH_EVERY,
        publish: &mut publish,
        stop: &stop,
        save: None,
    };
    record_watched(cmd, &options, &mut watch)
        .expect("record bun")
        .profile
}

fn collect_code_functions(profile: &Profile, granularity: Granularity) -> BTreeMap<String, u64> {
    let keys = profile.keys(granularity);
    let tree = keys.aggregate(&Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    });
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    for node in 0..tree.len() {
        let w = tree.own[node];
        if w == 0 {
            continue;
        }
        let mut at = u32::try_from(node).expect("node");
        let mut seen = std::collections::BTreeSet::new();
        while let Some(&key) = tree.key.get(at as usize) {
            let name = keys.name(key);
            if seen.insert(name.clone()) {
                *totals.entry(name).or_default() += w;
            }
            at = tree.parent[at as usize];
        }
    }
    totals
}

fn collect_self_code_functions(
    profile: &Profile,
    granularity: Granularity,
) -> BTreeMap<String, u64> {
    let keys = profile.keys(granularity);
    let tree = keys.aggregate(&Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    });
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    for node in 0..tree.len() {
        let w = tree.own[node];
        if w == 0 {
            continue;
        }
        if let Some(&key) = tree.key.get(node) {
            *totals.entry(keys.name(key)).or_default() += w;
        }
    }
    totals
}

fn truncation_counts(profile: &Profile) -> (u32, u32, f64) {
    let mut total = 0_u32;
    let mut truncated = 0_u32;
    for stack in profile.stacks() {
        total = total.saturating_add(1);
        if stack.ending != StackEnding::Complete {
            truncated = truncated.saturating_add(1);
        }
    }
    let rate = if total == 0 {
        0.0
    } else {
        f64::from(truncated) / f64::from(total)
    };
    (truncated, total, rate)
}

fn truncation_rate(profile: &Profile) -> f64 {
    truncation_counts(profile).2
}

fn write_ts_workload(dir: &Path) -> PathBuf {
    let script = dir.join("work.ts");
    // Lines 1-9 are TypeScript types & comments that Bun strips on transpile,
    // shifting transpiled line numbers away from original lines 10-28.
    std::fs::write(
        &script,
        r#"interface Item {
  id: number;
  label: string;
}

// comment padding line 6
type UnusedA = { a: number; b: string };
type UnusedB = Record<string, UnusedA>;

function leafHash(x: number, salt: number): number {
  let h = (x ^ salt) >>> 0;
  for (let i = 0; i < 40; i++) {
    h = Math.imul(h ^ (h >>> 15), 0x85ebca6b) >>> 0;
    h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35) >>> 0;
  }
  return h;
}

function middleScore(items: Item[]): number {
  let sum = 0;
  for (let i = 0; i < items.length; i++) {
    sum = (sum + leafHash(items[i].id, i)) >>> 0;
  }
  return sum;
}

function outerRun(rounds: number): number {
  const items: Item[] = [];
  for (let i = 0; i < 200; i++) {
    items.push({ id: i * 17 + 3, label: "item" });
  }
  let total = 0;
  for (let r = 0; r < rounds; r++) {
    total = (total + middleScore(items)) >>> 0;
  }
  return total;
}

console.log(outerRun(18000));
"#,
    )
    .expect("write work.ts");
    script
}

#[test]
fn bun_typescript_exact_lines_inlining_and_debug_note() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-ts");
    let script = write_ts_workload(dir.path());

    let mut cmd = Command::new(&bun);
    cmd.arg(&script);
    let profile = record_bun(cmd);

    assert!(
        profile.samples() >= 30,
        "too few samples: {}",
        profile.samples()
    );
    let rate = truncation_rate(&profile);
    assert!(
        rate <= 0.01,
        "truncation rate too high on Bun 1.5.0 TS: {:.2}%",
        rate * 100.0
    );

    let funcs = collect_code_functions(&profile, Granularity::Function);
    assert!(
        funcs.keys().any(|k| k == "leafHash"),
        "expected leafHash (FTL-inlined), got: {funcs:?}"
    );
    assert!(
        funcs.keys().any(|k| k == "middleScore"),
        "expected middleScore caller, got: {funcs:?}"
    );
    assert!(
        !funcs.keys().any(|k| k.starts_with("JSC-FTL:")
            || k.starts_with("JSC-DFG:")
            || k.starts_with("JSC-Baseline:")
            || k.starts_with("JSC-LLInt:")),
        "jitdump tier prefix leaked into function names: {funcs:?}"
    );

    let lines = collect_code_functions(&profile, Granularity::Line);
    // Original TS lines 12..=15 for leafHash body (transpiled lines would be 3..=6).
    let has_exact_ts_line = lines.keys().any(|k| {
        k.starts_with("leafHash ")
            && (k.ends_with(":12") || k.ends_with(":13") || k.ends_with(":14"))
    });
    assert!(
        has_exact_ts_line,
        "expected remapped original TS line 12/13/14 for leafHash, got: {lines:?}"
    );

    // Stripped official Bun emits the matching `-profile.zip` debug archive hint.
    let expected_archive = if cfg!(target_os = "macos") {
        "bun-darwin-aarch64-profile.zip"
    } else {
        "bun-linux-x64-profile.zip"
    };
    let has_debug_setting = profile
        .settings()
        .iter()
        .any(|(k, v)| k.starts_with("bun debug ") && v.contains(expected_archive));
    assert!(
        has_debug_setting,
        "expected bun debug setting mentioning {expected_archive}, got: {:?}",
        profile.settings()
    );
}

#[test]
fn bun_all_jit_tiers_across_pinned_versions() {
    let versions = bun_versions();
    if versions.is_empty() {
        return;
    }
    let dir = ScratchDir::new("bun-tiers");
    let script = dir.path().join("tiers.js");
    std::fs::write(
        &script,
        r#"function tierLeaf(x) {
  let h = x >>> 0;
  for (let i = 0; i < 30; i++) {
    h = Math.imul(h ^ (h >>> 15), 0x85ebca6b) >>> 0;
  }
  return h;
}
function tierCaller(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s = (s + tierLeaf(i)) >>> 0;
  return s;
}
const batch = process.env.BUN_JSC_useJIT === "0" ? 20000 : 200000;
const deadline = Date.now() + 15000;
let acc = 0;
while (Date.now() < deadline) {
  acc = (acc + tierCaller(batch)) >>> 0;
}
console.log(acc);
"#,
    )
    .expect("write tiers.js");

    let tiers: &[(&str, Option<(&str, &str)>)] = &[
        ("llint", Some(("BUN_JSC_useJIT", "0"))),
        ("baseline", Some(("BUN_JSC_useDFGJIT", "0"))),
        ("dfg", Some(("BUN_JSC_useFTLJIT", "0"))),
        ("ftl", None),
    ];

    for (ver, bun) in &versions {
        for &(tier, env_pair) in tiers {
            let mut cmd = Command::new(bun);
            cmd.arg(&script);
            if let Some((k, v)) = env_pair {
                cmd.env(k, v);
            }
            let profile = record_bun_until(cmd, Duration::from_secs(15), |profile| {
                profile.samples() >= usize::from(TIER_MIN_SAMPLES)
                    && collect_code_functions(profile, Granularity::Function)
                        .keys()
                        .any(|k| k == "tierLeaf" || k == "tierCaller")
            });
            let funcs = collect_code_functions(&profile, Granularity::Function);
            assert!(
                funcs.keys().any(|k| k == "tierLeaf" || k == "tierCaller"),
                "Bun {ver} tier {tier}: expected tierLeaf/tierCaller in --stacks code, got {funcs:?}"
            );
            let (truncated, total, rate) = truncation_counts(&profile);
            assert!(
                rate <= TIER_MAX_TRUNCATION_RATE,
                "Bun {ver} tier {tier}: truncation rate {:.2}% ({truncated}/{total}) too high",
                rate * 100.0
            );
        }
    }
}

#[test]
fn tier_sample_floor_tolerates_single_startup_truncation() {
    let single_startup_rate = 1.0 / f64::from(TIER_MIN_SAMPLES);
    assert!(
        single_startup_rate <= TIER_MAX_TRUNCATION_RATE,
        "TIER_MIN_SAMPLES ({TIER_MIN_SAMPLES}) must be large enough that one startup truncation ({:.2}%) stays within {:.2}%",
        single_startup_rate * 100.0,
        TIER_MAX_TRUNCATION_RATE * 100.0,
    );
}

#[test]
fn bun_callbacks_async_and_worker_threads() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-async-worker");
    let worker_js = dir.path().join("worker.js");
    std::fs::write(
        &worker_js,
        r"function workerBurn(n) {
  let h = 1;
  for (let i = 0; i < n; i++) h = Math.imul(h ^ i, 0x85ebca6b) >>> 0;
  return h;
}
self.onmessage = () => {
  const end = Date.now() + 15000;
  let acc = 0;
  while (Date.now() < end) acc = (acc + workerBurn(20000)) >>> 0;
  self.postMessage(acc);
};
",
    )
    .expect("write worker.js");

    let main_js = dir.path().join("main.js");
    std::fs::write(
        &main_js,
        format!(
            r#"function mapStep(v) {{
  let h = v >>> 0;
  for (let i = 0; i < 60; i++) h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35) >>> 0;
  return h;
}}
async function asyncDriver() {{
  const w = new Worker({worker_path:?});
  const done = new Promise((resolve) => {{ w.onmessage = (e) => {{ w.terminate(); resolve(e.data); }}; }});
  w.postMessage("go");
  const arr = Array.from({{ length: 400 }}, (_, i) => i + 1);
  const end = Date.now() + 15000;
  let acc = 0;
  while (Date.now() < end) {{
    const mapped = arr.map(mapStep);
    acc = (acc + mapped[0]) >>> 0;
  }}
  const wres = await done;
  console.log(acc, wres);
}}
await asyncDriver();
"#,
            worker_path = worker_js.to_string_lossy()
        ),
    )
    .expect("write main.js");

    let mut cmd = Command::new(&bun);
    cmd.arg(&main_js);
    let profile = record_bun_until(cmd, Duration::from_secs(15), |profile| {
        let funcs = collect_code_functions(profile, Granularity::Function);
        funcs.keys().any(|k| k == "mapStep") && funcs.keys().any(|k| k == "workerBurn")
    });
    let funcs = collect_code_functions(&profile, Granularity::Function);
    assert!(
        funcs.keys().any(|k| k == "mapStep"),
        "expected Array.map callback mapStep, got: {funcs:?}"
    );
    assert!(
        funcs.keys().any(|k| k == "workerBurn"),
        "expected Worker thread function workerBurn, got: {funcs:?}"
    );
}

#[test]
fn bun_compiled_renamed_bytecode_executable() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-compile");
    let script = write_ts_workload(dir.path());
    let server = dir.path().join("server");

    let status = Command::new(&bun)
        .args(["build", "--compile", "--bytecode"])
        .arg(&script)
        .arg("--outfile")
        .arg(&server)
        .status()
        .expect("bun build --compile");
    assert!(status.success(), "bun build --compile --bytecode failed");

    let profile = record_bun(Command::new(&server));
    let funcs = collect_code_functions(&profile, Granularity::Function);
    assert!(
        funcs.keys().any(|k| k == "leafHash"),
        "expected leafHash from renamed --compile --bytecode binary, got: {funcs:?}"
    );
    assert!(
        funcs.keys().any(|k| k == "middleScore"),
        "expected middleScore from renamed --compile --bytecode binary, got: {funcs:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bun_aot_symbols_and_plain_aot_note() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-aot");
    let script = dir.path().join("aot.ts");
    std::fs::write(
        &script,
        r"function aotHotLeaf(n: number): number {
  let s = 0;
  for (let i = 0; i < n; i++) s = (s + Math.imul(i ^ 0x5bd1e995, 0x27d4eb2d)) >>> 0;
  return s;
}
const end = Date.now() + 450;
let acc = 0;
while (Date.now() < end) acc = (acc + aotHotLeaf(50000)) >>> 0;
console.log(acc);
",
    )
    .expect("write aot.ts");

    let aot_sym = dir.path().join("aot_sym");
    let st1 = Command::new(&bun)
        .args(["compile", "--aot-symbols"])
        .arg(&script)
        .arg("--outfile")
        .arg(&aot_sym)
        .status()
        .expect("bun compile --aot-symbols");
    assert!(st1.success(), "bun compile --aot-symbols failed");

    let prof_sym = record_bun(Command::new(&aot_sym));
    let rate = truncation_rate(&prof_sym);
    assert!(
        rate <= 0.01,
        "AOT --aot-symbols truncation rate {:.2}% too high",
        rate * 100.0
    );
    let funcs = collect_code_functions(&prof_sym, Granularity::Function);
    assert!(
        funcs.keys().any(|k| k == "aotHotLeaf"),
        "expected aotHotLeaf as interpreted frame in --stacks code, got: {funcs:?}"
    );

    let aot_plain = dir.path().join("aot_plain");
    let st2 = Command::new(&bun)
        .arg("compile")
        .arg(&script)
        .arg("--outfile")
        .arg(&aot_plain)
        .status()
        .expect("bun compile");
    assert!(st2.success(), "bun compile failed");

    let prof_plain = record_bun(Command::new(&aot_plain));
    let has_aot_note = prof_plain
        .settings()
        .iter()
        .any(|(k, v)| k.starts_with("bun aot ") && *v == "missing-symbols");
    assert!(
        has_aot_note,
        "expected bun aot missing-symbols setting for plain AOT binary, got: {:?}",
        prof_plain.settings()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bun_attach_with_and_without_pc_map_env() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-attach");
    let script = dir.path().join("attach.js");
    std::fs::write(
        &script,
        r#"function attachLeaf(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s = (s + Math.imul(i ^ 0x5bd1e995, 0x27d4eb2d)) >>> 0;
  return s;
}
function attachMid() {
  let t = 0;
  for (let r = 0; r < 100; r++) t = (t + attachLeaf(15000)) >>> 0;
  return t;
}
console.log("READY");
const end = Date.now() + 60000;
let acc = 0;
while (Date.now() < end) acc = (acc + attachMid()) >>> 0;
console.log(acc);
"#,
    )
    .expect("write attach.js");

    let has_attach_func = |profile: &Profile| {
        collect_code_functions(profile, Granularity::Function)
            .keys()
            .any(|k| k == "attachLeaf" || k == "attachMid")
    };
    let has_missing_pc_map = |profile: &Profile| {
        profile
            .settings()
            .iter()
            .any(|(k, v)| k.starts_with("bun pc-map ") && *v == "missing")
    };

    for with_pc_map in [false, true] {
        let mut child_cmd = Command::new(&bun);
        child_cmd
            .arg(&script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if with_pc_map {
            child_cmd.env("BUN_JSC_alwaysGeneratePCToCodeOriginMap", "1");
        }
        let mut child = Reaped(child_cmd.spawn().expect("spawn bun for attach"));
        let pid = child.0.id();

        // Wait for READY line on stdout so Bun has loaded and started its loop.
        {
            use std::io::{BufRead as _, BufReader};
            let stdout = child.0.stdout.take().expect("child stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
        }

        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let options = RecordOptions::default();
        let mut publish = |profile: Profile| {
            let ready = has_attach_func(&profile) && (with_pc_map || has_missing_pc_map(&profile));
            if ready || started.elapsed() >= Duration::from_secs(30) {
                stop.store(true, Ordering::Relaxed);
            }
        };
        let mut watch = Watch {
            every: WATCH_EVERY,
            publish: &mut publish,
            stop: &stop,
            save: None,
        };
        let attachment = record_attached(pid, &options, &mut watch).expect("attach bun");
        drop(child);

        let profile = attachment.profile;
        let funcs = collect_code_functions(&profile, Granularity::Function);
        assert!(
            funcs.keys().any(|k| k == "attachLeaf" || k == "attachMid"),
            "attach (pc_map={with_pc_map}): expected attachLeaf/attachMid, got: {funcs:?}"
        );
        if !with_pc_map {
            assert!(
                has_missing_pc_map(&profile),
                "expected bun pc-map missing note when attaching without env var"
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_official_bun_attach_refuses_with_signing_hint() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let mut child = Command::new(&bun)
        .args(["-e", "console.log('READY'); setTimeout(() => {}, 5000)"]) // sleep-ok: parked
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn official bun");
    {
        use std::io::{BufRead as _, BufReader};
        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
    }

    let stop = AtomicBool::new(false);
    let options = RecordOptions::default();
    let mut publish = |_p: Profile| {};
    let mut watch = Watch {
        every: WATCH_EVERY,
        publish: &mut publish,
        stop: &stop,
        save: None,
    };
    let err = record_attached(child.id(), &options, &mut watch)
        .expect_err("attaching to official signed macOS Bun must be refused");
    let _ = child.kill();
    let _ = child.wait();
    let msg = err.to_string();
    assert!(
        msg.contains("get-task-allow") || msg.contains("hardened"),
        "expected signing hint on macOS attach refusal, got: {msg}"
    );
}

#[test]
fn bun_second_opinion_agrees_with_bun_cpu_prof() {
    let Some(bun) = bun_bin("1.5.0").or_else(|| bun_bin("latest")) else {
        return;
    };
    let dir = ScratchDir::new("bun-second-opinion");
    let script = dir.path().join("hot.js");
    std::fs::write(
        &script,
        r"function dominantKernel(n) {
  let h = 1;
  for (let i = 0; i < n; i++) h = Math.imul(h ^ (h >>> 15), 0x85ebca6b) >>> 0;
  return h;
}
const deadline = Date.now() + 350;
let acc = 0;
while (Date.now() < deadline) {
  acc = (acc + dominantKernel(80000)) >>> 0;
}
console.log(acc);
",
    )
    .expect("write hot.js");

    let prof_dir = dir.path().join("cpuprof");
    std::fs::create_dir_all(&prof_dir).expect("mkdir cpuprof");
    let status = Command::new(&bun)
        .args(["--cpu-prof", "--cpu-prof-dir"])
        .arg(&prof_dir)
        .arg(&script)
        .status()
        .expect("run bun --cpu-prof");
    assert!(status.success(), "bun --cpu-prof failed");

    let cpuprof_text = std::fs::read_dir(&prof_dir)
        .expect("read cpuprof dir")
        .filter_map(Result::ok)
        .find_map(|e| {
            let p = e.path();
            (p.extension().and_then(|s| s.to_str()) == Some("cpuprofile"))
                .then(|| std::fs::read_to_string(&p).ok())
                .flatten()
        })
        .expect("expected .cpuprofile file from bun --cpu-prof");
    assert!(
        cpuprof_text.contains("dominantKernel"),
        "bun --cpu-prof should report dominantKernel"
    );

    let mut cmd = Command::new(&bun);
    cmd.arg(&script);
    let profile = record_bun(cmd);
    let funcs = collect_self_code_functions(&profile, Granularity::Function);
    let top_js = funcs
        .iter()
        .max_by_key(|&(_, w)| *w)
        .map(|(k, _)| k.as_str());
    assert_eq!(
        top_js,
        Some("dominantKernel"),
        "microscope and bun --cpu-prof must agree on hottest JS function; got {funcs:?}"
    );
}
