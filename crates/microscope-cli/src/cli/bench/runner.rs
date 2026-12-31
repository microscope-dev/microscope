//! Paired benchmark runner, multi-build calibration, per-invocation output
//! validation, bounded follow-up profiling, and multi-candidate ranking.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use microscope_engine::backend::{
    apply_bench_cpu_affinity, children_cpu_time_ns, host_cpu_model, host_kernel_release,
    open_bench_pmu, sha256_file_hex, sha256_hex,
};
use microscope_engine::profiler::{
    HwCounters, KernelStacks, Preset, Profile, RecordOptions, Watch, record_watched,
};

use super::args::{BenchArgs, BenchEnvVar};
use super::report::{
    BENCH_SCHEMA_VERSION, BenchEnvironmentMeta, BenchReport, BuildCalibration, CalibrationSummary,
    CandidateBenchReport, ExecutableIdentity, PhaseFailure, ProfileExplanation,
    explain_profile_diff,
};
use super::stats::{
    PairObservation, PairOrder, SideMeasurement, Verdict, balanced_pair_order, evaluate_pairs,
    paired_pct_change,
};

pub(crate) const MAX_CALIBRATION_WORK_COUNT: u64 = 1024;
const MAX_DIAGNOSTIC_STDERR_BYTES: usize = 512;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_program(program: &str) -> Result<(PathBuf, ExecutableIdentity)> {
    let direct = Path::new(program);
    let resolved = if direct.components().count() > 1 {
        if !direct.exists() {
            bail!("executable not found: {program}");
        }
        direct.to_path_buf()
    } else {
        std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(program))
                    .find(|candidate| candidate.is_file())
            })
            .ok_or_else(|| anyhow::anyhow!("executable {program:?} not found on PATH"))?
    };
    let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let sha256 = sha256_file_hex(&canonical).ok();
    Ok((
        canonical.clone(),
        ExecutableIdentity {
            command: program.to_owned(),
            resolved_path: Some(canonical.to_string_lossy().into_owned()),
            sha256,
        },
    ))
}

fn build_command(
    program: &Path,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(shared_args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for var in shared_env.iter().chain(role_env) {
        cmd.env(&var.key, &var.value);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

struct InvocationResult {
    wall_ns: u64,
    cpu_ns: Option<u64>,
    cycles: Option<u64>,
    instructions: Option<u64>,
    pmu_reason: Option<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_single_invocation(
    program: &Path,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    timeout: Option<Duration>,
    want_pmu: bool,
) -> Result<InvocationResult> {
    let mut cmd = build_command(program, shared_args, cwd, shared_env, role_env);
    let cpu_before = children_cpu_time_ns();
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", program.display()))?;
    let child_pid = child.id();
    let (pmu_guard, pmu_open_reason) = if want_pmu {
        open_bench_pmu(child_pid)
    } else {
        (None, None)
    };

    // Drain stdout and stderr on helper threads so large output never deadlocks pipes.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });

    let mut timed_out = false;
    let status = if let Some(limit) = timeout {
        loop {
            if let Some(status) = child.try_wait().context("waiting for child process")? {
                break status;
            }
            if started.elapsed() >= limit {
                timed_out = true;
                let _ = child.kill();
                break child.wait().context("reaping timed-out child")?;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    } else {
        child.wait().context("waiting for child process")?
    };

    let wall_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let cpu_after = children_cpu_time_ns();
    let cpu_ns = match (cpu_before, cpu_after) {
        (Some(b), Some(a)) => Some(a.saturating_sub(b)),
        _ => None,
    };

    let (cycles, instructions, pmu_read_reason) =
        pmu_guard.map_or((None, None, pmu_open_reason), |guard| guard.read());

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;

    Ok(InvocationResult {
        wall_ns,
        cpu_ns,
        cycles,
        instructions,
        pmu_reason: pmu_read_reason,
        exit_code: status.code(),
        signal,
        timed_out,
        stdout,
        stderr,
    })
}

/// Computes a boundary-preserving digest over an ordered sequence of invocation
/// `(stdout_len, stdout_sha256)` records so `["ab", "c"]` and `["a", "bc"]`
/// always produce distinct batch digests. For a single invocation, returns its
/// plain SHA-256 hex digest directly.
pub(crate) fn framed_batch_sha256(invocations: &[(usize, String)]) -> Option<String> {
    if invocations.is_empty() {
        return None;
    }
    if let [(_, only)] = invocations {
        return Some(only.clone());
    }
    let mut framed = Vec::with_capacity(8 + invocations.len() * 72);
    framed.extend_from_slice(&(invocations.len() as u64).to_le_bytes());
    for (byte_len, digest) in invocations {
        framed.extend_from_slice(&(*byte_len as u64).to_le_bytes());
        framed.extend_from_slice(digest.as_bytes());
    }
    Some(sha256_hex(&framed))
}

/// Compares baseline and candidate per-invocation SHA-256 sequences in order.
/// Returns `Some((1-indexed invocation, diagnostic message))` on the first mismatch.
pub(crate) fn compare_batch_outputs(
    context: &str,
    work_count: u64,
    base_m: &SideMeasurement,
    cand_m: &SideMeasurement,
) -> Option<(u64, String)> {
    let min_len = base_m
        .invocation_output_sha256
        .len()
        .min(cand_m.invocation_output_sha256.len());
    for idx in 0..min_len {
        let base_h = base_m
            .invocation_output_sha256
            .get(idx)
            .map_or("none", String::as_str);
        let cand_h = cand_m
            .invocation_output_sha256
            .get(idx)
            .map_or("none", String::as_str);
        if base_h != cand_h {
            let inv_num = u64::try_from(idx + 1).unwrap_or(u64::MAX);
            return Some((
                inv_num,
                format!(
                    "{context} invocation {inv_num} of {work_count}: output SHA-256 mismatch (baseline={base_h}, candidate={cand_h})"
                ),
            ));
        }
    }
    if base_m.invocation_output_sha256.len() != cand_m.invocation_output_sha256.len() {
        let inv_num = u64::try_from(min_len + 1).unwrap_or(u64::MAX);
        return Some((
            inv_num,
            format!(
                "{context} invocation {inv_num} of {work_count}: mismatched batch invocation count (baseline={}, candidate={})",
                base_m.invocation_output_sha256.len(),
                cand_m.invocation_output_sha256.len(),
            ),
        ));
    }
    if base_m.output_sha256 != cand_m.output_sha256 {
        return Some((
            1,
            format!(
                "{context} invocation 1 of {work_count}: batch output SHA-256 mismatch (baseline={}, candidate={})",
                base_m.output_sha256.as_deref().unwrap_or("none"),
                cand_m.output_sha256.as_deref().unwrap_or("none"),
            ),
        ));
    }
    None
}

fn run_validator(
    validator_cmd: &str,
    role: &str,
    invocation: u64,
    exit_code: Option<i32>,
    stdout: &[u8],
) -> Result<(), String> {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "microscope-bench-val-{}-{role}-{seq}.out",
        std::process::id()
    ));
    std::fs::write(&tmp, stdout).map_err(|err| format!("writing validator output file: {err}"))?;
    let output = Command::new("sh")
        .arg("-c")
        .arg(validator_cmd)
        .env("MICROSCOPE_BENCH_OUTPUT_FILE", &tmp)
        .env("MICROSCOPE_BENCH_ROLE", role)
        .env("MICROSCOPE_BENCH_INVOCATION", invocation.to_string())
        .env(
            "MICROSCOPE_BENCH_EXIT_CODE",
            exit_code.map_or_else(|| "signal".to_owned(), |c| c.to_string()),
        )
        .output();
    let _ = std::fs::remove_file(&tmp);
    match output {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let msg = String::from_utf8_lossy(&out.stderr);
            let snippet: String = msg.chars().take(MAX_DIAGNOSTIC_STDERR_BYTES).collect();
            Err(format!(
                "validator failed (exit {:?}){}",
                out.status.code(),
                if snippet.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", snippet.trim())
                }
            ))
        }
        Err(err) => Err(format!("failed to invoke validator: {err}")),
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "explicit measurement inputs with per-invocation validation and batch hashing"
)]
pub(crate) fn measure_side(
    program: &Path,
    role: &str,
    work_count: u64,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    timeout: Option<Duration>,
    check_output: bool,
    validator: Option<&str>,
) -> Result<SideMeasurement> {
    let mut total_wall_ns = 0_u64;
    let mut total_cpu_ns = 0_u64;
    let mut have_cpu = true;
    let mut total_cycles = 0_u64;
    let mut have_cycles = true;
    let mut total_insns = 0_u64;
    let mut have_insns = true;
    let mut pmu_reason: Option<String> = None;
    let mut last_exit_code = Some(0);
    let mut last_signal = None;
    let mut timed_out = false;
    let mut failure_detail: Option<String> = None;
    let mut failed_invocation: Option<u64> = None;
    let mut check_ok = true;
    let mut inv_digests: Vec<(usize, String)> = Vec::new();

    for iter in 0..work_count {
        let inv_num = iter + 1;
        let inv = run_single_invocation(
            program,
            shared_args,
            cwd,
            shared_env,
            role_env,
            timeout,
            true,
        )?;
        total_wall_ns = total_wall_ns.saturating_add(inv.wall_ns);
        match inv.cpu_ns {
            Some(c) => total_cpu_ns = total_cpu_ns.saturating_add(c),
            None => have_cpu = false,
        }
        match inv.cycles {
            Some(c) => total_cycles = total_cycles.saturating_add(c),
            None => have_cycles = false,
        }
        match inv.instructions {
            Some(i) => total_insns = total_insns.saturating_add(i),
            None => have_insns = false,
        }
        if pmu_reason.is_none() {
            pmu_reason = inv.pmu_reason;
        }
        last_exit_code = inv.exit_code;
        last_signal = inv.signal;
        timed_out |= inv.timed_out;

        if check_output {
            inv_digests.push((inv.stdout.len(), sha256_hex(&inv.stdout)));
        }

        if inv.timed_out {
            if failure_detail.is_none() {
                failed_invocation = Some(inv_num);
                failure_detail = Some(format!(
                    "{role} ({}) invocation {inv_num} of {work_count}: timed out",
                    program.display()
                ));
            }
            check_ok = false;
            break;
        }
        if inv.signal.is_some() || inv.exit_code != Some(0) {
            let stderr_snippet: String = String::from_utf8_lossy(&inv.stderr)
                .chars()
                .take(MAX_DIAGNOSTIC_STDERR_BYTES)
                .collect();
            if failure_detail.is_none() {
                failed_invocation = Some(inv_num);
                failure_detail = Some(format!(
                    "{role} ({}) invocation {inv_num} of {work_count}: failed (exit {:?}, signal {:?}){}",
                    program.display(),
                    inv.exit_code,
                    inv.signal,
                    if stderr_snippet.trim().is_empty() {
                        String::new()
                    } else {
                        format!(": {}", stderr_snippet.trim())
                    }
                ));
            }
            check_ok = false;
            break;
        }
        if let Some(cmd) = validator
            && let Err(reason) = run_validator(cmd, role, inv_num, inv.exit_code, &inv.stdout)
        {
            if failure_detail.is_none() {
                failed_invocation = Some(inv_num);
                failure_detail = Some(format!(
                    "{role} ({}) invocation {inv_num} of {work_count}: {reason}",
                    program.display()
                ));
            }
            check_ok = false;
            // Continue remaining invocations so call counters stay aligned while
            // never letting a later passing execution clear `check_ok` or `failure_detail`.
        }
    }

    let output_sha256 = check_output
        .then(|| framed_batch_sha256(&inv_digests))
        .flatten();
    let invocation_output_sha256: Vec<String> = inv_digests.into_iter().map(|(_, h)| h).collect();

    Ok(SideMeasurement {
        wall_ns: total_wall_ns,
        cpu_ns: have_cpu.then_some(total_cpu_ns),
        cycles: have_cycles.then_some(total_cycles),
        instructions: have_insns.then_some(total_insns),
        pmu_unavailable_reason: (!have_cycles || !have_insns)
            .then(|| pmu_reason.unwrap_or_else(|| "hardware PMU counters unavailable".to_owned())),
        exit_code: last_exit_code,
        signal: last_signal,
        timed_out,
        output_sha256,
        invocation_output_sha256,
        failed_invocation,
        check_ok,
        failure_detail,
    })
}

fn phase_failure_from_side(
    phase: &'static str,
    build: &str,
    command: &str,
    round: Option<u32>,
    side: &SideMeasurement,
) -> PhaseFailure {
    PhaseFailure {
        phase,
        build: build.to_owned(),
        command: command.to_owned(),
        round,
        invocation: side.failed_invocation.or(Some(1)),
        exit_code: side.exit_code,
        signal: side.signal,
        timed_out: side.timed_out,
        detail: side
            .failure_detail
            .clone()
            .unwrap_or_else(|| format!("{build} failed during {phase}")),
    }
}

/// Calibrates a common `work_count` across ALL participating builds (baseline
/// and every candidate) so the fastest build satisfies `target_ns` (or hits
/// `max_work`), recording achieved durations and any cap/shortfall.
pub(crate) fn calibrate_all_builds<F>(
    target_ns: u64,
    max_work: u64,
    builds: &[(String, String)],
    check_output: bool,
    mut measure_round: F,
) -> Result<std::result::Result<(u64, CalibrationSummary), Vec<PhaseFailure>>>
where
    F: FnMut(u64) -> Result<Vec<SideMeasurement>>,
{
    let mut work = 1_u64;
    let mut round_num = 0_u32;
    loop {
        round_num = round_num.saturating_add(1);
        let measurements = measure_round(work)?;
        let mut failures = Vec::new();
        for ((role, command), side) in builds.iter().zip(&measurements) {
            if !side.succeeded() {
                failures.push(phase_failure_from_side(
                    "calibration",
                    role,
                    command,
                    Some(round_num),
                    side,
                ));
            }
        }
        if failures.is_empty()
            && check_output
            && let Some(base_m) = measurements.first()
        {
            for ((role, command), cand_m) in builds.iter().zip(&measurements).skip(1) {
                if let Some((inv_num, detail)) =
                    compare_batch_outputs("calibration", work, base_m, cand_m)
                {
                    failures.push(PhaseFailure {
                        phase: "calibration",
                        build: role.clone(),
                        command: command.clone(),
                        round: Some(round_num),
                        invocation: Some(inv_num),
                        exit_code: cand_m.exit_code,
                        signal: cand_m.signal,
                        timed_out: cand_m.timed_out,
                        detail,
                    });
                }
            }
        }
        if !failures.is_empty() {
            return Ok(Err(failures));
        }

        let min_wall_ns = measurements.iter().map(|m| m.wall_ns).min().unwrap_or(0);
        if min_wall_ns >= target_ns || work >= max_work {
            let build_results: Vec<BuildCalibration> = builds
                .iter()
                .zip(&measurements)
                .map(|((role, command), m)| BuildCalibration {
                    build: role.clone(),
                    command: command.clone(),
                    achieved_wall_ns: m.wall_ns,
                    met_target: m.wall_ns >= target_ns,
                    shortfall_ns: target_ns.saturating_sub(m.wall_ns),
                })
                .collect();
            let shortfall = min_wall_ns < target_ns;
            let capped = work >= max_work && shortfall;
            let note = if capped {
                Some(format!(
                    "Calibration reached the work_count cap ({max_work}) before the fastest build met the target duration."
                ))
            } else if shortfall {
                Some("Fastest participating build remained below the target duration.".to_owned())
            } else {
                None
            };
            return Ok(Ok((
                work,
                CalibrationSummary {
                    target_ns,
                    chosen_work_count: work,
                    max_work_count: max_work,
                    capped,
                    shortfall,
                    builds: build_results,
                    note,
                },
            )));
        }

        let next = if min_wall_ns == 0 {
            work.saturating_mul(2)
        } else {
            let needed =
                (u128::from(work) * u128::from(target_ns)).div_ceil(u128::from(min_wall_ns));
            u64::try_from(needed)
                .unwrap_or(max_work)
                .max(work.saturating_add(1))
        };
        work = next.min(max_work);
    }
}

fn load_replay_order(path: &Path) -> Result<Vec<PairOrder>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading --replay-order {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing --replay-order {}", path.display()))?;
    let pairs = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("pairs"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not contain a `candidates[0].pairs` array from `microscope bench --json`",
                path.display()
            )
        })?;
    let mut order = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let token = pair
            .get("order")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("pair entry missing `order` field"))?;
        order.push(PairOrder::parse(token).map_err(anyhow::Error::msg)?);
    }
    if order.is_empty() {
        bail!("--replay-order file contained zero pairs");
    }
    Ok(order)
}

enum FollowupOutcome {
    Ok {
        profile: Profile,
        stdout_sha256: Option<String>,
    },
    Failed(PhaseFailure),
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "runs bounded follow-up profiling with optional timeout, exit-status checks, and output validation"
)]
fn record_followup_profile(
    program: &Path,
    role: &str,
    command_label: &str,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    cpus: Option<&microscope_engine::profiler::CpuList>,
    timeout: Option<Duration>,
    check_output: bool,
    validator: Option<&str>,
    out_path: &Path,
) -> Result<FollowupOutcome> {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let capture_stdout = check_output || validator.is_some();
    let stdout_path = capture_stdout.then(|| {
        std::env::temp_dir().join(format!(
            "microscope-bench-prof-out-{}-{role}-{seq}.tmp",
            std::process::id()
        ))
    });
    let stderr_path = std::env::temp_dir().join(format!(
        "microscope-bench-prof-err-{}-{role}-{seq}.tmp",
        std::process::id()
    ));

    let mut cmd = Command::new(program);
    cmd.args(shared_args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for var in shared_env.iter().chain(role_env) {
        cmd.env(&var.key, &var.value);
    }
    cmd.stdin(Stdio::null());
    if let Some(path) = &stdout_path {
        let file = std::fs::File::create(path)
            .with_context(|| format!("creating temp stdout file {}", path.display()))?;
        cmd.stdout(Stdio::from(file));
    } else {
        cmd.stdout(Stdio::null());
    }
    let err_file = std::fs::File::create(&stderr_path)
        .with_context(|| format!("creating temp stderr file {}", stderr_path.display()))?;
    cmd.stderr(Stdio::from(err_file));

    let mut opts = RecordOptions::preset(Preset::Development);
    opts.kernel_stacks = KernelStacks::IfAble;
    opts.hw_counters = HwCounters::Basic;
    opts.cpus = cpus.cloned();
    opts.off_cpu = false;

    let stop = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_pair = Arc::new((Mutex::new(false), Condvar::new()));

    let watchdog = timeout.map(|limit| {
        let stop_ref = Arc::clone(&stop);
        let timed_out_ref = Arc::clone(&timed_out);
        let done_ref = Arc::clone(&done_pair);
        std::thread::spawn(move || {
            let (lock, cvar) = &*done_ref;
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (done, _) = cvar
                .wait_timeout_while(guard, limit, |finished| !*finished)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*done {
                timed_out_ref.store(true, Ordering::SeqCst);
                stop_ref.store(true, Ordering::SeqCst);
            }
        })
    });

    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {},
        stop: &stop,
        save: None,
    };
    let record_res = record_watched(cmd, &opts, &mut watch);

    {
        let (lock, cvar) = &*done_pair;
        let mut done = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *done = true;
        cvar.notify_one();
    }
    if let Some(handle) = watchdog {
        let _ = handle.join();
    }

    let stderr_bytes = std::fs::read(&stderr_path).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_path);
    let stdout_bytes = stdout_path
        .as_ref()
        .map(|p| {
            let b = std::fs::read(p).unwrap_or_default();
            let _ = std::fs::remove_file(p);
            b
        })
        .unwrap_or_default();

    let was_timed_out = timed_out.load(Ordering::SeqCst);
    let recording = match record_res {
        Ok(rec) => rec,
        Err(err) => {
            return Ok(FollowupOutcome::Failed(PhaseFailure {
                phase: "profile",
                build: role.to_owned(),
                command: command_label.to_owned(),
                round: None,
                invocation: Some(1),
                exit_code: None,
                signal: None,
                timed_out: was_timed_out,
                detail: if was_timed_out {
                    format!("{role} ({command_label}) timed out during follow-up profiling")
                } else {
                    format!("profiling {role} ({command_label}) failed: {err}")
                },
            }));
        }
    };

    let exit_code = recording.status.code();
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&recording.status);
    #[cfg(not(unix))]
    let signal = None;

    if was_timed_out {
        return Ok(FollowupOutcome::Failed(PhaseFailure {
            phase: "profile",
            build: role.to_owned(),
            command: command_label.to_owned(),
            round: None,
            invocation: Some(1),
            exit_code,
            signal,
            timed_out: true,
            detail: format!("{role} ({command_label}) timed out during follow-up profiling"),
        }));
    }

    if signal.is_some() || exit_code != Some(0) {
        let stderr_snippet: String = String::from_utf8_lossy(&stderr_bytes)
            .chars()
            .take(MAX_DIAGNOSTIC_STDERR_BYTES)
            .collect();
        return Ok(FollowupOutcome::Failed(PhaseFailure {
            phase: "profile",
            build: role.to_owned(),
            command: command_label.to_owned(),
            round: None,
            invocation: Some(1),
            exit_code,
            signal,
            timed_out: false,
            detail: format!(
                "{role} ({command_label}) failed during follow-up profiling (exit {exit_code:?}, signal {signal:?}){}",
                if stderr_snippet.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", stderr_snippet.trim())
                }
            ),
        }));
    }

    if let Some(val_cmd) = validator
        && let Err(reason) = run_validator(val_cmd, role, 1, exit_code, &stdout_bytes)
    {
        return Ok(FollowupOutcome::Failed(PhaseFailure {
            phase: "profile",
            build: role.to_owned(),
            command: command_label.to_owned(),
            round: None,
            invocation: Some(1),
            exit_code,
            signal,
            timed_out: false,
            detail: format!(
                "{role} ({command_label}) failed validation during follow-up profiling: {reason}"
            ),
        }));
    }

    recording
        .profile
        .write(out_path)
        .with_context(|| format!("writing follow-up profile {}", out_path.display()))?;
    let stdout_sha256 = check_output.then(|| sha256_hex(&stdout_bytes));
    Ok(FollowupOutcome::Ok {
        profile: recording.profile,
        stdout_sha256,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles final report metadata with consistent workload equivalence rules"
)]
fn finalize_report(
    args: &BenchArgs,
    baseline_id: ExecutableIdentity,
    effective_cpu: Option<String>,
    work_count: u64,
    calibration: Option<CalibrationSummary>,
    top_phase_failures: Vec<PhaseFailure>,
    candidates: Vec<CandidateBenchReport>,
) -> BenchReport {
    let (mut overall_verdict, mut winner, mut winner_note) = summarize_overall(&candidates);
    if !top_phase_failures.is_empty() {
        overall_verdict = Verdict::Invalid;
        winner = None;
        if winner_note.is_none() && candidates.len() > 1 {
            winner_note =
                Some("A benchmark phase failed before completion; no winner named.".to_owned());
        }
    }

    let cwd_str = args
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .map_or_else(
            || "unknown".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
    let shared_args_joined = args.args.join("\0");
    let any_verification_failed = overall_verdict == Verdict::Invalid
        || !top_phase_failures.is_empty()
        || candidates
            .iter()
            .any(|c| !c.phase_failures.is_empty() || c.pairs.iter().any(|p| !p.usable));
    let workload_equivalence =
        if (args.validator.is_some() || args.check_output) && any_verification_failed {
            "verification_failed"
        } else if args.validator.is_some() && args.check_output {
            "verified_by_stdout_sha256_and_validator"
        } else if args.validator.is_some() {
            "verified_by_validator"
        } else if args.check_output {
            "verified_by_stdout_sha256"
        } else if args.work.is_some() {
            "declared_work_count"
        } else {
            "unverified"
        };

    BenchReport {
        schema_version: BENCH_SCHEMA_VERSION,
        reader_version: microscope_engine::VERSION.to_owned(),
        reader_build_id: microscope_engine::BUILD_ID.to_owned(),
        baseline: baseline_id,
        environment: BenchEnvironmentMeta {
            cwd: cwd_str,
            requested_cpu: args.cpu.as_ref().map(ToString::to_string),
            effective_cpu,
            cpu_model: host_cpu_model(),
            os: std::env::consts::OS.to_owned(),
            kernel_release: Some(host_kernel_release()),
            process_startup_included: true,
            startup_note: "Each timed invocation includes process startup and teardown; repeating a process measures end-to-end process cost, not a single in-process function call.",
            workload_equivalence,
            workload_label: args.workload_label.clone(),
            shared_args: args.args.clone(),
            shared_args_sha256: sha256_hex(shared_args_joined.as_bytes()),
            declared_work_per_invocation: args.work,
            work_count_per_pair_side: work_count,
            warmup_per_build: args.warmup,
            calibration,
        },
        phase_failures: top_phase_failures,
        candidates,
        overall_verdict,
        winner,
        winner_note,
    }
}

fn invalidated_candidates_for_early_failure(
    candidate_targets: Vec<(PathBuf, ExecutableIdentity)>,
    failures: &[PhaseFailure],
    threshold: f64,
) -> Vec<CandidateBenchReport> {
    let summary_reason = failures.first().map_or_else(
        || "earlier benchmark phase failed".to_owned(),
        |f| {
            format!(
                "phase {} failed on {} (invocation {}): {}",
                f.phase,
                f.build,
                f.invocation.unwrap_or(1),
                f.detail
            )
        },
    );
    candidate_targets
        .into_iter()
        .enumerate()
        .map(|(idx, (_, cand_id))| {
            let role = format!("candidate-{}", idx + 1);
            let mut stats = evaluate_pairs(&[], threshold);
            stats.verdict = Verdict::Invalid;
            stats.verdict_reason = summary_reason.clone();
            let cand_failures: Vec<PhaseFailure> = failures
                .iter()
                .filter(|f| f.build == role || f.build == "baseline")
                .cloned()
                .collect();
            CandidateBenchReport {
                candidate_index: idx + 1,
                candidate: cand_id,
                stats,
                pairs: Vec::new(),
                phase_failures: cand_failures,
                profile_explanation: None,
            }
        })
        .collect()
}

/// Executes the full paired benchmark workflow and returns the structured report.
#[expect(
    clippy::too_many_lines,
    reason = "coordinates affinity validation, multi-build calibration, validated warmups, balanced pairs, and bounded follow-up profiling"
)]
pub fn execute_bench(args: &BenchArgs) -> Result<BenchReport> {
    let (baseline_path, baseline_id) = resolve_program(&args.baseline)?;
    let mut candidate_targets = Vec::with_capacity(args.candidate.len());
    for spec in &args.candidate {
        candidate_targets.push(resolve_program(spec)?);
    }

    // Validate and pin CPU affinity BEFORE measuring; never silently claim a failed pin.
    let (effective_cpu, _affinity_guard) =
        apply_bench_cpu_affinity(args.cpu.as_ref()).map_err(anyhow::Error::msg)?;

    let order = if let Some(parsed) = &args.order {
        parsed.0.clone()
    } else if let Some(path) = &args.replay_order {
        load_replay_order(path)?
    } else {
        balanced_pair_order(args.repeat, args.seed)
    };

    // Calibrate across ALL participating builds outside measured pairs.
    let (work_count, calibration) = if let Some(min_dur) = args.min_duration {
        let target_ns = u64::try_from(min_dur.as_nanos()).unwrap_or(u64::MAX);
        let mut builds: Vec<(String, String)> = Vec::with_capacity(1 + candidate_targets.len());
        builds.push(("baseline".to_owned(), baseline_id.command.clone()));
        for (idx, (_, cid)) in candidate_targets.iter().enumerate() {
            builds.push((format!("candidate-{}", idx + 1), cid.command.clone()));
        }
        match calibrate_all_builds(
            target_ns,
            MAX_CALIBRATION_WORK_COUNT,
            &builds,
            args.check_output,
            |work| {
                let mut res = Vec::with_capacity(1 + candidate_targets.len());
                res.push(measure_side(
                    &baseline_path,
                    "baseline-calibration",
                    work,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.baseline_env,
                    args.timeout,
                    args.check_output,
                    args.validator.as_deref(),
                )?);
                for (idx, (cand_path, _)) in candidate_targets.iter().enumerate() {
                    let role = format!("candidate-{}-calibration", idx + 1);
                    res.push(measure_side(
                        cand_path,
                        &role,
                        work,
                        &args.args,
                        args.cwd.as_deref(),
                        &args.env,
                        &args.candidate_env,
                        args.timeout,
                        args.check_output,
                        args.validator.as_deref(),
                    )?);
                }
                Ok(res)
            },
        )? {
            Ok((work, summary)) => (work, Some(summary)),
            Err(failures) => {
                let candidates = invalidated_candidates_for_early_failure(
                    candidate_targets,
                    &failures,
                    args.threshold,
                );
                return Ok(finalize_report(
                    args,
                    baseline_id,
                    effective_cpu,
                    1,
                    None,
                    failures,
                    candidates,
                ));
            }
        }
    } else {
        (1, None)
    };

    // Validated warmups (outside timed comparison).
    let mut warmup_failures = Vec::new();
    for round in 1..=args.warmup {
        let base_m = measure_side(
            &baseline_path,
            "baseline-warmup",
            work_count,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.timeout,
            args.check_output,
            args.validator.as_deref(),
        )?;
        if !base_m.succeeded() {
            warmup_failures.push(phase_failure_from_side(
                "warmup",
                "baseline",
                &baseline_id.command,
                Some(round),
                &base_m,
            ));
        }
        for (idx, (cand_path, cand_id)) in candidate_targets.iter().enumerate() {
            let role = format!("candidate-{}", idx + 1);
            let cand_m = measure_side(
                cand_path,
                &format!("{role}-warmup"),
                work_count,
                &args.args,
                args.cwd.as_deref(),
                &args.env,
                &args.candidate_env,
                args.timeout,
                args.check_output,
                args.validator.as_deref(),
            )?;
            if !cand_m.succeeded() {
                warmup_failures.push(phase_failure_from_side(
                    "warmup",
                    &role,
                    &cand_id.command,
                    Some(round),
                    &cand_m,
                ));
            } else if args.check_output
                && base_m.succeeded()
                && let Some((inv_num, detail)) = compare_batch_outputs(
                    &format!("warmup round {round}"),
                    work_count,
                    &base_m,
                    &cand_m,
                )
            {
                warmup_failures.push(PhaseFailure {
                    phase: "warmup",
                    build: role,
                    command: cand_id.command.clone(),
                    round: Some(round),
                    invocation: Some(inv_num),
                    exit_code: cand_m.exit_code,
                    signal: cand_m.signal,
                    timed_out: cand_m.timed_out,
                    detail,
                });
            }
        }
        if !warmup_failures.is_empty() {
            break;
        }
    }
    if !warmup_failures.is_empty() {
        let candidates = invalidated_candidates_for_early_failure(
            candidate_targets,
            &warmup_failures,
            args.threshold,
        );
        return Ok(finalize_report(
            args,
            baseline_id,
            effective_cpu,
            work_count,
            calibration,
            warmup_failures,
            candidates,
        ));
    }

    let mut per_candidate_pairs: Vec<Vec<PairObservation>> =
        vec![Vec::with_capacity(order.len()); candidate_targets.len()];

    // Balanced interleaved execution across pairs (and rotated candidate order when >1 candidate).
    for (pair_idx, &pair_order) in order.iter().enumerate() {
        let pair_num = u32::try_from(pair_idx + 1).unwrap_or(u32::MAX);
        let num_cands = candidate_targets.len();
        for offset in 0..num_cands {
            let cand_idx = (pair_idx + offset) % num_cands;
            let Some((cand_path, _)) = candidate_targets.get(cand_idx) else {
                continue;
            };
            let run_base = || {
                measure_side(
                    &baseline_path,
                    "baseline",
                    work_count,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.baseline_env,
                    args.timeout,
                    args.check_output,
                    args.validator.as_deref(),
                )
            };
            let run_cand = || {
                measure_side(
                    cand_path,
                    "candidate",
                    work_count,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.candidate_env,
                    args.timeout,
                    args.check_output,
                    args.validator.as_deref(),
                )
            };
            let (base_m, mut cand_m) = match pair_order {
                PairOrder::AB => (run_base()?, run_cand()?),
                PairOrder::BA => {
                    let c = run_cand()?;
                    let b = run_base()?;
                    (b, c)
                }
            };

            let mut exclusion_reason = None;
            if !base_m.succeeded() {
                exclusion_reason = Some(format!(
                    "pair {pair_num}: {}",
                    base_m
                        .failure_detail
                        .as_deref()
                        .unwrap_or("baseline execution failed")
                ));
            } else if !cand_m.succeeded() {
                exclusion_reason = Some(format!(
                    "pair {pair_num}: {}",
                    cand_m
                        .failure_detail
                        .as_deref()
                        .unwrap_or("candidate execution failed")
                ));
            } else if args.check_output
                && let Some((inv_num, msg)) =
                    compare_batch_outputs(&format!("pair {pair_num}"), work_count, &base_m, &cand_m)
            {
                cand_m.check_ok = false;
                cand_m.failed_invocation = Some(inv_num);
                cand_m.failure_detail = Some(msg.clone());
                exclusion_reason = Some(msg);
            }

            let paired_wall_pct_change = if exclusion_reason.is_none() {
                paired_pct_change(base_m.wall_ns, cand_m.wall_ns).map_or_else(
                    || {
                        exclusion_reason =
                            Some(format!("pair {pair_num}: baseline wall time was 0 ns"));
                        None
                    },
                    Some,
                )
            } else {
                None
            };
            let usable = exclusion_reason.is_none();
            if let Some(bucket) = per_candidate_pairs.get_mut(cand_idx) {
                bucket.push(PairObservation {
                    pair_index: pair_num,
                    order: pair_order,
                    work_count,
                    baseline: base_m,
                    candidate: cand_m,
                    usable,
                    paired_wall_pct_change,
                    exclusion_reason,
                });
            }
        }
    }

    // Optional separate follow-up profiling phase (never enters timing samples;
    // preserves measured timings if a profiling invocation fails).
    let mut profile_explanations: Vec<Option<ProfileExplanation>> =
        vec![None; candidate_targets.len()];
    let mut per_candidate_phase_failures: Vec<Vec<PhaseFailure>> =
        vec![Vec::new(); candidate_targets.len()];
    let mut top_phase_failures: Vec<PhaseFailure> = Vec::new();
    if args.profile {
        let dir = args.profile_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("microscope-bench-profiles-{}", std::process::id()))
        });
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating profile directory {}", dir.display()))?;
        let base_prof_path = dir.join("baseline.usprof");
        let denom = args.work.unwrap_or(1);
        match record_followup_profile(
            &baseline_path,
            "baseline",
            &baseline_id.command,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.cpu.as_ref(),
            args.timeout,
            args.check_output,
            args.validator.as_deref(),
            &base_prof_path,
        )? {
            FollowupOutcome::Failed(failure) => {
                top_phase_failures.push(failure.clone());
                for (slot, fail_list) in profile_explanations
                    .iter_mut()
                    .zip(per_candidate_phase_failures.iter_mut())
                {
                    fail_list.push(failure.clone());
                    *slot = Some(ProfileExplanation::unavailable(denom, failure.clone()));
                }
            }
            FollowupOutcome::Ok {
                profile: base_prof,
                stdout_sha256: base_sha,
            } => {
                for (idx, (cand_path, cand_id)) in candidate_targets.iter().enumerate() {
                    let role = format!("candidate-{}", idx + 1);
                    let cand_prof_path = dir.join(format!("{role}.usprof"));
                    match record_followup_profile(
                        cand_path,
                        &role,
                        &cand_id.command,
                        &args.args,
                        args.cwd.as_deref(),
                        &args.env,
                        &args.candidate_env,
                        args.cpu.as_ref(),
                        args.timeout,
                        args.check_output,
                        args.validator.as_deref(),
                        &cand_prof_path,
                    )? {
                        FollowupOutcome::Failed(failure) => {
                            top_phase_failures.push(failure.clone());
                            if let Some(fail_list) = per_candidate_phase_failures.get_mut(idx) {
                                fail_list.push(failure.clone());
                            }
                            if let Some(slot) = profile_explanations.get_mut(idx) {
                                *slot = Some(ProfileExplanation::unavailable(denom, failure));
                            }
                        }
                        FollowupOutcome::Ok {
                            profile: cand_prof,
                            stdout_sha256: cand_sha,
                        } => {
                            if args.check_output && base_sha != cand_sha {
                                let failure = PhaseFailure {
                                    phase: "profile",
                                    build: role,
                                    command: cand_id.command.clone(),
                                    round: None,
                                    invocation: Some(1),
                                    exit_code: Some(0),
                                    signal: None,
                                    timed_out: false,
                                    detail: format!(
                                        "follow-up profile output SHA-256 mismatch (baseline={}, candidate={})",
                                        base_sha.as_deref().unwrap_or("none"),
                                        cand_sha.as_deref().unwrap_or("none"),
                                    ),
                                };
                                top_phase_failures.push(failure.clone());
                                if let Some(fail_list) = per_candidate_phase_failures.get_mut(idx) {
                                    fail_list.push(failure.clone());
                                }
                                if let Some(slot) = profile_explanations.get_mut(idx) {
                                    *slot = Some(ProfileExplanation::unavailable(denom, failure));
                                }
                            } else if let Some(slot) = profile_explanations.get_mut(idx) {
                                *slot = Some(explain_profile_diff(
                                    &base_prof,
                                    &cand_prof,
                                    &base_prof_path,
                                    &cand_prof_path,
                                    denom,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut candidates = Vec::with_capacity(candidate_targets.len());
    for ((idx, (_, cand_id)), ((pairs, prof_exp), phase_failures)) in
        candidate_targets.into_iter().enumerate().zip(
            per_candidate_pairs
                .into_iter()
                .zip(profile_explanations)
                .zip(per_candidate_phase_failures),
        )
    {
        let mut stats = evaluate_pairs(&pairs, args.threshold);
        if let Some(first) = phase_failures.first() {
            // Keep all measured timing pairs and stats intact, but never claim
            // an unqualified speedup when a follow-up phase failed.
            stats.verdict = Verdict::Invalid;
            stats.verdict_reason = format!(
                "phase {} failed on {} (exit {:?}, signal {:?}, timed_out={}): {}; measured timings retained for diagnosis",
                first.phase,
                first.build,
                first.exit_code,
                first.signal,
                first.timed_out,
                first.detail
            );
        }
        candidates.push(CandidateBenchReport {
            candidate_index: idx + 1,
            candidate: cand_id,
            stats,
            pairs,
            phase_failures,
            profile_explanation: prof_exp,
        });
    }

    Ok(finalize_report(
        args,
        baseline_id,
        effective_cpu,
        work_count,
        calibration,
        top_phase_failures,
        candidates,
    ))
}

/// Summarizes overall verdict and optional clear winner across all candidates.
///
/// A candidate is only declared the clear winner if it is `Faster`, no
/// candidate is `Invalid`, and its 95% confidence interval upper bound lies
/// strictly below the 95% confidence interval lower bound of EVERY other
/// contender (regardless of candidate ordering or median rank).
pub(crate) fn summarize_overall(
    candidates: &[CandidateBenchReport],
) -> (Verdict, Option<String>, Option<String>) {
    if candidates.len() == 1
        && let Some(only) = candidates.first()
    {
        return (only.stats.verdict, None, None);
    }
    if candidates
        .iter()
        .any(|c| c.stats.verdict == Verdict::Invalid)
    {
        return (
            Verdict::Invalid,
            None,
            Some("One or more candidates had invalid measurements or failed phases; no winner named.".to_owned()),
        );
    }
    let faster: Vec<&CandidateBenchReport> = candidates
        .iter()
        .filter(|c| c.stats.verdict == Verdict::Faster)
        .collect();
    if faster.is_empty() {
        let verdict = if candidates
            .iter()
            .any(|c| c.stats.verdict == Verdict::Slower)
        {
            Verdict::Slower
        } else if candidates
            .iter()
            .all(|c| c.stats.verdict == Verdict::PracticallyEquivalent)
        {
            Verdict::PracticallyEquivalent
        } else {
            Verdict::Inconclusive
        };
        return (
            verdict,
            None,
            Some(
                "No candidate proved faster than baseline; declining to name a winner.".to_owned(),
            ),
        );
    }

    for cand in &faster {
        let Some(best_ci) = cand.stats.paired_wall_pct_ci.as_ref() else {
            continue;
        };
        let beats_all = candidates
            .iter()
            .filter(|other| other.candidate_index != cand.candidate_index)
            .all(|other| {
                other
                    .stats
                    .paired_wall_pct_ci
                    .as_ref()
                    .is_some_and(|other_ci| best_ci.high_pct < other_ci.low_pct)
            });
        if beats_all {
            return (
                Verdict::Faster,
                Some(cand.candidate.command.clone()),
                Some(format!(
                    "{} has a non-overlapping 95% interval [{:+.2}%, {:+.2}%] strictly below every other contender.",
                    cand.candidate.command, best_ci.low_pct, best_ci.high_pct
                )),
            );
        }
    }

    let mut ranked = faster;
    ranked.sort_by(|a, b| {
        let ma = a.stats.paired_wall_pct_median.unwrap_or(f64::INFINITY);
        let mb = b.stats.paired_wall_pct_median.unwrap_or(f64::INFINITY);
        ma.total_cmp(&mb)
            .then_with(|| a.candidate_index.cmp(&b.candidate_index))
    });
    let overlap_note = if let Some(leader) = ranked.first()
        && let Some(leader_ci) = leader.stats.paired_wall_pct_ci.as_ref()
    {
        let overlaps: Vec<String> = candidates
            .iter()
            .filter(|other| other.candidate_index != leader.candidate_index)
            .filter_map(|other| match other.stats.paired_wall_pct_ci.as_ref() {
                Some(other_ci) if leader_ci.high_pct >= other_ci.low_pct => Some(format!(
                    "{} [{:+.2}%, {:+.2}%]",
                    other.candidate.command, other_ci.low_pct, other_ci.high_pct
                )),
                None => Some(format!("{} (no 95% interval)", other.candidate.command)),
                Some(_) => None,
            })
            .collect();
        format!(
            "Declining to name a single winner: leading candidate {} [{:+.2}%, {:+.2}%] overlaps with {}.",
            leader.candidate.command,
            leader_ci.low_pct,
            leader_ci.high_pct,
            overlaps.join(", ")
        )
    } else {
        "Multiple candidates beat baseline with overlapping uncertainty intervals; declining to name a single winner."
            .to_owned()
    };

    (Verdict::Faster, None, Some(overlap_note))
}
