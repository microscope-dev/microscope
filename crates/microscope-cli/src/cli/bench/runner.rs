//! Paired benchmark runner, multi-build calibration, per-invocation output
//! validation, bounded follow-up profiling, and multi-candidate ranking.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use microscope_engine::backend::{
    apply_bench_cpu_affinity, children_cpu_time_ns, host_cpu_model, host_kernel_release,
    open_bench_pmu, sha256_file_hex, sha256_hex,
};

use super::args::{BenchArgs, BenchEnvVar, OrderSpec, ResolvedTargetArg, ShellSpec};
pub use super::followup::summarize_overall;
use super::followup::{FollowupOutcome, record_followup_profile};
use super::hooks::{EffectiveBenchSettings, run_hook};
use super::progress::Progress;
use super::report::{
    BENCH_SCHEMA_VERSION, BenchEnvironmentMeta, BenchReport, BuildCalibration, CalibrationSummary,
    CandidateBenchReport, ExecutableIdentity, PhaseFailure, ProfileExplanation,
    explain_profile_diff,
};
use super::stats::{
    PairObservation, PairOrder, SideMeasurement, Verdict, balanced_pair_order, evaluate_pairs,
    paired_pct_change, summarize_metric,
};
use super::store;
use crate::present::terminal::ColorChoice;

pub const MAX_CALIBRATION_WORK_COUNT: u64 = 1024;
pub const MAX_DIAGNOSTIC_STDERR_BYTES: usize = 512;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn next_temp_seq() -> u64 {
    TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub enum TargetExec {
    Direct(PathBuf),
    Shell(String),
}

impl TargetExec {
    pub fn build_base_command(&self, shell: &ShellSpec, shared_args: &[String]) -> Command {
        match (self, shell) {
            (Self::Direct(program), ShellSpec::None) => {
                let mut cmd = Command::new(program);
                cmd.args(shared_args);
                cmd
            }
            (Self::Direct(program), ShellSpec::Default) => {
                let mut cmd = Command::new("sh");
                cmd.arg("-c")
                    .arg(program.as_os_str())
                    .arg("microscope-bench")
                    .args(shared_args);
                cmd
            }
            (Self::Direct(program), ShellSpec::Custom(parts)) => {
                let (bin, flags) = parts
                    .split_first()
                    .map_or(("sh", &[][..]), |(b, f)| (b.as_str(), f));
                let mut cmd = Command::new(bin);
                cmd.args(flags)
                    .arg("-c")
                    .arg(program.as_os_str())
                    .arg("microscope-bench")
                    .args(shared_args);
                cmd
            }
            (Self::Shell(script), ShellSpec::None | ShellSpec::Default) => {
                let mut cmd = Command::new("sh");
                cmd.arg("-c")
                    .arg(script)
                    .arg("microscope-bench")
                    .args(shared_args);
                cmd
            }
            (Self::Shell(script), ShellSpec::Custom(parts)) => {
                let (bin, flags) = parts
                    .split_first()
                    .map_or(("sh", &[][..]), |(b, f)| (b.as_str(), f));
                let mut cmd = Command::new(bin);
                cmd.args(flags)
                    .arg("-c")
                    .arg(script)
                    .arg("microscope-bench")
                    .args(shared_args);
                cmd
            }
        }
    }

    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Direct(path) => path.display().to_string(),
            Self::Shell(script) => script.clone(),
        }
    }
}

fn resolve_target(
    spec: &ResolvedTargetArg,
    shell: &ShellSpec,
) -> Result<(TargetExec, ExecutableIdentity)> {
    if shell.is_enabled() {
        return Ok((
            TargetExec::Shell(spec.command.clone()),
            ExecutableIdentity {
                command: spec.command.clone(),
                display_name: spec.display_name.clone(),
                resolved_path: None,
                sha256: None,
            },
        ));
    }
    let program = &spec.command;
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
        TargetExec::Direct(canonical.clone()),
        ExecutableIdentity {
            command: program.clone(),
            display_name: spec.display_name.clone(),
            resolved_path: Some(canonical.to_string_lossy().into_owned()),
            sha256,
        },
    ))
}

fn build_command(
    target: &TargetExec,
    shell: &ShellSpec,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    input_file: Option<&Path>,
) -> Result<Command> {
    let mut cmd = target.build_base_command(shell, shared_args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for var in shared_env.iter().chain(role_env) {
        cmd.env(&var.key, &var.value);
    }
    if let Some(path) = input_file {
        let file = std::fs::File::open(path)
            .with_context(|| format!("opening stdin input file {}", path.display()))?;
        cmd.stdin(Stdio::from(file));
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    Ok(cmd)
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

#[expect(clippy::too_many_arguments, reason = "explicit invocation inputs")]
fn run_single_invocation(
    target: &TargetExec,
    shell: &ShellSpec,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    input_file: Option<&Path>,
    timeout: Option<Duration>,
    want_pmu: bool,
) -> Result<InvocationResult> {
    let mut cmd = build_command(
        target,
        shell,
        shared_args,
        cwd,
        shared_env,
        role_env,
        input_file,
    )?;
    let cpu_before = children_cpu_time_ns();
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", target.display_label()))?;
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
pub fn framed_batch_sha256(invocations: &[(usize, String)]) -> Option<String> {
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
pub fn compare_batch_outputs(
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

pub fn run_validator(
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
    reason = "explicit measurement inputs with per-invocation prepare hook, validation, and batch hashing"
)]
pub fn measure_side(
    target: &TargetExec,
    shell: &ShellSpec,
    role: &str,
    work_count: u64,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    input_file: Option<&Path>,
    prepare: Option<&str>,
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
    let target_label = target.display_label();

    for iter in 0..work_count {
        let inv_num = iter + 1;
        if let Some(prep_cmd) = prepare
            && let Some(failure) = run_hook(
                "prepare",
                role,
                prep_cmd,
                None,
                Some(inv_num),
                cwd,
                shared_env,
                role_env,
                timeout,
            )?
        {
            last_exit_code = failure.exit_code;
            last_signal = failure.signal;
            timed_out |= failure.timed_out;
            failed_invocation = Some(inv_num);
            failure_detail = Some(format!(
                "{role} ({target_label}) invocation {inv_num} of {work_count}: {}",
                failure.detail
            ));
            check_ok = false;
            break;
        }
        let inv = run_single_invocation(
            target,
            shell,
            shared_args,
            cwd,
            shared_env,
            role_env,
            input_file,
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
                    "{role} ({target_label}) invocation {inv_num} of {work_count}: timed out"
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
                    "{role} ({target_label}) invocation {inv_num} of {work_count}: failed (exit {:?}, signal {:?}){}",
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
                    "{role} ({target_label}) invocation {inv_num} of {work_count}: {reason}"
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
        phase: phase.to_owned(),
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
pub fn calibrate_all_builds<F>(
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
                        phase: "calibration".to_owned(),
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

#[expect(
    clippy::too_many_arguments,
    reason = "assembles final structured report"
)]
fn finalize_report(
    args: &BenchArgs,
    settings: &EffectiveBenchSettings,
    baseline_id: ExecutableIdentity,
    effective_cpu: Option<String>,
    run_dir: Option<&Path>,
    write_json: bool,
    work_count: u64,
    calibration: Option<CalibrationSummary>,
    mut top_phase_failures: Vec<PhaseFailure>,
    candidates: Vec<CandidateBenchReport>,
) -> Result<BenchReport> {
    if let Some(cleanup_cmd) = &args.cleanup
        && let Some(failure) = run_hook(
            "cleanup",
            "bench",
            cleanup_cmd,
            None,
            None,
            args.cwd.as_deref(),
            &args.env,
            &[],
            settings.timeout,
        )?
    {
        top_phase_failures.push(failure);
    }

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
        if (args.validator.is_some() || settings.check_output) && any_verification_failed {
            "verification_failed"
        } else if args.validator.is_some() && settings.check_output {
            "verified_by_stdout_sha256_and_validator"
        } else if args.validator.is_some() {
            "verified_by_validator"
        } else if settings.check_output {
            "verified_by_stdout_sha256"
        } else if args.work.is_some() {
            "declared_work_count"
        } else {
            "unverified"
        };

    let report_path = if write_json {
        run_dir.map(|d| d.join("bench.json").to_string_lossy().into_owned())
    } else {
        None
    };
    let report = BenchReport {
        schema_version: BENCH_SCHEMA_VERSION,
        reader_version: microscope_engine::VERSION.to_owned(),
        reader_build_id: microscope_engine::BUILD_ID.to_owned(),
        baseline: baseline_id,
        environment: BenchEnvironmentMeta {
            cwd: cwd_str,
            shell: settings.shell.describe(),
            input_file: args
                .input
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            run_dir: run_dir.map(|p| p.to_string_lossy().into_owned()),
            report_path,
            requested_cpu: settings.cpu.as_ref().map(ToString::to_string),
            effective_cpu,
            cpu_model: host_cpu_model(),
            os: std::env::consts::OS.to_owned(),
            kernel_release: Some(host_kernel_release()),
            process_startup_included: true,
            startup_note: "Each timed invocation includes process startup and teardown; repeating a process measures end-to-end process cost, not a single in-process function call.".to_owned(),
            workload_equivalence: workload_equivalence.to_owned(),
            workload_label: args.workload_label.clone(),
            shared_args: args.args.clone(),
            shared_args_sha256: sha256_hex(shared_args_joined.as_bytes()),
            declared_work_per_invocation: args.work,
            work_count_per_pair_side: work_count,
            warmup_per_build: settings.warmup,
            calibration,
        },
        phase_failures: top_phase_failures,
        candidates,
        overall_verdict,
        winner,
        winner_note,
    };
    if write_json && let Some(dir) = run_dir {
        let _ = store::write_run_json(dir, &report)?;
    }
    Ok(report)
}

fn invalidated_candidates_for_early_failure(
    candidate_targets: Vec<(TargetExec, ExecutableIdentity)>,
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
            stats.verdict_reason.clone_from(&summary_reason);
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

/// Executes the full paired benchmark workflow using the default local bench store.
#[cfg(test)]
pub fn execute_bench(args: &BenchArgs) -> Result<BenchReport> {
    execute_bench_with_color(args, None)
}

/// Executes the full paired benchmark workflow with explicit terminal color choice.
pub fn execute_bench_with_color(
    args: &BenchArgs,
    color: Option<ColorChoice>,
) -> Result<BenchReport> {
    let run_dir = store::bench_runs_root()
        .as_deref()
        .map(store::create_run_dir_in)
        .transpose()?;
    execute_bench_in_dir(args, run_dir.as_deref(), true, None, color)
}

/// Executes the full paired benchmark workflow, optionally persisting `bench.json`
/// and follow-up `.usprof` files into a new run directory under `state_root`.
#[cfg(test)]
pub fn execute_bench_in_store(args: &BenchArgs, state_root: Option<&Path>) -> Result<BenchReport> {
    let run_dir = state_root.map(store::create_run_dir_in).transpose()?;
    execute_bench_in_dir(args, run_dir.as_deref(), true, None, None)
}

/// Executes the full paired benchmark workflow inside an explicit optional `run_dir`.
#[expect(
    clippy::too_many_lines,
    reason = "coordinates config, hooks, affinity, calibration, warmups, balanced pairs, and follow-up profiling"
)]
pub(super) fn execute_bench_in_dir(
    args: &BenchArgs,
    run_dir: Option<&Path>,
    write_json: bool,
    shared_progress: Option<&Progress>,
    color: Option<ColorChoice>,
) -> Result<BenchReport> {
    let settings = EffectiveBenchSettings::resolve(args)?;
    let (baseline_arg, candidate_args) = args.resolve_targets().map_err(anyhow::Error::msg)?;
    let (baseline_exec, baseline_id) = resolve_target(&baseline_arg, &settings.shell)?;
    let mut candidate_targets = Vec::with_capacity(candidate_args.len());
    for spec in &candidate_args {
        candidate_targets.push(resolve_target(spec, &settings.shell)?);
    }

    if let Some(input_path) = &args.input {
        let _ = std::fs::File::open(input_path)
            .with_context(|| format!("opening --input file {}", input_path.display()))?;
    }

    // Validate and pin CPU affinity BEFORE measuring; never silently claim a failed pin.
    let (effective_cpu, _affinity_guard) =
        apply_bench_cpu_affinity(settings.cpu.as_ref()).map_err(anyhow::Error::msg)?;

    let order = match (&args.order, &args.replay_order) {
        (Some(OrderSpec::Inline(list)), _) => list.clone(),
        (Some(OrderSpec::File(path)), _) | (None, Some(path)) => store::load_replay_order(path)?,
        (None, None) => balanced_pair_order(settings.repeat, args.seed),
    };

    let title = Progress::short_title(
        baseline_id.display(),
        candidate_targets.iter().map(|(_, cid)| cid.display()),
    );
    let mut owned_progress = match shared_progress {
        Some(_) => None,
        None => Some(Progress::detect(args.json, color, title)),
    };

    // Optional one-shot --setup hook before calibration and warmups.
    if let Some(setup_cmd) = &args.setup
        && let Some(failure) = run_hook(
            "setup",
            "bench",
            setup_cmd,
            None,
            None,
            args.cwd.as_deref(),
            &args.env,
            &[],
            settings.timeout,
        )?
    {
        if let Some(p) = &mut owned_progress {
            p.finish();
        }
        let failures = vec![failure];
        let candidates = invalidated_candidates_for_early_failure(
            candidate_targets,
            &failures,
            settings.threshold,
        );
        return finalize_report(
            args,
            &settings,
            baseline_id,
            effective_cpu,
            run_dir,
            write_json,
            1,
            None,
            failures,
            candidates,
        );
    }

    // Calibrate across ALL participating builds outside measured pairs.
    let (work_count, calibration) = if let Some(min_dur) = settings.min_duration {
        let target_ns = u64::try_from(min_dur.as_nanos()).unwrap_or(u64::MAX);
        let mut builds: Vec<(String, String)> = Vec::with_capacity(1 + candidate_targets.len());
        builds.push(("baseline".to_owned(), baseline_id.display().to_owned()));
        for (idx, (_, cid)) in candidate_targets.iter().enumerate() {
            builds.push((format!("candidate-{}", idx + 1), cid.display().to_owned()));
        }
        let build_count = builds.len();
        match calibrate_all_builds(
            target_ns,
            MAX_CALIBRATION_WORK_COUNT,
            &builds,
            settings.check_output,
            |work| {
                if let Some(p) = shared_progress.or(owned_progress.as_ref()) {
                    p.calibrating(build_count, work, target_ns);
                }
                let mut res = Vec::with_capacity(1 + candidate_targets.len());
                res.push(measure_side(
                    &baseline_exec,
                    &settings.shell,
                    "baseline-calibration",
                    work,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.baseline_env,
                    args.input.as_deref(),
                    args.prepare.as_deref(),
                    settings.timeout,
                    settings.check_output,
                    args.validator.as_deref(),
                )?);
                for (idx, (cand_exec, _)) in candidate_targets.iter().enumerate() {
                    let role = format!("candidate-{}-calibration", idx + 1);
                    res.push(measure_side(
                        cand_exec,
                        &settings.shell,
                        &role,
                        work,
                        &args.args,
                        args.cwd.as_deref(),
                        &args.env,
                        &args.candidate_env,
                        args.input.as_deref(),
                        args.prepare.as_deref(),
                        settings.timeout,
                        settings.check_output,
                        args.validator.as_deref(),
                    )?);
                }
                Ok(res)
            },
        )? {
            Ok((work, summary)) => (work, Some(summary)),
            Err(failures) => {
                if let Some(p) = &mut owned_progress {
                    p.finish();
                }
                let candidates = invalidated_candidates_for_early_failure(
                    candidate_targets,
                    &failures,
                    settings.threshold,
                );
                return finalize_report(
                    args,
                    &settings,
                    baseline_id,
                    effective_cpu,
                    run_dir,
                    write_json,
                    1,
                    None,
                    failures,
                    candidates,
                );
            }
        }
    } else {
        (1, None)
    };

    // Validated warmups (outside timed comparison).
    let mut warmup_failures = Vec::new();
    for round in 1..=settings.warmup {
        if let Some(p) = shared_progress.or(owned_progress.as_ref()) {
            p.warmup(round, settings.warmup);
        }
        let base_m = measure_side(
            &baseline_exec,
            &settings.shell,
            "baseline-warmup",
            work_count,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.input.as_deref(),
            args.prepare.as_deref(),
            settings.timeout,
            settings.check_output,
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
        for (idx, (cand_exec, cand_id)) in candidate_targets.iter().enumerate() {
            let role = format!("candidate-{}", idx + 1);
            let cand_m = measure_side(
                cand_exec,
                &settings.shell,
                &format!("{role}-warmup"),
                work_count,
                &args.args,
                args.cwd.as_deref(),
                &args.env,
                &args.candidate_env,
                args.input.as_deref(),
                args.prepare.as_deref(),
                settings.timeout,
                settings.check_output,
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
            } else if settings.check_output
                && base_m.succeeded()
                && let Some((inv_num, detail)) = compare_batch_outputs(
                    &format!("warmup round {round}"),
                    work_count,
                    &base_m,
                    &cand_m,
                )
            {
                warmup_failures.push(PhaseFailure {
                    phase: "warmup".to_owned(),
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
        if let Some(p) = &mut owned_progress {
            p.finish();
        }
        let candidates = invalidated_candidates_for_early_failure(
            candidate_targets,
            &warmup_failures,
            settings.threshold,
        );
        return finalize_report(
            args,
            &settings,
            baseline_id,
            effective_cpu,
            run_dir,
            write_json,
            work_count,
            calibration,
            warmup_failures,
            candidates,
        );
    }

    let mut per_candidate_pairs: Vec<Vec<PairObservation>> =
        vec![Vec::with_capacity(order.len()); candidate_targets.len()];
    let total_pairs_all = order.len() * candidate_targets.len();
    let mut completed_pairs = 0usize;

    // Balanced interleaved execution across pairs (and rotated candidate order when >1 candidate).
    for (pair_idx, &pair_order) in order.iter().enumerate() {
        let pair_num = u32::try_from(pair_idx + 1).unwrap_or(u32::MAX);
        let num_cands = candidate_targets.len();
        for offset in 0..num_cands {
            let cand_idx = (pair_idx + offset) % num_cands;
            let Some((cand_exec, _)) = candidate_targets.get(cand_idx) else {
                continue;
            };
            let run_base = || {
                measure_side(
                    &baseline_exec,
                    &settings.shell,
                    "baseline",
                    work_count,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.baseline_env,
                    args.input.as_deref(),
                    args.prepare.as_deref(),
                    settings.timeout,
                    settings.check_output,
                    args.validator.as_deref(),
                )
            };
            let run_cand = || {
                measure_side(
                    cand_exec,
                    &settings.shell,
                    "candidate",
                    work_count,
                    &args.args,
                    args.cwd.as_deref(),
                    &args.env,
                    &args.candidate_env,
                    args.input.as_deref(),
                    args.prepare.as_deref(),
                    settings.timeout,
                    settings.check_output,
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
            } else if settings.check_output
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
                completed_pairs += 1;
                let running_pcts: Vec<f64> = bucket
                    .iter()
                    .filter(|p| p.usable)
                    .filter_map(|p| p.paired_wall_pct_change)
                    .collect();
                let running_med = summarize_metric(&running_pcts, "percent").map(|m| m.median);
                if let Some(p) = shared_progress.or(owned_progress.as_ref()) {
                    p.pair(completed_pairs, total_pairs_all, pair_order, running_med);
                }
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
    if args.profile_enabled() {
        let dir = args
            .explicit_profile_dir()
            .or_else(|| run_dir.map(Path::to_path_buf))
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join(format!("microscope-bench-profiles-{}", std::process::id()))
            });
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating profile directory {}", dir.display()))?;
        let base_prof_path = dir.join("baseline.usprof");
        let denom = args.work.unwrap_or(1);
        if let Some(p) = shared_progress.or(owned_progress.as_ref()) {
            p.profiling(baseline_id.display());
        }
        match record_followup_profile(
            &baseline_exec,
            &settings.shell,
            "baseline",
            &baseline_id.command,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.input.as_deref(),
            args.prepare.as_deref(),
            settings.cpu.as_ref(),
            settings.timeout,
            settings.check_output,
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
                for (idx, (cand_exec, cand_id)) in candidate_targets.iter().enumerate() {
                    let role = format!("candidate-{}", idx + 1);
                    let cand_prof_path = dir.join(format!("{role}.usprof"));
                    if let Some(p) = shared_progress.or(owned_progress.as_ref()) {
                        p.profiling(cand_id.display());
                    }
                    match record_followup_profile(
                        cand_exec,
                        &settings.shell,
                        &role,
                        &cand_id.command,
                        &args.args,
                        args.cwd.as_deref(),
                        &args.env,
                        &args.candidate_env,
                        args.input.as_deref(),
                        args.prepare.as_deref(),
                        settings.cpu.as_ref(),
                        settings.timeout,
                        settings.check_output,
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
                            if settings.check_output && base_sha != cand_sha {
                                let failure = PhaseFailure {
                                    phase: "profile".to_owned(),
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
        let mut stats = evaluate_pairs(&pairs, settings.threshold);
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

    if let Some(p) = &mut owned_progress {
        p.finish();
    }
    finalize_report(
        args,
        &settings,
        baseline_id,
        effective_cpu,
        run_dir,
        write_json,
        work_count,
        calibration,
        top_phase_failures,
        candidates,
    )
}
