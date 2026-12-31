//! Bounded follow-up profiling and multi-candidate ranking for `microscope bench`.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use microscope_engine::backend::sha256_hex;
use microscope_engine::profiler::{
    HwCounters, KernelStacks, Preset, Profile, RecordOptions, Watch, record_watched,
};

use super::args::{BenchEnvVar, ShellSpec};
use super::report::{CandidateBenchReport, PhaseFailure};
use super::runner::{MAX_DIAGNOSTIC_STDERR_BYTES, TargetExec, next_temp_seq, run_validator};
use super::stats::Verdict;

pub enum FollowupOutcome {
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
pub fn record_followup_profile(
    target: &TargetExec,
    shell: &ShellSpec,
    role: &str,
    command_label: &str,
    shared_args: &[String],
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    input_file: Option<&Path>,
    prepare: Option<&str>,
    cpus: Option<&microscope_engine::profiler::CpuList>,
    timeout: Option<Duration>,
    check_output: bool,
    validator: Option<&str>,
    out_path: &Path,
) -> Result<FollowupOutcome> {
    if let Some(prep_cmd) = prepare
        && let Some(failure) = super::hooks::run_hook(
            "prepare",
            role,
            prep_cmd,
            None,
            Some(1),
            cwd,
            shared_env,
            role_env,
            timeout,
        )?
    {
        return Ok(FollowupOutcome::Failed(failure));
    }
    let seq = next_temp_seq();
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
            let finished = {
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (done, _) = cvar
                    .wait_timeout_while(guard, limit, |finished| !*finished)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *done
            };
            if !finished {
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
        {
            let mut done = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *done = true;
        }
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
                phase: "profile".to_owned(),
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
            phase: "profile".to_owned(),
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
            phase: "profile".to_owned(),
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
            phase: "profile".to_owned(),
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

/// Summarizes overall verdict and optional clear winner across all candidates.
///
/// A candidate is only declared the clear winner if it is `Faster`, no
/// candidate is `Invalid`, and its 95% confidence interval upper bound lies
/// strictly below the 95% confidence interval lower bound of EVERY other
/// contender (regardless of candidate ordering or median rank).
#[expect(
    clippy::too_many_lines,
    reason = "evaluates overall verdict, strict all-contender winner check, and overlap explanation"
)]
pub fn summarize_overall(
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
            Some(
                "One or more candidates had invalid measurements or failed phases; no winner named."
                    .to_owned(),
            ),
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
                Some(cand.candidate.display().to_owned()),
                Some(format!(
                    "{} has a non-overlapping 95% interval [{:+.2}%, {:+.2}%] strictly below every other contender.",
                    cand.candidate.display(),
                    best_ci.low_pct,
                    best_ci.high_pct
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
                    other.candidate.display(),
                    other_ci.low_pct,
                    other_ci.high_pct
                )),
                None => Some(format!("{} (no 95% interval)", other.candidate.display())),
                Some(_) => None,
            })
            .collect();
        format!(
            "Declining to name a single winner: leading candidate {} [{:+.2}%, {:+.2}%] overlaps with {}.",
            leader.candidate.display(),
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
