//! Paired benchmark runner, calibration, per-invocation output validation,
//! optional follow-up profiling, and multi-candidate ranking for `microscope bench`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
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
    BENCH_SCHEMA_VERSION, BenchEnvironmentMeta, BenchReport, CandidateBenchReport,
    ExecutableIdentity, ProfileExplanation, explain_profile_diff,
};
use super::stats::{
    PairObservation, PairOrder, SideMeasurement, Verdict, balanced_pair_order, evaluate_pairs,
    paired_pct_change, parse_order_list,
};

const MAX_CALIBRATION_WORK_COUNT: u64 = 1024;
const MAX_DIAGNOSTIC_STDERR_BYTES: usize = 512;

static VALIDATOR_SEQ: AtomicU64 = AtomicU64::new(0);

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
    pair_num: u32,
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
                    "pair {pair_num} invocation {inv_num} of {work_count}: output SHA-256 mismatch (baseline={base_h}, candidate={cand_h})"
                ),
            ));
        }
    }
    if base_m.invocation_output_sha256.len() != cand_m.invocation_output_sha256.len() {
        let inv_num = u64::try_from(min_len + 1).unwrap_or(u64::MAX);
        return Some((
            inv_num,
            format!(
                "pair {pair_num} invocation {inv_num} of {work_count}: mismatched batch invocation count (baseline={}, candidate={})",
                base_m.invocation_output_sha256.len(),
                cand_m.invocation_output_sha256.len(),
            ),
        ));
    }
    if base_m.output_sha256 != cand_m.output_sha256 {
        return Some((
            1,
            format!(
                "pair {pair_num} invocation 1 of {work_count}: batch output SHA-256 mismatch (baseline={}, candidate={})",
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
    let seq = VALIDATOR_SEQ.fetch_add(1, Ordering::Relaxed);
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

fn calibrate_work_count(baseline: &Path, args: &BenchArgs, min_duration: Duration) -> Result<u64> {
    let target_ns = u64::try_from(min_duration.as_nanos()).unwrap_or(u64::MAX);
    let mut work = 1_u64;
    loop {
        let m = measure_side(
            baseline,
            "baseline-calibration",
            work,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.timeout,
            false,
            None,
        )?;
        if !m.succeeded() {
            bail!(
                "calibration failed on baseline: {}",
                m.failure_detail
                    .unwrap_or_else(|| format!("exit {:?}", m.exit_code))
            );
        }
        if m.wall_ns >= target_ns || work >= MAX_CALIBRATION_WORK_COUNT {
            return Ok(work);
        }
        let next = if m.wall_ns == 0 {
            work.saturating_mul(2)
        } else {
            let needed = (u128::from(work) * u128::from(target_ns)).div_ceil(u128::from(m.wall_ns));
            u64::try_from(needed)
                .unwrap_or(MAX_CALIBRATION_WORK_COUNT)
                .max(work.saturating_add(1))
        };
        work = next.min(MAX_CALIBRATION_WORK_COUNT);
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

fn record_followup_profile(
    program: &Path,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    cpus: Option<&microscope_engine::profiler::CpuList>,
    out_path: &Path,
) -> Result<Profile> {
    let mut cmd = Command::new(program);
    cmd.args(shared_args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for var in shared_env.iter().chain(role_env) {
        cmd.env(&var.key, &var.value);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());

    let mut opts = RecordOptions::preset(Preset::Development);
    opts.kernel_stacks = KernelStacks::IfAble;
    opts.hw_counters = HwCounters::Basic;
    opts.cpus = cpus.cloned();
    opts.off_cpu = false;

    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {},
        stop: &stop,
        save: None,
    };
    let recording = record_watched(cmd, &opts, &mut watch)
        .with_context(|| format!("profiling {}", program.display()))?;
    recording
        .profile
        .write(out_path)
        .with_context(|| format!("writing follow-up profile {}", out_path.display()))?;
    Ok(recording.profile)
}

/// Executes the full paired benchmark workflow and returns the structured report.
#[expect(
    clippy::too_many_lines,
    reason = "coordinates affinity validation, calibration, balanced paired runs, and optional follow-up profiling"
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

    let order = if let Some(spec) = &args.order {
        parse_order_list(spec).map_err(anyhow::Error::msg)?
    } else if let Some(path) = &args.replay_order {
        load_replay_order(path)?
    } else {
        balanced_pair_order(args.repeat, args.seed)
    };

    let work_count = match args.min_duration {
        Some(min_dur) => calibrate_work_count(&baseline_path, args, min_dur)?,
        None => 1,
    };

    // Warmups (outside timed comparison).
    for _ in 0..args.warmup {
        let _ = measure_side(
            &baseline_path,
            "baseline-warmup",
            work_count,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.timeout,
            false,
            None,
        )?;
        for (cand_path, _) in &candidate_targets {
            let _ = measure_side(
                cand_path,
                "candidate-warmup",
                work_count,
                &args.args,
                args.cwd.as_deref(),
                &args.env,
                &args.candidate_env,
                args.timeout,
                false,
                None,
            )?;
        }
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
                    compare_batch_outputs(pair_num, work_count, &base_m, &cand_m)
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

    // Optional separate follow-up profiling phase (never enters timing samples).
    let mut profile_explanations: Vec<Option<ProfileExplanation>> =
        vec![None; candidate_targets.len()];
    if args.profile {
        let dir = args.profile_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("microscope-bench-profiles-{}", std::process::id()))
        });
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating profile directory {}", dir.display()))?;
        let base_prof_path = dir.join("baseline.usprof");
        let base_prof = record_followup_profile(
            &baseline_path,
            &args.args,
            args.cwd.as_deref(),
            &args.env,
            &args.baseline_env,
            args.cpu.as_ref(),
            &base_prof_path,
        )?;
        let denom = args.work.unwrap_or(1);
        for (idx, (cand_path, _)) in candidate_targets.iter().enumerate() {
            let cand_prof_path = dir.join(format!("candidate-{}.usprof", idx + 1));
            let cand_prof = record_followup_profile(
                cand_path,
                &args.args,
                args.cwd.as_deref(),
                &args.env,
                &args.candidate_env,
                args.cpu.as_ref(),
                &cand_prof_path,
            )?;
            if let Some(slot) = profile_explanations.get_mut(idx) {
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

    let mut candidates = Vec::with_capacity(candidate_targets.len());
    for ((idx, (_, cand_id)), (pairs, prof_exp)) in candidate_targets
        .into_iter()
        .enumerate()
        .zip(per_candidate_pairs.into_iter().zip(profile_explanations))
    {
        let stats = evaluate_pairs(&pairs, args.threshold);
        candidates.push(CandidateBenchReport {
            candidate_index: idx + 1,
            candidate: cand_id,
            stats,
            pairs,
            profile_explanation: prof_exp,
        });
    }

    let (overall_verdict, winner, winner_note) = summarize_overall(&candidates);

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
        || candidates.iter().any(|c| c.pairs.iter().any(|p| !p.usable));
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

    Ok(BenchReport {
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
        },
        candidates,
        overall_verdict,
        winner,
        winner_note,
    })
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
            Some("One or more candidates had invalid pairs; no winner named.".to_owned()),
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

    // Check whether any `Faster` candidate has a 95% CI strictly below EVERY
    // other contender's 95% CI (order-invariant: if such a candidate exists it
    // is mathematically unique).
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

    // Decline to name a winner and explain which contenders overlap the proposed leader.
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
