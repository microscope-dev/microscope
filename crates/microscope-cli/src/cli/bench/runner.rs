//! Paired benchmark runner, calibration, validation, optional follow-up
//! profiling explanation, and text/JSON rendering for `microscope bench`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use microscope_engine::backend::{
    apply_bench_cpu_affinity, children_cpu_time_ns, host_cpu_model, host_kernel_release,
    open_bench_pmu, sha256_file_hex, sha256_hex,
};
use microscope_engine::profiler::{
    Granularity, HwCounters, KernelStacks, Look, Preset, Profile, Query, RecordOptions, Side,
    Source, Watch, diff_costs, record_watched, symbol_norm,
};
use serde::Serialize;

use super::args::{BenchArgs, BenchEnvVar};
use super::stats::{
    PairObservation, PairOrder, PairedComparisonStats, SideMeasurement, Verdict,
    balanced_pair_order, evaluate_pairs, paired_pct_change, parse_order_list,
};

pub const BENCH_SCHEMA_VERSION: u32 = 1;
const MAX_CALIBRATION_WORK_COUNT: u64 = 1024;
const MAX_DIAGNOSTIC_STDERR_BYTES: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct ExecutableIdentity {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchEnvironmentMeta {
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_cpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_cpu: Option<String>,
    pub cpu_model: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_release: Option<String>,
    pub process_startup_included: bool,
    pub startup_note: &'static str,
    pub workload_equivalence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_label: Option<String>,
    pub shared_args: Vec<String>,
    pub shared_args_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_work_per_invocation: Option<u64>,
    pub work_count_per_pair_side: u64,
    pub warmup_per_build: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileDeltaRow {
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    pub status: &'static str,
    pub before_own_ns: u64,
    pub after_own_ns: u64,
    pub delta_own_ns: i128,
    pub share_before_pct: f64,
    pub share_after_pct: f64,
    pub sampled_estimate: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileExplanation {
    pub baseline_profile: String,
    pub candidate_profile: String,
    pub unit: String,
    pub work_denominator: u64,
    pub total_before_ns: u64,
    pub total_after_ns: u64,
    pub total_delta_ns: i128,
    pub unmatched_symbols: usize,
    pub note: &'static str,
    pub top_changes: Vec<ProfileDeltaRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateBenchReport {
    pub candidate_index: usize,
    pub candidate: ExecutableIdentity,
    pub stats: PairedComparisonStats,
    pub pairs: Vec<PairObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_explanation: Option<ProfileExplanation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub reader_version: String,
    pub reader_build_id: String,
    pub baseline: ExecutableIdentity,
    pub environment: BenchEnvironmentMeta,
    pub candidates: Vec<CandidateBenchReport>,
    pub overall_verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner_note: Option<String>,
}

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

fn run_validator(
    validator_cmd: &str,
    role: &str,
    exit_code: Option<i32>,
    stdout: &[u8],
) -> Result<(), String> {
    let tmp = std::env::temp_dir().join(format!(
        "microscope-bench-val-{}-{role}.out",
        std::process::id()
    ));
    std::fs::write(&tmp, stdout).map_err(|err| format!("writing validator output file: {err}"))?;
    let output = Command::new("sh")
        .arg("-c")
        .arg(validator_cmd)
        .env("MICROSCOPE_BENCH_OUTPUT_FILE", &tmp)
        .env("MICROSCOPE_BENCH_ROLE", role)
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

#[expect(clippy::too_many_arguments, reason = "explicit measurement inputs")]
fn measure_side(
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
    let mut last_stdout = Vec::new();
    let mut failure_detail: Option<String> = None;
    let mut check_ok = true;

    for iter in 0..work_count {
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

        if inv.timed_out {
            failure_detail = Some(format!(
                "{role} ({}) timed out on work iteration {}",
                program.display(),
                iter + 1
            ));
            check_ok = false;
            break;
        }
        if inv.signal.is_some() || inv.exit_code != Some(0) {
            let stderr_snippet: String = String::from_utf8_lossy(&inv.stderr)
                .chars()
                .take(MAX_DIAGNOSTIC_STDERR_BYTES)
                .collect();
            failure_detail = Some(format!(
                "{role} ({}) failed (exit {:?}, signal {:?}){}",
                program.display(),
                inv.exit_code,
                inv.signal,
                if stderr_snippet.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", stderr_snippet.trim())
                }
            ));
            check_ok = false;
            break;
        }
        if let Some(cmd) = validator
            && let Err(reason) = run_validator(cmd, role, inv.exit_code, &inv.stdout)
        {
            failure_detail = Some(format!("{role}: {reason}"));
            check_ok = false;
            break;
        }
        if iter + 1 == work_count {
            last_stdout = inv.stdout;
        }
    }

    let output_sha256 =
        (check_output && failure_detail.is_none()).then(|| sha256_hex(&last_stdout));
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

#[expect(
    clippy::cast_precision_loss,
    reason = "share percentages need f64 precision"
)]
fn explain_profile_diff(
    base: &Profile,
    cand: &Profile,
    base_path: &Path,
    cand_path: &Path,
    work_denominator: u64,
) -> ProfileExplanation {
    let denom = work_denominator.max(1);
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_keys = base.keys(Granularity::Function);
    let cand_keys = cand.keys(Granularity::Function);
    let mut base_costs = base_keys.functions(&query);
    let mut cand_costs = cand_keys.functions(&query);

    let div = |v: u64| {
        if denom <= 1 {
            v
        } else {
            u64::try_from((u128::from(v) + u128::from(denom) / 2) / u128::from(denom))
                .unwrap_or(u64::MAX)
        }
    };
    base_costs.weight = div(base_costs.weight);
    for row in &mut base_costs.rows {
        row.own = div(row.own);
        row.total = div(row.total);
    }
    cand_costs.weight = div(cand_costs.weight);
    for row in &mut cand_costs.rows {
        row.own = div(row.own);
        row.total = div(row.total);
    }

    let mut paired = symbol_norm::pair_normalized_diffs(
        diff_costs((&cand_keys, &cand_costs), (&base_keys, &base_costs)),
        &cand_keys,
        &base_keys,
        true,
    );
    paired.retain(|row| row.cost.own > 0 || row.cost.base_own > 0);
    paired.sort_by_key(|row| {
        (
            std::cmp::Reverse(row.cost.own.abs_diff(row.cost.base_own)),
            std::cmp::Reverse(row.cost.own),
        )
    });

    let mut unmatched_symbols = 0usize;
    let base_total = base_costs.weight.max(1) as f64;
    let cand_total = cand_costs.weight.max(1) as f64;
    let mut top_changes = Vec::new();
    for entry in paired {
        let row = entry.cost;
        let status = if row.base_own == 0 && row.base_total == 0 {
            unmatched_symbols += 1;
            "new"
        } else if row.side == Side::Base || (row.own == 0 && row.total == 0) {
            unmatched_symbols += 1;
            "gone"
        } else {
            "changed"
        };
        if top_changes.len() < 15 {
            let owner = match row.side {
                Side::Current => &cand_keys,
                Side::Base => &base_keys,
            };
            let (function, base_name) = match &entry.matched {
                symbol_norm::PairedMatch::Exact => (owner.exact_name(row.key), None),
                symbol_norm::PairedMatch::Renamed { base_key } => {
                    (owner.exact_name(row.key), Some(base_keys.name(*base_key)))
                }
                symbol_norm::PairedMatch::Grouped {
                    normalized_name,
                    before_count,
                    after_count,
                } => (
                    symbol_norm::grouped_display_name(normalized_name, *before_count, *after_count),
                    None,
                ),
            };
            top_changes.push(ProfileDeltaRow {
                function,
                base_name,
                status,
                before_own_ns: row.base_own,
                after_own_ns: row.own,
                delta_own_ns: i128::from(row.own) - i128::from(row.base_own),
                share_before_pct: row.base_own as f64 * 100.0 / base_total,
                share_after_pct: row.own as f64 * 100.0 / cand_total,
                sampled_estimate: true,
            });
        }
    }

    ProfileExplanation {
        baseline_profile: base_path.to_string_lossy().into_owned(),
        candidate_profile: cand_path.to_string_lossy().into_owned(),
        unit: "nanoseconds".to_owned(),
        work_denominator: denom,
        total_before_ns: base_costs.weight,
        total_after_ns: cand_costs.weight,
        total_delta_ns: i128::from(cand_costs.weight) - i128::from(base_costs.weight),
        unmatched_symbols,
        note: "Follow-up profiles were recorded in a separate phase after timing; function costs are sampled estimates ranked by absolute own-cost change.",
        top_changes,
    }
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
            } else if args.check_output && base_m.output_sha256 != cand_m.output_sha256 {
                cand_m.check_ok = false;
                let msg = format!(
                    "pair {pair_num}: output SHA-256 mismatch (baseline={}, candidate={})",
                    base_m.output_sha256.as_deref().unwrap_or("none"),
                    cand_m.output_sha256.as_deref().unwrap_or("none"),
                );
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
    let workload_equivalence = if args.validator.is_some() {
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

fn summarize_overall(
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
    if faster.len() == 1
        && let Some(win) = faster.first()
    {
        return (
            Verdict::Faster,
            Some(win.candidate.command.clone()),
            Some(format!(
                "{} is the only candidate proven faster than baseline.",
                win.candidate.command
            )),
        );
    }
    // Multiple faster candidates: only name a winner if the best CI is strictly
    // below every other candidate's CI lower bound.
    let mut ranked = faster;
    ranked.sort_by(|a, b| {
        let ma = a.stats.paired_wall_pct_median.unwrap_or(f64::INFINITY);
        let mb = b.stats.paired_wall_pct_median.unwrap_or(f64::INFINITY);
        ma.total_cmp(&mb)
    });
    if let (Some(best), Some(second)) = (ranked.first(), ranked.get(1))
        && let (Some(best_ci), Some(sec_ci)) = (
            best.stats.paired_wall_pct_ci.as_ref(),
            second.stats.paired_wall_pct_ci.as_ref(),
        )
        && best_ci.high_pct < sec_ci.low_pct
    {
        return (
            Verdict::Faster,
            Some(best.candidate.command.clone()),
            Some(format!(
                "{} has a non-overlapping 95% interval below all other candidates.",
                best.candidate.command
            )),
        );
    }
    (
        Verdict::Faster,
        None,
        Some(
            "Multiple candidates beat baseline with overlapping uncertainty intervals; declining to name a single winner."
                .to_owned(),
        ),
    )
}

fn fmt_ns(ns: f64) -> String {
    if ns >= 1_000_000_000.0 {
        format!("{:.3} s", ns / 1e9)
    } else if ns >= 1_000_000.0 {
        format!("{:.2} ms", ns / 1e6)
    } else if ns >= 1_000.0 {
        format!("{:.1} us", ns / 1e3)
    } else {
        format!("{ns:.0} ns")
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "formats summary header, per-candidate tables, verdicts, and optional profile diff"
)]
pub fn write_text(report: &BenchReport, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "Microscope bench  {} ({})",
        report.reader_version, report.reader_build_id
    )?;
    writeln!(
        out,
        "Primary metric    wall time per completed process (process startup included)"
    )?;
    writeln!(out, "Baseline          {}", report.baseline.command)?;
    if let Some(cpu) = &report.environment.effective_cpu {
        writeln!(
            out,
            "CPU affinity      {} (requested: {})",
            cpu,
            report
                .environment
                .requested_cpu
                .as_deref()
                .unwrap_or("inherited")
        )?;
    }
    writeln!(
        out,
        "Workload check    {}",
        report.environment.workload_equivalence
    )?;
    if report.environment.work_count_per_pair_side > 1 {
        writeln!(
            out,
            "Calibrated batch  {} sequential invocations per pair side ({})",
            report.environment.work_count_per_pair_side, report.environment.startup_note
        )?;
    }
    writeln!(out)?;

    for cand in &report.candidates {
        let s = &cand.stats;
        if report.candidates.len() > 1 {
            writeln!(
                out,
                "=== Candidate {}: {} ===",
                cand.candidate_index, cand.candidate.command
            )?;
        } else {
            writeln!(out, "Candidate         {}", cand.candidate.command)?;
        }
        writeln!(
            out,
            "Measured pairs    {} of {} usable       Warmups excluded    {} per build",
            s.usable_pairs, s.total_pairs, report.environment.warmup_per_build
        )?;
        writeln!(
            out,
            "Order             {} AB, {} BA          Outlier removal     {}",
            s.ab_pairs, s.ba_pairs, s.outlier_removal
        )?;
        writeln!(out)?;

        let mut table = crate::present::table::Table::new(vec![
            crate::present::table::Column::left("Metric"),
            crate::present::table::Column::right("Baseline median (IQR)"),
            crate::present::table::Column::right("Candidate median (IQR)"),
        ]);
        if let (Some(bw), Some(cw)) = (&s.baseline_wall, &s.candidate_wall) {
            table.row(vec![
                "Wall time".to_owned(),
                format!("{} ({})", fmt_ns(bw.median), fmt_ns(bw.iqr)),
                format!("{} ({})", fmt_ns(cw.median), fmt_ns(cw.iqr)),
            ]);
        }
        if let (Some(bc), Some(cc)) = (&s.baseline_cpu, &s.candidate_cpu) {
            table.row(vec![
                "CPU time".to_owned(),
                format!("{} ({})", fmt_ns(bc.median), fmt_ns(bc.iqr)),
                format!("{} ({})", fmt_ns(cc.median), fmt_ns(cc.iqr)),
            ]);
        }
        if let (Some(bc), Some(cc)) = (&s.baseline_cycles, &s.candidate_cycles) {
            table.row(vec![
                "Cycles".to_owned(),
                format!("{:.0} ({:.0})", bc.median, bc.iqr),
                format!("{:.0} ({:.0})", cc.median, cc.iqr),
            ]);
        }
        if let (Some(bi), Some(ci)) = (&s.baseline_instructions, &s.candidate_instructions) {
            table.row(vec![
                "Instructions".to_owned(),
                format!("{:.0} ({:.0})", bi.median, bi.iqr),
                format!("{:.0} ({:.0})", ci.median, ci.iqr),
            ]);
        }
        if let (Some(bi), Some(ci)) = (s.baseline_ipc_median, s.candidate_ipc_median) {
            table.row(vec![
                "IPC".to_owned(),
                format!("{bi:.2}"),
                format!("{ci:.2}"),
            ]);
        }
        writeln!(out, "{}", table.render())?;
        if let Some(reason) = &s.pmu_unavailable_reason {
            writeln!(out, "PMU counters      unavailable ({reason})")?;
        }
        writeln!(out)?;

        if let Some(pct) = s.paired_wall_pct_median {
            let ci_text = s.paired_wall_pct_ci.as_ref().map_or_else(
                || "95% interval unavailable (< 6 usable pairs)".to_owned(),
                |ci| {
                    format!(
                        "95% interval [{:+.2}%, {:+.2}%] ({}; achieved {:.1}%)",
                        ci.low_pct,
                        ci.high_pct,
                        ci.method,
                        ci.achieved_coverage * 100.0
                    )
                },
            );
            writeln!(out, "Paired wall-time change  {pct:+.2}%    {ci_text}")?;
        }
        writeln!(
            out,
            "Decision                 {}    Practical threshold ±{:.1}%",
            s.verdict.label(),
            s.threshold_pct
        )?;
        writeln!(out, "Basis                    {}", s.verdict_reason)?;
        if s.invalid_pairs > 0 {
            for pair in cand.pairs.iter().filter(|p| !p.usable).take(5) {
                if let Some(reason) = &pair.exclusion_reason {
                    writeln!(out, "  Invalid pair {}: {reason}", pair.pair_index)?;
                }
            }
        }
        if let Some(exp) = &cand.profile_explanation {
            writeln!(out)?;
            writeln!(
                out,
                "Follow-up profile diff (saved: {} vs {}):",
                exp.baseline_profile, exp.candidate_profile
            )?;
            writeln!(out, "  {}", exp.note)?;
            let mut ptable = crate::present::table::Table::new(vec![
                crate::present::table::Column::right("before"),
                crate::present::table::Column::right("after"),
                crate::present::table::Column::right("delta"),
                crate::present::table::Column::right("share"),
                crate::present::table::Column::left("function (sampled estimate)"),
            ]);
            for row in &exp.top_changes {
                let sign = if row.delta_own_ns < 0 { "-" } else { "+" };
                #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
                let delta_abs = fmt_ns(row.delta_own_ns.unsigned_abs() as f64);
                #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
                ptable.row(vec![
                    fmt_ns(row.before_own_ns as f64),
                    fmt_ns(row.after_own_ns as f64),
                    format!("{sign}{delta_abs}"),
                    format!(
                        "{:.1}% -> {:.1}%",
                        row.share_before_pct, row.share_after_pct
                    ),
                    if row.status == "changed" {
                        row.function.clone()
                    } else {
                        format!("{} [{}]", row.function, row.status)
                    },
                ]);
            }
            writeln!(out, "{}", ptable.render())?;
        }
        writeln!(out)?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out, "Multi-candidate summary: {note}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct BenchWrap {
        #[command(flatten)]
        args: BenchArgs,
    }

    fn parse_bench(argv: &[&str]) -> BenchArgs {
        BenchWrap::try_parse_from(argv).expect("parse bench").args
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "end-to-end trust test matrix")]
    fn end_to_end_bench_self_slowdown_broken_candidate_and_replay_order() {
        let dir = std::env::temp_dir().join(format!("microscope-bench-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_script = |name: &str, body: &str| -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
            }
            path
        };

        let fast = make_script("fast.sh", "printf 'checksum-ok\\n'");
        // sleep-ok: workload (controlled 50ms slowdown for paired bench verdict test)
        let slow = make_script("slow.sh", "sleep 0.05; printf 'checksum-ok\\n'");
        let wrong_out = make_script("wrong.sh", "printf 'checksum-BAD\\n'");
        let crashing = make_script("crash.sh", "echo boom >&2; exit 7");

        // 1. Controlled slowdown (fast vs slow -> Slower; slow vs fast -> Faster).
        let slower_report = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            fast.to_str().unwrap(),
            "--candidate",
            slow.to_str().unwrap(),
            "--warmup",
            "1",
            "--repeat",
            "6",
            "--check-output",
            "--json",
        ]))
        .unwrap();
        assert_eq!(slower_report.overall_verdict, Verdict::Slower);
        assert_eq!(
            slower_report.environment.workload_equivalence,
            "verified_by_stdout_sha256"
        );
        assert_eq!(slower_report.reader_version, microscope_engine::VERSION);
        assert_eq!(slower_report.reader_build_id, microscope_engine::BUILD_ID);

        let faster_report = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            slow.to_str().unwrap(),
            "--candidate",
            fast.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "6",
            "--check-output",
        ]))
        .unwrap();
        assert_eq!(faster_report.overall_verdict, Verdict::Faster);

        // Save JSON and replay its exact recorded pair order.
        let saved_json = dir.join("prior.json");
        std::fs::write(
            &saved_json,
            serde_json::to_string_pretty(&slower_report).unwrap(),
        )
        .unwrap();
        let replayed = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            fast.to_str().unwrap(),
            "--candidate",
            fast.to_str().unwrap(),
            "--warmup",
            "0",
            "--replay-order",
            saved_json.to_str().unwrap(),
        ]))
        .unwrap();
        let orig_order: Vec<PairOrder> = slower_report.candidates[0]
            .pairs
            .iter()
            .map(|p| p.order)
            .collect();
        let rep_order: Vec<PairOrder> = replayed.candidates[0]
            .pairs
            .iter()
            .map(|p| p.order)
            .collect();
        assert_eq!(orig_order, rep_order);
        assert_eq!(replayed.environment.workload_equivalence, "unverified");

        // 2. Trust test 3: candidate returning wrong output is caught by --check-output.
        let bad_out = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            slow.to_str().unwrap(),
            "--candidate",
            wrong_out.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "6",
            "--check-output",
        ]))
        .unwrap();
        assert_eq!(bad_out.overall_verdict, Verdict::Invalid);
        assert_eq!(bad_out.overall_verdict.exit_code(), 4);

        // 3. Crashing candidate preserves diagnostics and prevents speedup verdict.
        let crashed = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            slow.to_str().unwrap(),
            "--candidate",
            crashing.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "2",
        ]))
        .unwrap();
        assert_eq!(crashed.overall_verdict, Verdict::Invalid);
        assert!(
            crashed.candidates[0].pairs[0]
                .exclusion_reason
                .as_deref()
                .is_some_and(|r| r.contains("boom") && r.contains("Some(7)")),
            "{:?}",
            crashed.candidates[0].pairs[0].exclusion_reason
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bench_profile_explanation_ranks_absolute_own_cost_even_when_share_rises() {
        use microscope_data::capture::fixture::CaptureFixture;

        // Baseline: hot_fn = 20ms (20% of 100ms), other_fn = 80ms (80%).
        let mut base_cap = CaptureFixture::new();
        base_cap.setting("weight", "nanoseconds");
        base_cap.sample_stack(&["hot_fn"], 20_000_000);
        base_cap.sample_stack(&["other_fn"], 80_000_000);
        let mut base_bytes = Vec::new();
        microscope_data::capture::file::write(&base_cap.finish(), &mut base_bytes).unwrap();
        let base_prof = Profile::from_bytes(&base_bytes).unwrap().profile;

        // Candidate: hot_fn = 15ms (30% of 50ms — share rose, but absolute cost dropped 5ms!),
        // other_fn = 35ms (70%).
        let mut cand_cap = CaptureFixture::new();
        cand_cap.setting("weight", "nanoseconds");
        cand_cap.sample_stack(&["hot_fn"], 15_000_000);
        cand_cap.sample_stack(&["other_fn"], 35_000_000);
        let mut cand_bytes = Vec::new();
        microscope_data::capture::file::write(&cand_cap.finish(), &mut cand_bytes).unwrap();
        let cand_prof = Profile::from_bytes(&cand_bytes).unwrap().profile;

        let exp = explain_profile_diff(
            &base_prof,
            &cand_prof,
            Path::new("base.usprof"),
            Path::new("cand.usprof"),
            1,
        );
        // other_fn saved 45ms (#1 by abs delta), hot_fn saved 5ms (#2) while share rose 20% -> 30%.
        let hot = exp
            .top_changes
            .iter()
            .find(|r| r.function == "hot_fn")
            .expect("hot_fn row");
        assert_eq!(hot.before_own_ns, 20_000_000);
        assert_eq!(hot.after_own_ns, 15_000_000);
        assert_eq!(hot.delta_own_ns, -5_000_000);
        assert!((hot.share_before_pct - 20.0).abs() < 0.1);
        assert!((hot.share_after_pct - 30.0).abs() < 0.1);
        assert!(hot.sampled_estimate);
    }

    #[test]
    fn bench_multi_candidate_declines_winner_on_overlapping_intervals_and_validator_works() {
        let dir =
            std::env::temp_dir().join(format!("microscope-bench-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_script = |name: &str, body: &str| -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
            }
            path
        };

        let ok = make_script("ok.sh", "printf '42\\n'");
        let bad = make_script("bad.sh", "printf '99\\n'");

        // Multi-candidate self-comparison declines to name a winner.
        let multi = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            ok.to_str().unwrap(),
            "--candidate",
            ok.to_str().unwrap(),
            "--candidate",
            ok.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "6",
        ]))
        .unwrap();
        assert_eq!(multi.candidates.len(), 2);
        assert!(multi.winner.is_none());
        assert!(multi.winner_note.is_some());

        // Custom --validator catches incorrect output even when exit code is 0.
        let validated = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            ok.to_str().unwrap(),
            "--candidate",
            bad.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "2",
            "--validator",
            "grep -qx 42 \"$MICROSCOPE_BENCH_OUTPUT_FILE\"",
        ]))
        .unwrap();
        assert_eq!(validated.overall_verdict, Verdict::Invalid);
        assert_eq!(
            validated.environment.workload_equivalence,
            "verified_by_validator"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
