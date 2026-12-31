use anyhow::Result;
use microscope_engine::profiler::{MarkerKind, Profile, RunRecord, Source};

use super::super::format::plural;
use super::args::MetricArg;
use super::json::{HardwareCounters, HardwareCountersDiff, OffCpuReport, RuntimeLabel};
use super::record::{behind, should_show_ring_warning, without_a_counter, zero_samples_warning};
use super::render::{ThreadSelection, precision_for_event};
use super::report;

const FEWEST_JUDGED_SAMPLES: u64 = 50;
const LEAST_JUDGED_CPU: u64 = 50_000_000;

#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "renders exact coverage accounting and remediation hints for legacy and current captures"
)]
pub(super) fn coverage(
    profile: &Profile,
    sample_count: u64,
    unit: &str,
    lost: u64,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let paused = !profile.gaps().is_empty();
    let total = profile.sampled_cpu();
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let counted = profile.counted();
    let is_exact_source = unit == "executions"
        || (matches!(unit, "page faults" | "minor faults" | "major faults")
            && profile
                .setting("source")
                .is_some_and(|src| src.contains("(every fault)")));
    if is_exact_source {
        return Ok(());
    }
    let judged = sample_count >= FEWEST_JUDGED_SAMPLES
        && (unit != "nanoseconds" || counted == 0 || counted >= LEAST_JUDGED_CPU);
    if !judged {
        if unit == "nanoseconds" && counted > 0 && counted < LEAST_JUDGED_CPU {
            writeln!(
                out,
                "The program ran {} of CPU time ({}); function percentages have high variance. \
                 Record with --preset max, --repeat N, or --repeat 1s for tighter estimates.",
                seconds(counted),
                plural(sample_count, "sample")
            )?;
        } else if unit == "nanoseconds" {
            writeln!(
                out,
                "Only {} collected; function percentages have high variance. Record with \
                 --preset max, a higher --rate, --repeat N, or --repeat 1s \
                 (or --function SYMBOL --period 1 for exact calls).",
                plural(sample_count, "sample")
            )?;
        } else {
            writeln!(
                out,
                "Only {} collected; function percentages have high variance. Record with \
                 --preset max, a smaller --period, --repeat N, or --repeat 1s.",
                plural(sample_count, "sample")
            )?;
        }
    } else if matches!(unit, "nanoseconds" | "cycles") && total < counted / 1000 * 995 {
        let sampled_pct = total as f64 * 100.0 / counted as f64;
        let total_label = if unit == "nanoseconds" {
            format!("{} CPU time", seconds(counted))
        } else {
            format!("{} cycles", report::grouped(u128::from(counted)))
        };
        let has_kernel_row = super::diagnostics::has_unsampled_kernel_row(profile);
        let kernel_off = profile.setting("kernel stacks") == Some("off");
        if has_kernel_row {
            writeln!(
                out,
                "Sampled {:.0}% of {}{}; the remaining {:.0}% is shown as [kernel, not sampled].",
                sampled_pct,
                total_label,
                if paused { " while sampling was on" } else { "" },
                100.0 - sampled_pct,
            )?;
        } else if kernel_off {
            if profile.total_weight() >= counted / 1000 * 995 {
                writeln!(
                    out,
                    "Sampled {:.0}% of {}{}. Totals were scaled up (this recording does not separate unsampled kernel time into its own row).",
                    sampled_pct,
                    total_label,
                    if paused { " while sampling was on" } else { "" }
                )?;
            } else {
                writeln!(
                    out,
                    "Sampled {:.0}% of {}{}; attribution of the remaining {:.0}% is unknown in this recording.",
                    sampled_pct,
                    total_label,
                    if paused { " while sampling was on" } else { "" },
                    100.0 - sampled_pct,
                )?;
            }
        } else {
            writeln!(
                out,
                "Sampled {:.0}% of {}{}. Totals are scaled up.",
                sampled_pct,
                total_label,
                if paused { " while sampling was on" } else { "" }
            )?;
        }
        if kernel_off && sampled_pct < 95.0 && !paused {
            writeln!(
                out,
                "User-space samples leave {:.0}% of CPU time unattributed ({} lost samples). \
                 Grant BPF capabilities (CAP_BPF, CAP_PERFMON) or record with --kernel-stacks \
                 to attribute kernel time to its calling user stack.",
                100.0 - sampled_pct,
                lost
            )?;
        } else if !kernel_off && sampled_pct < 95.0 && !paused {
            writeln!(
                out,
                "Low sampling coverage ({sampled_pct:.0}%, {lost} lost samples); record with --preset max, \
                 a higher --rate, or --repeat N for tighter estimates."
            )?;
        }
    }

    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
pub(super) fn cost(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
    let (used, loading) = profile.recorder_cpu();
    let setup = profile.recorder_setup().min(used);

    if used > 0 && setup > 0 {
        writeln!(
            out,
            "Recording took {:.3} s of microscope's CPU time, {:.3} s of it reading debug \
             information: {:.3} s starting up, and {:.3} s after setup, including processing after exit.",
            seconds(used),
            seconds(loading),
            seconds(setup),
            seconds(used - setup)
        )?;
    } else if used > 0 {
        writeln!(
            out,
            "Recording took {:.3} s of microscope's CPU time including processing after exit, {:.3} s of it reading debug \
             information.",
            seconds(used),
            seconds(loading)
        )?;
    }

    if let Some(enrichment) = profile
        .setting("final debug enrichment cpu ns")
        .and_then(|text| text.parse::<u64>().ok())
    {
        writeln!(
            out,
            "Of that, {:.3} s read full debug metadata after collection ended; \
             that work did not pause sampling.",
            seconds(enrichment)
        )?;
    }

    if let Some((raised, kept)) = profile.kept_share() {
        writeln!(
            out,
            "To stay within a budget of {}, microscope kept {:.1}% of the samples, chosen at \
             random, and weighted each by the ones dropped beside it: totals are exact, and a \
             function's share is within {:.1} points 95% of the time.",
            profile.setting("budget").unwrap_or("its budget"),
            kept as f64 * 100.0 / raised.max(1) as f64,
            profile.share_margin() * 100.0
        )?;
    }
    if let Some(warning) = profile.setting("budget warning") {
        writeln!(out, "{warning}.")?;
    }

    if let Some(mut behind) = behind(profile) {
        behind[..1].make_ascii_uppercase();
        writeln!(out, "{behind}.")?;
    }

    for note in recording_notes(profile) {
        writeln!(out, "{note}")?;
    }

    Ok(())
}

const HEAVY_SYSCALL_TRACE: u64 = 100_000;

pub(super) fn lost_records_note(profile: &Profile, records: u64) -> String {
    let unsymbolized = profile.unsymbolized_frames();
    let symbols = if unsymbolized == 0 {
        "all frames were symbolized".to_owned()
    } else {
        format!("{} left unsymbolized", plural(unsymbolized, "frame"))
    };
    let detail = if profile.setting("off-CPU") == Some("on") {
        format!("{symbols}; off-CPU totals may be low")
    } else {
        symbols
    };
    format!(
        "the kernel dropped {} of mappings, thread names, and context switches ({detail})",
        plural(records, "record")
    )
}

pub(super) fn syscall_overhead_note(
    profile: &Profile,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let streamed = matches!(profile.setting("syscalls"), Some("calls" | "full"));
    let lost = profile.syscalls_lost();
    let count = profile.syscall_count();
    let overflowed = lost.overflowed > 0 || lost.dropped > 0;
    if !(overflowed || (streamed && count >= HEAVY_SYSCALL_TRACE)) {
        return Ok(());
    }

    if lost.overflowed > 0 {
        writeln!(
            out,
            "Traced {} system calls ({} arrived while the ring was full); expect lower throughput \
             and higher latency while recording. Use --syscalls counts or --syscalls off when \
             measuring throughput.",
            report::grouped(u128::from(count)),
            report::grouped(u128::from(lost.overflowed)),
        )?;
    } else {
        writeln!(
            out,
            "Traced {} system calls; expect lower throughput and higher latency while recording. \
             Use --syscalls counts or --syscalls off when measuring throughput.",
            report::grouped(u128::from(count)),
        )?;
    }
    Ok(())
}

pub(super) use super::notes::recording_notes;

#[expect(
    clippy::cast_precision_loss,
    reason = "milliseconds need no more precision than f64's"
)]
pub(super) fn snapshots(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
    let (snapshots, held, failures) = profile.task_snapshots();
    let (live, read, changed) = profile.live_snapshots();

    let left_out = if read >= changed && read > 0 {
        format!(
            "{changed} of the {read} tasks and threads they read ({:.1}%)",
            changed as f64 * 100.0 / read as f64
        )
    } else {
        format!("{changed} tasks and threads")
    };
    if live > 0 {
        writeln!(
            out,
            "{} read where its tasks wait and its threads are as it ran, leaving out {left_out} \
             because they changed while read.",
            plural(live, "snapshot"),
        )?;
    }

    let stopped = snapshots - live;
    if stopped > 0 {
        writeln!(
            out,
            "{} held the program stopped for {:.3} s, {:.1} ms each, to read where its tasks \
             wait or its threads are.",
            plural(stopped, "snapshot"),
            seconds(held),
            held as f64 / 1e6 / stopped as f64,
        )?;
    }

    let tasks = profile
        .tasks()
        .iter()
        .any(|task| task.noun != microscope_engine::profiler::THREAD);
    if snapshots > 0 && tasks {
        writeln!(
            out,
            "{} of the {} samples ran a task the snapshots either side of them agree on.",
            profile.task_samples(),
            profile.samples()
        )?;
    }

    if failures > 0 {
        writeln!(out, "Task snapshot failures or missed reads: {failures}.")?;
    }
    let problems = profile.task_snapshot_problems();
    if let Some((_, first)) = problems.first() {
        writeln!(
            out,
            "Task snapshot diagnostics: {}; first: {first}.",
            plural(problems.len() as u64, "note"),
        )?;
    }

    Ok(())
}

const EXEC_WRAPPERS: &[&str] = &[
    "taskset", "env", "numactl", "nice", "ionice", "chrt", "setsid", "nohup", "timeout", "stdbuf",
];

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage display needs no more precision than f64's"
)]
fn wrapper_exec_hint(
    profile: &Profile,
    selected_event: Option<u32>,
    total: u64,
    unit: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    if total == 0 || profile.setting("runs").is_some() {
        return Ok(());
    }
    let Some(program) = profile.setting("program") else {
        return Ok(());
    };
    let wrapper = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if !EXEC_WRAPPERS.contains(&wrapper) {
        return Ok(());
    }
    let Some(executed) = profile
        .setting("executed")
        .filter(|name| !name.is_empty() && *name != wrapper)
    else {
        return Ok(());
    };
    let Some(exec_at) = profile
        .setting("executed at")
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return Ok(());
    };
    let pre_exec = profile.weight_before(exec_at, selected_event);
    if pre_exec.saturating_mul(2) <= total {
        return Ok(());
    }
    let pct = pre_exec as f64 * 100.0 / total as f64;
    let advice = match wrapper {
        "env" => "; pass environment variables with --env KEY=VALUE instead",
        "taskset" => "; pin CPUs with --cpu instead",
        _ => "",
    };
    writeln!(
        out,
        "Note: {pct:.0}% of recorded {unit} came from the '{wrapper}' wrapper before executing \
         '{executed}'{advice}."
    )?;
    Ok(())
}

pub(super) fn display_program(profile: &Profile) -> &str {
    let program = profile.setting("program").unwrap_or("the program");
    let base = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(program);
    if EXEC_WRAPPERS.contains(&base)
        && let Some(executed) = profile.setting("executed")
        && !executed.is_empty()
        && executed != base
    {
        return executed;
    }
    base
}

pub(super) fn filtered_event_totals(
    profile: &Profile,
    event: Option<u32>,
    threads: Option<&[u32]>,
) -> (u64, u64) {
    let Some(rows) = threads else {
        return event.map_or_else(
            || {
                (
                    u64::try_from(profile.samples()).unwrap_or(u64::MAX),
                    profile.total_weight(),
                )
            },
            |ev| profile.event_totals(ev),
        );
    };
    let target_event = event.unwrap_or(0);
    let capture = profile.capture();
    let mut count = 0_u64;
    let mut weight = 0_u64;
    for range in &capture.sample_ranges {
        if !rows.contains(&range.thread) {
            continue;
        }
        let samples = capture.thread_samples(range);
        let events = capture.thread_sample_events(range);
        for (idx, &w) in samples.weight.iter().enumerate() {
            if events.get(idx).copied().unwrap_or(0) == target_event {
                count = count.saturating_add(1);
                weight = weight.saturating_add(w);
            }
        }
    }
    (count, weight)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
pub(super) fn write_summary_header(
    profile: &Profile,
    sample_count: u64,
    total: u64,
    selected_event: Option<u32>,
    unit: &str,
    filtered: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let program = display_program(profile);
    let weight = |value: u64| match unit {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => format!("{} {unit}", report::grouped(u128::from(value))),
    };
    let runs_suffix = profile
        .setting("runs")
        .and_then(|r| r.parse::<u32>().ok())
        .filter(|&r| r > 1)
        .map(|r| format!(" ({r} runs)"))
        .unwrap_or_default();

    if !filtered
        && unit == "executions"
        && (profile.counted() > 0 || profile.setting("function stacks").is_some())
    {
        let calls = profile.counted().saturating_sub(profile.repeats());
        let bound = if profile.setting("function retries").is_some() && profile.lost_samples() > 0 {
            "at most "
        } else {
            ""
        };
        let share = if calls == 0 {
            0.0
        } else {
            sample_count as f64 * 100.0 / calls as f64
        };
        writeln!(
            out,
            "{program}: {bound}{calls} executions, {sample_count} with stacks ({share:.1}%){runs_suffix}"
        )?;
        writeln!(
            out,
            "Stacks are sampled; function costs are estimates, not exact call counts."
        )?;
    } else if !filtered
        && selected_event.is_none()
        && let Some((raised, kept)) = profile.kept_share()
    {
        writeln!(
            out,
            "{program}: {kept} of {raised} samples kept, {}{runs_suffix}",
            weight(total)
        )?;
    } else {
        let method = precision_for_event(profile, Source::Samples, selected_event)
            .map(|precision| format!(" ({})", precision.as_setting()))
            .unwrap_or_default();
        let displayed = if !filtered
            && selected_event.is_none()
            && matches!(unit, "page faults" | "minor faults" | "major faults")
            && profile.counted() > 0
        {
            profile.counted()
        } else {
            total
        };
        writeln!(
            out,
            "{program}: {sample_count} samples{method}, {}{runs_suffix}",
            weight(displayed)
        )?;
    }

    Ok(())
}

pub(super) fn throttle_warning(profile: &Profile) -> Option<String> {
    let throttles = profile.throttles();
    (throttles > 0).then(|| {
        format!(
            "warning: the kernel throttled sampling {} during the recording \
             (perf interrupt CPU limit); reported CPU time may be under-counted \
             (use a lower --rate)",
            plural(throttles, "time")
        )
    })
}

pub(super) fn interpreted_truncation_count(profile: &Profile) -> u64 {
    use microscope_data::capture::records::{AccountKind, Truncation};

    profile
        .capture()
        .account(AccountKind::Truncated as u32 + Truncation::InterpretedEnded as u32)
}

pub(super) fn interpreted_truncation_warning(count: u64) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "warning: {} hit the interpreted stack frame limit or ended early; \
             outer-caller totals may be under-reported",
            plural(count, "sample")
        )
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "prints summary header, coverage/selected repetition info, PMU summary, and instrumentation"
)]
pub(super) fn summary(
    profile: &Profile,
    selected_event: Option<u32>,
    threads: Option<&ThreadSelection>,
    selected_run: Option<&RunRecord>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let _span = microscope_engine::span!("report summary");
    let thread_rows = threads.map(|selection| selection.rows.as_slice());
    let (sample_count, total) = filtered_event_totals(profile, selected_event, thread_rows);
    let unit_owned = report::event_unit(profile, Source::Samples, selected_event);
    let unit = unit_owned.as_ref();
    let extra_filtered = threads.is_some() && selected_run.is_none();
    write_summary_header(
        profile,
        sample_count,
        total,
        selected_event,
        unit,
        threads.is_some(),
        out,
    )?;

    let lost = profile.lost_samples();
    if let Some(dropped) = profile.dropped_samples() {
        writeln!(out, "T{}.", &dropped[1..])?;
    }
    let records = profile.lost_records();
    if records > 0 {
        let note = lost_records_note(profile, records);
        writeln!(out, "T{}.", &note[1..])?;
    }
    if should_show_ring_warning(profile)
        && let Some(warning) = profile.setting("ring warning")
    {
        writeln!(out, "{warning}.")?;
    }
    if let Some(mut warning) = throttle_warning(profile) {
        warning[..1].make_ascii_uppercase();
        writeln!(out, "{warning}.")?;
    }

    if let Some(window) = profile.setting("window").filter(|window| *window != "all") {
        writeln!(out, "The recording kept {window} it reached.")?;
    }

    if let Some(rec) = selected_run {
        let total_runs = super::diagnostics::run_count(profile);
        let cov_text = if rec.counted_cpu_ns > 0 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "coverage percentage needs f64 display precision"
            )]
            let pct = (rec.sampled_cpu_ns as f64 * 100.0 / rec.counted_cpu_ns as f64).min(100.0);
            format!(", coverage {pct:.0}%")
        } else {
            String::new()
        };
        let status =
            super::diagnostics::run_status_label(rec.exit_code, rec.signal, rec.interrupted);
        let run_weight = report::format_weight(rec.weight.into(), unit, false);
        writeln!(
            out,
            "Selected repetition: run {} of {total_runs} (1 observation: {run_weight}, mean {run_weight}, no spread estimate, {} samples{cov_text}, status {status}).",
            rec.index, rec.samples
        )?;
        writeln!(
            out,
            "Whole-file metadata: {total_runs} runs total (aggregate {}); use without --iteration or with --runs to inspect all repetitions.",
            report::format_weight(profile.total_weight().into(), unit, false)
        )?;
    } else if !extra_filtered {
        wrapper_exec_hint(profile, selected_event, total, unit, out)?;
        coverage(profile, sample_count, unit, lost, out)?;
        if let Some(reps) = super::diagnostics::RepetitionsReport::from_profile(profile, unit) {
            let fmt = |v: u64| report::format_weight(v.into(), unit, false);
            let fmt_f = |v: f64| report::format_weight_f64(v, unit, false);
            writeln!(
                out,
                "Repetitions ({} runs): total {}, mean {}, median {}{}.{}",
                reps.runs,
                fmt(reps.total),
                fmt_f(reps.mean),
                reps.median.map_or_else(|| "n/a".to_owned(), fmt_f),
                match (reps.min, reps.max) {
                    (Some(lo), Some(hi)) => format!(", range {}..{}", fmt(lo), fmt(hi)),
                    _ => String::new(),
                },
                if reps.recoverable {
                    " Use --runs or --iteration N to inspect individual runs."
                } else {
                    " Individual runs cannot be recovered from this older merged capture."
                }
            )?;
            if !reps.failed_runs.is_empty() || !reps.interrupted_runs.is_empty() {
                writeln!(
                    out,
                    "Note: failed runs {:?}, interrupted runs {:?} remain included in this capture.",
                    reps.failed_runs, reps.interrupted_runs
                )?;
            }
        }
    }
    let event = selected_event.unwrap_or(0);
    if let Some(starved) = without_a_counter(profile, event) {
        writeln!(out, "T{}.", &starved[1..])?;
    } else if !extra_filtered
        && selected_run.is_none()
        && event == 0
        && let Some(warning) = zero_samples_warning(profile)
    {
        let mut line = warning.to_owned();
        line[..1].make_ascii_uppercase();
        writeln!(out, "{line}.")?;
    } else if sample_count > 0
        && let Some(percent) = profile.sampled_share(event)
    {
        writeln!(
            out,
            "Sampled {percent}% of the run: not enough CPU counters. Totals are scaled up."
        )?;
    }
    if let Some(fallback) = profile.setting(microscope_engine::profiler::pmu_keys::CYCLES_FALLBACK)
    {
        writeln!(out, "Note: {fallback}.")?;
    }
    pmu_summary_with_run(profile, unit, extra_filtered, selected_run, out)?;
    syscall_overhead_note(profile, out)?;
    snapshots(profile, out)?;

    instrumentation(profile, threads, limit, out)
}

pub(super) fn resolve_report_event(
    profile: &Profile,
    requested: Option<&str>,
    base: bool,
) -> Result<Option<u32>> {
    let recorded = profile.recorded_events();
    let side = if base { " in the --base profile" } else { "" };
    if let Some(name) = requested {
        if !recorded.is_empty() {
            if let Some(found) = recorded.iter().find(|ev| ev.name == name) {
                return Ok(Some(found.index));
            }
            let available: Vec<&str> = recorded.iter().map(|ev| ev.name.as_str()).collect();
            anyhow::bail!(
                "no recorded event named {name:?}{side}; available events: {}",
                available.join(", ")
            );
        }
        let native = profile.setting("weight").unwrap_or("nanoseconds");
        let matches_single = microscope_engine::profiler::ProfileEvent::from_name(name)
            .is_some_and(|ev| ev.unit() == native)
            || name == native;
        anyhow::ensure!(
            matches_single,
            "no recorded event named {name:?}{side} (this single-event profile was recorded in {native})"
        );
        return Ok(None);
    }
    Ok((recorded.len() > 1).then_some(0))
}

#[cfg(test)]
pub(super) fn pmu_summary(
    profile: &Profile,
    unit: &str,
    filtered: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    pmu_summary_with_run(profile, unit, filtered, None, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "GHz display needs no more precision than f64's"
)]
pub(super) fn pmu_summary_with_run(
    profile: &Profile,
    unit: &str,
    filtered: bool,
    selected_run: Option<&RunRecord>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let hw = HardwareCounters::from_profile_with_run(profile, selected_run);
    let scope = selected_run.map_or_else(
        || {
            if filtered {
                " (all processes)".to_owned()
            } else {
                String::new()
            }
        },
        |rec| format!(" (run {})", rec.index),
    );

    if let Some(cycles) = hw.cycles.filter(|&c| c > 0) {
        let mut parts = Vec::new();
        if unit == "nanoseconds" {
            let cpu_ns = selected_run.map_or_else(
                || profile.counted().max(profile.sampled_cpu()),
                |rec| rec.counted_cpu_ns.max(rec.sampled_cpu_ns).max(rec.weight),
            );
            if cpu_ns > 0 {
                let ghz = cycles as f64 / cpu_ns as f64;
                parts.push(format!("Effective clock: {ghz:.2} GHz"));
            }
        }
        if let (Some(insns), Some(ipc)) = (hw.instructions, hw.ipc) {
            parts.push(format!("IPC: {ipc:.2}"));
            writeln!(
                out,
                "{}{scope} ({} cycles, {} instructions)",
                parts.join(", "),
                report::grouped(u128::from(cycles)),
                report::grouped(u128::from(insns)),
            )?;
        } else if !parts.is_empty() {
            writeln!(
                out,
                "{}{scope} ({} cycles)",
                parts.join(", "),
                report::grouped(u128::from(cycles)),
            )?;
        }
    } else if let Some(reason) = &hw.unavailable_reason {
        writeln!(out, "Hardware counters{scope}: unavailable ({reason})")?;
    }

    let mut detail = Vec::new();
    if let Some(bm) = hw.branch_misses {
        let bm_s = report::grouped(u128::from(bm));
        if let (Some(br), Some(rate)) = (hw.branches, hw.branch_miss_rate_pct) {
            detail.push(format!(
                "branch-misses: {bm_s} ({rate:.2}% of {} branches)",
                report::grouped(u128::from(br)),
            ));
        } else {
            detail.push(format!("branch-misses: {bm_s}"));
        }
    }
    if let Some(cm) = hw.cache_misses {
        let cm_s = report::grouped(u128::from(cm));
        if let (Some(cr), Some(rate)) = (hw.cache_references, hw.cache_miss_rate_pct) {
            detail.push(format!(
                "cache-misses: {cm_s} ({rate:.2}% of {} refs)",
                report::grouped(u128::from(cr)),
            ));
        } else {
            detail.push(format!("cache-misses: {cm_s}"));
        }
    }
    if !detail.is_empty() {
        writeln!(out, "Hardware events{scope}: {}", detail.join(", "))?;
    }

    if let Some(td) = hw.topdown {
        let l2 = match (td.backend_memory_bound, td.backend_cpu_bound) {
            (Some(mem), Some(core)) => format!(" (Memory {mem:.1}%, Core {core:.1}%)"),
            _ => String::new(),
        };
        let smt = td
            .smt_contention
            .filter(|&s| s >= 0.05)
            .map_or_else(String::new, |s| format!(", SMT Contention {s:.1}%"));
        writeln!(
            out,
            "TopDown L1{scope}: Retiring {:.1}%, Bad Speculation {:.1}%, Frontend Bound {:.1}%, Backend Bound {:.1}%{l2}{smt}",
            td.retiring, td.bad_speculation, td.frontend_bound, td.backend_bound,
        )?;
    } else if let Some(note) = profile.setting(microscope_engine::profiler::pmu_keys::TOPDOWN_NOTE)
    {
        writeln!(out, "Note: {note}.")?;
    }
    Ok(())
}

fn fmt_pct_delta(pct: Option<f64>) -> String {
    pct.map_or_else(|| "n/a".to_owned(), |p| format!("{p:+.1}%"))
}

#[cfg(test)]
pub(super) fn pmu_diff_summary(
    base: &Profile,
    current: &Profile,
    metric: Option<MetricArg>,
    filtered: bool,
    show_clock_note: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    pmu_diff_summary_with_runs(
        base,
        current,
        None,
        None,
        metric,
        filtered,
        show_clock_note,
        out,
    )
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "compares PMU counters with optional selected repetition context on each side"
)]
pub(super) fn pmu_diff_summary_with_runs(
    base: &Profile,
    current: &Profile,
    base_run: Option<&RunRecord>,
    current_run: Option<&RunRecord>,
    metric: Option<MetricArg>,
    filtered: bool,
    show_clock_note: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let before = HardwareCounters::from_profile_with_run(base, base_run);
    let after = HardwareCounters::from_profile_with_run(current, current_run);
    let diff = HardwareCountersDiff::between(&before, &after);
    let scope = match (base_run, current_run, filtered) {
        (Some(b), Some(c), _) => format!(" (before run {}, after run {})", b.index, c.index),
        (Some(b), None, _) => format!(" (before run {}, after whole file)", b.index),
        (None, Some(c), _) => format!(" (before whole file, after run {})", c.index),
        (None, None, true) => " (all processes)".to_owned(),
        (None, None, false) => String::new(),
    };

    if let Some(cycles) = &diff.cycles
        && cycles.before > 0
        && cycles.after > 0
    {
        let c_pct = fmt_pct_delta(cycles.pct_change);
        let c0_s = report::grouped(u128::from(cycles.before));
        let c1_s = report::grouped(u128::from(cycles.after));
        if let (Some(insns), Some(ipc)) = (&diff.instructions, &diff.ipc) {
            writeln!(
                out,
                "Hardware counters{scope}: {c0_s} \u{2192} {c1_s} cycles ({c_pct}), {} \u{2192} {} instructions ({}), IPC {:.2} \u{2192} {:.2}",
                report::grouped(u128::from(insns.before)),
                report::grouped(u128::from(insns.after)),
                fmt_pct_delta(insns.pct_change),
                ipc.before,
                ipc.after,
            )?;
        } else {
            writeln!(
                out,
                "Hardware counters{scope}: {c0_s} \u{2192} {c1_s} cycles ({c_pct})"
            )?;
        }
    } else if let Some(insns) = &diff.instructions
        && insns.before > 0
        && insns.after > 0
    {
        writeln!(
            out,
            "Hardware counters{scope}: {} \u{2192} {} instructions ({})",
            report::grouped(u128::from(insns.before)),
            report::grouped(u128::from(insns.after)),
            fmt_pct_delta(insns.pct_change),
        )?;
    } else if base_run.is_some() || current_run.is_some() {
        let reasons: Vec<&str> = [
            before.unavailable_reason.as_deref(),
            after.unavailable_reason.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !reasons.is_empty() {
            writeln!(
                out,
                "Hardware counters{scope}: unavailable ({})",
                reasons.join("; ")
            )?;
        }
    }

    let mut detail = Vec::new();
    for (label, delta, r0, r1) in [
        (
            "branch-misses",
            &diff.branch_misses,
            before.branch_miss_rate_pct,
            after.branch_miss_rate_pct,
        ),
        (
            "cache-misses",
            &diff.cache_misses,
            before.cache_miss_rate_pct,
            after.cache_miss_rate_pct,
        ),
    ] {
        if let Some(d) = delta {
            let pct = fmt_pct_delta(d.pct_change);
            let b_s = report::grouped(u128::from(d.before));
            let a_s = report::grouped(u128::from(d.after));
            if let (Some(r0), Some(r1)) = (r0, r1) {
                detail.push(format!(
                    "{label}: {r0:.2}% \u{2192} {r1:.2}% ({b_s} \u{2192} {a_s}, {pct})"
                ));
            } else {
                detail.push(format!("{label}: {b_s} \u{2192} {a_s} ({pct})"));
            }
        }
    }
    if !detail.is_empty() {
        writeln!(out, "Hardware events{scope}: {}", detail.join(", "))?;
    }

    if let Some(td) = &diff.topdown {
        let l2 = match (&td.backend_memory_bound, &td.backend_cpu_bound) {
            (Some(mem), Some(core)) => format!(
                " (Memory {:.1}% \u{2192} {:.1}%, Core {:.1}% \u{2192} {:.1}%)",
                mem.before, mem.after, core.before, core.after
            ),
            _ => String::new(),
        };
        writeln!(
            out,
            "TopDown L1{scope}: Retiring {:.1}% \u{2192} {:.1}%, Bad Spec {:.1}% \u{2192} {:.1}%, Frontend {:.1}% \u{2192} {:.1}%, Backend {:.1}% \u{2192} {:.1}%{l2}",
            td.retiring.before,
            td.retiring.after,
            td.bad_speculation.before,
            td.bad_speculation.after,
            td.frontend_bound.before,
            td.frontend_bound.after,
            td.backend_bound.before,
            td.backend_bound.after,
        )?;
    }

    if show_clock_note
        && let (Some(ghz0), Some(ghz1)) = (
            report::effective_clock_ghz_for_run(base, base_run),
            report::effective_clock_ghz_for_run(current, current_run),
        )
        && ghz0 > 0.0
    {
        let shift_pct = (ghz1 - ghz0) * 100.0 / ghz0;
        if shift_pct.abs() > 3.0 && matches!(metric, None | Some(MetricArg::Time)) {
            writeln!(
                out,
                "Note: effective clock shifted {ghz0:.2} GHz \u{2192} {ghz1:.2} GHz ({shift_pct:+.1}%); use --metric cycles for frequency-independent per-function deltas."
            )?;
        }
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
pub(super) fn off_cpu(
    profile: &Profile,
    threads: Option<&ThreadSelection>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let Some(report) = OffCpuReport::collect(profile, threads) else {
        return Ok(());
    };
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let longest = report
        .threads
        .first()
        .map(|thread| {
            format!(
                "; longest: {} {}, {}",
                thread.name.as_deref().unwrap_or("thread"),
                thread.tid,
                seconds(thread.total_ns)
            )
        })
        .unwrap_or_default();

    if report.total_ns >= 1_000_000 {
        writeln!(
            out,
            "{} {} for {}{}: {} blocked, {} preempted{longest}.",
            plural(report.threads_count, "thread"),
            if report.threads_count == 1 {
                "was off its CPU"
            } else {
                "were off their CPUs"
            },
            seconds(report.total_ns),
            if report.threads_count == 1 {
                ""
            } else {
                " between them"
            },
            seconds(report.blocked_ns),
            seconds(report.preempted_ns)
        )?;
    }
    if report.lost_intervals > 0 {
        writeln!(
            out,
            "{} off a CPU ended in records the kernel dropped, and {} not counted.",
            plural(report.lost_intervals, "interval"),
            if report.lost_intervals == 1 {
                "is"
            } else {
                "are"
            }
        )?;
    }
    if report.sdk_wait_ns > 0 {
        writeln!(
            out,
            "microscope's SDK thread was off its CPU for {} more, waiting to restart traced calls.",
            seconds(report.sdk_wait_ns)
        )?;
    }

    Ok(())
}

pub(super) fn instrumentation(
    profile: &Profile,
    threads: Option<&ThreadSelection>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    for (_, problem) in profile.probe_problems() {
        writeln!(out, "{problem}.")?;
    }

    let (labels, zones): (Vec<_>, Vec<_>) = profile
        .zones()
        .into_iter()
        .filter(|zone| {
            threads.is_none_or(|selection| selection.matches_pid_tid(zone.pid, zone.tid))
        })
        .partition(|zone| zone.runtime);
    let names = ThreadNames::of(profile);

    let counts = profile.probe_counts();
    if counts.events > 0 || counts.lost() {
        program_instrumentation(profile, &names, &zones, counts, threads, limit, out)?;
    }

    runtime_labels(&names, labels, limit, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn program_instrumentation(
    profile: &Profile,
    names: &ThreadNames,
    zones: &[microscope_engine::profiler::ProfileZone],
    counts: microscope_engine::profiler::ProbeCounts,
    threads: Option<&ThreadSelection>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut sites: std::collections::BTreeMap<&str, (u64, u64, u64, u64)> =
        std::collections::BTreeMap::new();

    for zone in zones {
        let site = sites.entry(zone.name.as_str()).or_default();
        let length = u64::try_from(zone.end - zone.start).unwrap_or(0);
        site.0 += 1;
        site.1 += length;
        site.2 = site.2.max(length);
        site.3 += u64::from(zone.flags != 0);
    }

    writeln!(
        out,
        "Instrumentation: {}, in {} from {}.",
        plural(counts.events, "event"),
        plural(zones.len() as u64, "zone"),
        plural(sites.len() as u64, "site")
    )?;

    let lost = [
        (
            counts.overwritten,
            "overwritten before microscope read them",
        ),
        (counts.no_ring, "events had no ring buffer to go to"),
        (
            counts.interrupted,
            "events were dropped by a signal handler that interrupted a write",
        ),
        (counts.malformed, "records broke the probes ABI"),
    ];

    for (count, what) in lost.into_iter().filter(|(count, _)| *count > 0) {
        let what = if what.starts_with("overwritten") {
            format!("{} {what}", plural(count, "record"))
        } else {
            format!("{count} {what}")
        };

        writeln!(out, "  {what}; zones they cut short are flagged.")?;
    }

    let mut by_total: Vec<_> = sites.into_iter().collect();
    by_total.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
    writeln!(
        out,
        "  {:>8} {:>12} {:>12} {:>12} {:>7}  zone",
        "count", "total ms", "mean us", "max us", "flagged"
    )?;

    for (name, (count, total, longest, flagged)) in by_total.iter().take(20) {
        writeln!(
            out,
            "  {count:>8} {:>12.3} {:>12.3} {:>12.3} {flagged:>7}  {name}",
            *total as f64 / 1e6,
            *total as f64 / 1e3 / *count as f64,
            *longest as f64 / 1e3,
        )?;
    }

    messages(profile, names, threads, limit, out)?;
    thread_zones(names, zones, limit, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn runtime_labels(
    names: &ThreadNames,
    labels: Vec<microscope_engine::profiler::ProfileZone>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let empty_names = std::collections::BTreeMap::new();
    let rows = RuntimeLabel::collect_from_zones(&empty_names, labels);
    if rows.is_empty() {
        return Ok(());
    }

    let shown = rows.get(..limit).unwrap_or(&rows);
    let formatted: Vec<String> = shown
        .iter()
        .map(|row| format!("{}={}", row.key, row.value))
        .collect();
    let width = formatted
        .iter()
        .map(String::len)
        .max()
        .unwrap_or(0)
        .max("label".len());
    writeln!(out, "\nRuntime labels by thread: {}", rows.len())?;
    writeln!(
        out,
        "  {:>12} {:>8}  {:<width$}  thread",
        "total ms", "spans", "label"
    )?;
    for (row, text) in shown.iter().zip(&formatted) {
        writeln!(
            out,
            "  {:>12.3} {:>8}  {text:<width$}  {}",
            row.total_ns as f64 / 1e6,
            row.spans,
            names.thread(row.pid, row.tid),
        )?;
    }
    if rows.len() > limit {
        writeln!(out, "  and {} more; --limit shows more", rows.len() - limit)?;
    }

    Ok(())
}

struct ThreadNames {
    names: std::collections::HashMap<(u32, u32), String>,
    start: i64,
}

impl ThreadNames {
    fn of(profile: &Profile) -> Self {
        let names = profile
            .threads()
            .into_iter()
            .map(|thread| {
                let name = thread.name.unwrap_or_default();
                ((thread.pid, thread.tid), format!("{name} {}", thread.tid))
            })
            .collect();
        Self {
            names,
            start: profile.span().0,
        }
    }

    fn thread(&self, pid: u32, tid: u32) -> String {
        self.names
            .get(&(pid, tid))
            .cloned()
            .unwrap_or_else(|| tid.to_string())
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "times need no more precision than f64's"
    )]
    fn seconds(&self, time: i64) -> f64 {
        (time - self.start) as f64 / 1e9
    }
}

fn messages(
    profile: &Profile,
    names: &ThreadNames,
    threads: Option<&ThreadSelection>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut said: Vec<_> = profile
        .program_markers()
        .into_iter()
        .filter(|marker| {
            threads.is_none_or(|selection| selection.matches_pid_tid(marker.pid, marker.tid))
        })
        .collect();
    said.sort_by_key(|marker| marker.time);
    if !said.is_empty() {
        let shown = said.get(..limit).unwrap_or(&said);
        let rows: Vec<(String, &str)> = shown
            .iter()
            .map(|marker| (names.thread(marker.pid, marker.tid), marker.name.as_str()))
            .collect();
        let width = |column: &mut dyn Iterator<Item = usize>, heading: &str| {
            column.max().unwrap_or(0).max(heading.len())
        };
        let threads = width(&mut rows.iter().map(|row| row.0.len()), "thread");
        let sites = width(&mut rows.iter().map(|row| row.1.len()), "site");
        writeln!(out, "\nMessages: {}", said.len())?;
        writeln!(
            out,
            "  {:>10}  {:<threads$}  {:<7}  {:<sites$}  text",
            "time", "thread", "kind", "site"
        )?;
        for (marker, (thread, site)) in shown.iter().zip(&rows) {
            let kind = match marker.kind {
                MarkerKind::Frame => "frame",
                MarkerKind::Trigger => "trigger",
                _ => "message",
            };
            let line = format!(
                "  {:>8.3} s  {thread:<threads$}  {kind:<7}  {site:<sites$}  {}",
                names.seconds(marker.time),
                marker.text.as_deref().unwrap_or(""),
            );
            writeln!(out, "{}", line.trim_end())?;
        }
        if said.len() > limit {
            writeln!(out, "  and {} more; --limit shows more", said.len() - limit)?;
        }
    }

    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn thread_zones(
    names: &ThreadNames,
    zones: &[microscope_engine::profiler::ProfileZone],
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut sorted: Vec<_> = zones.iter().collect();
    sorted.sort_by_key(|zone| (zone.pid, zone.tid, zone.start, std::cmp::Reverse(zone.end)));
    let mut reached: Option<((u32, u32), i64)> = None;
    let outermost = sorted.into_iter().filter(|zone| {
        let thread = (zone.pid, zone.tid);
        let outer = !matches!(reached, Some((at, end)) if at == thread && zone.start < end);
        let end = match reached {
            Some((at, end)) if at == thread => end.max(zone.end),
            _ => zone.end,
        };
        reached = Some((thread, end));
        outer
    });

    let mut threads: std::collections::BTreeMap<(u32, u32), (i64, i64, u64, u64)> =
        std::collections::BTreeMap::new();
    for zone in outermost {
        let entry = threads
            .entry((zone.pid, zone.tid))
            .or_insert((i64::MAX, i64::MIN, 0, 0));
        entry.0 = entry.0.min(zone.start);
        entry.1 = entry.1.max(zone.end);
        entry.2 += u64::try_from(zone.end - zone.start).unwrap_or(0);
        entry.3 += 1;
    }
    if !threads.is_empty() {
        let mut threads: Vec<_> = threads.into_iter().collect();
        threads.sort_by_key(|&(at, (first, ..))| (first, at));
        writeln!(out, "\nZones by thread: {}", threads.len())?;
        writeln!(
            out,
            "  {:>10}  {:>10}  {:>10}  {:>6}  thread",
            "first", "last", "in zones", "zones"
        )?;
        for &((pid, tid), (first, last, inside, count)) in threads.iter().take(limit) {
            writeln!(
                out,
                "  {:>8.3} s  {:>8.3} s  {:>8.3} s  {count:>6}  {}",
                names.seconds(first),
                names.seconds(last),
                inside as f64 / 1e9,
                names.thread(pid, tid),
            )?;
        }
        if threads.len() > limit {
            writeln!(
                out,
                "  and {} more; --limit shows more",
                threads.len() - limit
            )?;
        }
    }

    Ok(())
}
