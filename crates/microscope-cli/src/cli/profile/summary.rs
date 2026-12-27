use anyhow::Result;
use microscope_engine::profiler::{MarkerKind, Profile, Source};

use super::super::format::plural;
use super::args::MetricArg;
use super::record::{behind, should_show_ring_warning, without_a_counter, zero_samples_warning};
use super::render::{ThreadSelection, precision_for_event};
use super::report;

const FEWEST_JUDGED_SAMPLES: u64 = 50;
const LEAST_JUDGED_CPU: u64 = 50_000_000;

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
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
    } else if unit == "nanoseconds" && total < counted / 1000 * 995 {
        let sampled_pct = total as f64 * 100.0 / counted as f64;
        if profile.setting("kernel stacks") == Some("off") {
            writeln!(
                out,
                "Sampled {:.0}% of {} CPU time{}; the remaining {:.0}% is shown as [kernel, not sampled].",
                sampled_pct,
                seconds(counted),
                if paused { " while sampling was on" } else { "" },
                100.0 - sampled_pct,
            )?;
        } else {
            writeln!(
                out,
                "Sampled {:.0}% of {} CPU time{}. Totals are scaled up.",
                sampled_pct,
                seconds(counted),
                if paused { " while sampling was on" } else { "" }
            )?;
        }
        if profile.setting("kernel stacks") == Some("off")
            && total < counted / 2
            && !paused
            && lost == 0
        {
            writeln!(
                out,
                "Grant BPF capabilities (CAP_BPF, CAP_PERFMON) or record with --kernel-stacks \
                 to attribute kernel time to its calling user stack."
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

fn clean_unwalked_reason(why: &str) -> &str {
    let trimmed = why.trim_end_matches('.');
    for suffix in [
        " or record with --snapshots 10ms to read them as the program runs",
        ", or record with --snapshots 10ms",
        "; record with --snapshots 10ms",
        ", or pass --snapshots 10ms to read frames without privilege",
    ] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return stripped;
        }
    }
    trimmed
}

pub(super) fn recording_notes(profile: &Profile) -> Vec<String> {
    let settings = profile.settings();
    let unwalked = profile
        .setting("interpreted frames")
        .and_then(|value| value.strip_prefix("not walked: "))
        .map(clean_unwalked_reason)
        .map(|why| format!("Python and JavaScript functions are unnamed: {why}."));
    let mut notes = unwalked.into_iter().collect::<Vec<_>>();
    notes.extend(settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("debug information ")?;
        let reason = value.strip_prefix("incomplete: ")?;
        Some(format!(
            "{module}'s debug information is incomplete: {reason}."
        ))
    }));

    let v8_entries: Vec<(&str, &str)> = settings
        .iter()
        .filter_map(|(key, value)| {
            let module = key.strip_prefix("v8 runtime ")?;
            let reason = value.strip_prefix("unsupported: ")?;
            Some((module, reason))
        })
        .collect();
    let mut seen_v8 = std::collections::BTreeSet::new();
    for &(module, reason) in v8_entries
        .iter()
        .filter(|(module, _)| !module.starts_with("pid "))
        .chain(
            v8_entries
                .iter()
                .filter(|(module, _)| module.starts_with("pid ")),
        )
    {
        if seen_v8.insert(reason) {
            notes.push(format!(
                "{module}: JavaScript frames cannot be read: {reason}."
            ));
        }
    }

    let unkept = settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("image cache ")?;
        let (location, error) = value.split_once(": ").unwrap_or((value, "unknown"));
        Some((module, location, error))
    });
    notes.extend(
        crate::present::debug_information::unkept_notes(unkept, "recording")
            .into_iter()
            .map(|note| format!("{note}.")),
    );

    notes
}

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
        writeln!(
            out,
            "{program}: {sample_count} samples{method}, {}{runs_suffix}",
            weight(total)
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

pub(super) fn summary(
    profile: &Profile,
    selected_event: Option<u32>,
    threads: Option<&ThreadSelection>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let _span = microscope_engine::span!("report summary");
    let thread_rows = threads.map(|selection| selection.rows.as_slice());
    let (sample_count, total) = filtered_event_totals(profile, selected_event, thread_rows);
    let unit_owned = selected_event.map_or_else(
        || {
            profile
                .setting("weight")
                .unwrap_or("nanoseconds")
                .to_owned()
        },
        |ev| {
            profile
                .recorded_events()
                .into_iter()
                .find(|info| info.index == ev)
                .map_or_else(
                    || {
                        profile
                            .setting("weight")
                            .unwrap_or("nanoseconds")
                            .to_owned()
                    },
                    |info| info.unit,
                )
        },
    );
    let unit = unit_owned.as_str();
    let filtered = threads.is_some();
    write_summary_header(
        profile,
        sample_count,
        total,
        selected_event,
        unit,
        filtered,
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

    if !filtered {
        wrapper_exec_hint(profile, selected_event, total, unit, out)?;
        coverage(profile, sample_count, unit, lost, out)?;
    }
    let event = selected_event.unwrap_or(0);
    if let Some(starved) = without_a_counter(profile, event) {
        writeln!(out, "T{}.", &starved[1..])?;
    } else if !filtered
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
    pmu_summary(profile, unit, filtered, out)?;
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

#[expect(
    clippy::cast_precision_loss,
    reason = "GHz, IPC, miss rates, and TopDown percentages need no more precision than f64's"
)]
pub(super) fn pmu_summary(
    profile: &Profile,
    unit: &str,
    filtered: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    use microscope_engine::profiler::pmu_keys;

    let scope = if filtered { " (all processes)" } else { "" };
    let count_of = |key: &str| profile.setting(key).and_then(|v| v.parse::<u64>().ok());
    let pct_of = |key: &str| profile.setting(key).and_then(|v| v.parse::<f64>().ok());
    if let Some(cycles) = count_of(pmu_keys::CYCLES).filter(|&c| c > 0) {
        let instructions = count_of(pmu_keys::INSTRUCTIONS);
        let mut parts = Vec::new();
        if unit == "nanoseconds" {
            let cpu_ns = profile.counted().max(profile.sampled_cpu());
            if cpu_ns > 0 {
                let ghz = cycles as f64 / cpu_ns as f64;
                parts.push(format!("Effective clock: {ghz:.2} GHz"));
            }
        }
        if let Some(insns) = instructions {
            let ipc = insns as f64 / cycles as f64;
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
    }

    let mut detail = Vec::new();
    if let Some(bm) = count_of(pmu_keys::BRANCH_MISSES) {
        let bm_s = report::grouped(u128::from(bm));
        if let Some(br) = count_of(pmu_keys::BRANCHES).filter(|&b| b > 0) {
            let rate = bm as f64 * 100.0 / br as f64;
            detail.push(format!(
                "branch-misses: {bm_s} ({rate:.2}% of {} branches)",
                report::grouped(u128::from(br)),
            ));
        } else {
            detail.push(format!("branch-misses: {bm_s}"));
        }
    }
    if let Some(cm) = count_of(pmu_keys::CACHE_MISSES) {
        let cm_s = report::grouped(u128::from(cm));
        if let Some(cr) = count_of(pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0) {
            let rate = cm as f64 * 100.0 / cr as f64;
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

    if let (Some(ret), Some(bad), Some(fe), Some(be)) = (
        pct_of(pmu_keys::TOPDOWN_RETIRING),
        pct_of(pmu_keys::TOPDOWN_BAD_SPECULATION),
        pct_of(pmu_keys::TOPDOWN_FRONTEND_BOUND),
        pct_of(pmu_keys::TOPDOWN_BACKEND_BOUND),
    ) {
        let l2 = match (
            pct_of(pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            pct_of(pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
        ) {
            (Some(mem), Some(core)) => format!(" (Memory {mem:.1}%, Core {core:.1}%)"),
            _ => String::new(),
        };
        if let Some(smt) = pct_of(pmu_keys::TOPDOWN_SMT_CONTENTION).filter(|&s| s >= 0.05) {
            writeln!(
                out,
                "TopDown L1{scope}: Retiring {ret:.1}%, Bad Speculation {bad:.1}%, Frontend Bound {fe:.1}%, Backend Bound {be:.1}%{l2}, SMT Contention {smt:.1}%"
            )?;
        } else {
            writeln!(
                out,
                "TopDown L1{scope}: Retiring {ret:.1}%, Bad Speculation {bad:.1}%, Frontend Bound {fe:.1}%, Backend Bound {be:.1}%{l2}"
            )?;
        }
    } else if let Some(note) = profile.setting(pmu_keys::TOPDOWN_NOTE) {
        writeln!(out, "Note: {note}.")?;
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage, IPC, miss-rate, and TopDown deltas need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "renders cycles/instructions, branch/cache misses, TopDown L1, and clock shift notice together"
)]
pub(super) fn pmu_diff_summary(
    base: &Profile,
    current: &Profile,
    metric: Option<MetricArg>,
    filtered: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    use microscope_engine::profiler::pmu_keys;

    let scope = if filtered { " (all processes)" } else { "" };
    let parse = |p: &Profile, key: &str| p.setting(key).and_then(|v| v.parse::<u64>().ok());
    let parse_f64 = |p: &Profile, key: &str| p.setting(key).and_then(|v| v.parse::<f64>().ok());
    let pct_delta = |before: u64, after: u64| -> String {
        if before > 0 {
            format!(
                "{:+.1}%",
                (after as f64 - before as f64) * 100.0 / before as f64
            )
        } else {
            "n/a".to_owned()
        }
    };

    if let (Some(c0), Some(c1)) = (
        parse(base, pmu_keys::CYCLES),
        parse(current, pmu_keys::CYCLES),
    ) && c0 > 0
        && c1 > 0
    {
        let c_pct = (c1 as f64 - c0 as f64) * 100.0 / c0 as f64;
        let c0_s = report::grouped(u128::from(c0));
        let c1_s = report::grouped(u128::from(c1));
        if let (Some(i0), Some(i1)) = (
            parse(base, pmu_keys::INSTRUCTIONS),
            parse(current, pmu_keys::INSTRUCTIONS),
        ) {
            let i_delta = pct_delta(i0, i1);
            let ipc0 = i0 as f64 / c0 as f64;
            let ipc1 = i1 as f64 / c1 as f64;
            writeln!(
                out,
                "Hardware counters{scope}: {c0_s} \u{2192} {c1_s} cycles ({c_pct:+.1}%), {} \u{2192} {} instructions ({i_delta}), IPC {ipc0:.2} \u{2192} {ipc1:.2}",
                report::grouped(u128::from(i0)),
                report::grouped(u128::from(i1)),
            )?;
        } else {
            writeln!(
                out,
                "Hardware counters{scope}: {c0_s} \u{2192} {c1_s} cycles ({c_pct:+.1}%)"
            )?;
        }
    }

    let mut detail = Vec::new();
    if let (Some(bm0), Some(bm1)) = (
        parse(base, pmu_keys::BRANCH_MISSES),
        parse(current, pmu_keys::BRANCH_MISSES),
    ) {
        let delta = pct_delta(bm0, bm1);
        let bm0_s = report::grouped(u128::from(bm0));
        let bm1_s = report::grouped(u128::from(bm1));
        if let (Some(br0), Some(br1)) = (
            parse(base, pmu_keys::BRANCHES).filter(|&b| b > 0),
            parse(current, pmu_keys::BRANCHES).filter(|&b| b > 0),
        ) {
            let r0 = bm0 as f64 * 100.0 / br0 as f64;
            let r1 = bm1 as f64 * 100.0 / br1 as f64;
            detail.push(format!(
                "branch-misses: {r0:.2}% \u{2192} {r1:.2}% ({bm0_s} \u{2192} {bm1_s}, {delta})"
            ));
        } else {
            detail.push(format!("branch-misses: {bm0_s} \u{2192} {bm1_s} ({delta})"));
        }
    }
    if let (Some(cm0), Some(cm1)) = (
        parse(base, pmu_keys::CACHE_MISSES),
        parse(current, pmu_keys::CACHE_MISSES),
    ) {
        let delta = pct_delta(cm0, cm1);
        let cm0_s = report::grouped(u128::from(cm0));
        let cm1_s = report::grouped(u128::from(cm1));
        if let (Some(cr0), Some(cr1)) = (
            parse(base, pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0),
            parse(current, pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0),
        ) {
            let r0 = cm0 as f64 * 100.0 / cr0 as f64;
            let r1 = cm1 as f64 * 100.0 / cr1 as f64;
            detail.push(format!(
                "cache-misses: {r0:.2}% \u{2192} {r1:.2}% ({cm0_s} \u{2192} {cm1_s}, {delta})"
            ));
        } else {
            detail.push(format!("cache-misses: {cm0_s} \u{2192} {cm1_s} ({delta})"));
        }
    }
    if !detail.is_empty() {
        writeln!(out, "Hardware events{scope}: {}", detail.join(", "))?;
    }

    if let (Some(r0), Some(r1), Some(b0), Some(b1), Some(f0), Some(f1), Some(e0), Some(e1)) = (
        parse_f64(base, pmu_keys::TOPDOWN_RETIRING),
        parse_f64(current, pmu_keys::TOPDOWN_RETIRING),
        parse_f64(base, pmu_keys::TOPDOWN_BAD_SPECULATION),
        parse_f64(current, pmu_keys::TOPDOWN_BAD_SPECULATION),
        parse_f64(base, pmu_keys::TOPDOWN_FRONTEND_BOUND),
        parse_f64(current, pmu_keys::TOPDOWN_FRONTEND_BOUND),
        parse_f64(base, pmu_keys::TOPDOWN_BACKEND_BOUND),
        parse_f64(current, pmu_keys::TOPDOWN_BACKEND_BOUND),
    ) {
        let l2 = match (
            parse_f64(base, pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            parse_f64(current, pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            parse_f64(base, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
            parse_f64(current, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
        ) {
            (Some(m0), Some(m1), Some(c0), Some(c1)) => {
                format!(" (Memory {m0:.1}% \u{2192} {m1:.1}%, Core {c0:.1}% \u{2192} {c1:.1}%)")
            }
            _ => String::new(),
        };
        writeln!(
            out,
            "TopDown L1{scope}: Retiring {r0:.1}% \u{2192} {r1:.1}%, Bad Spec {b0:.1}% \u{2192} {b1:.1}%, Frontend {f0:.1}% \u{2192} {f1:.1}%, Backend {e0:.1}% \u{2192} {e1:.1}%{l2}"
        )?;
    }

    if let (Some(ghz0), Some(ghz1)) = (
        report::effective_clock_ghz(base),
        report::effective_clock_ghz(current),
    ) && ghz0 > 0.0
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
    if profile.setting("off-CPU") != Some("on") {
        return Ok(());
    }

    let (sdk, threads): (Vec<_>, Vec<_>) = profile
        .threads()
        .into_iter()
        .filter(|thread| {
            threads.is_none_or(|selection| selection.matches_pid_tid(thread.pid, thread.tid))
        })
        .partition(|thread| thread.name.as_deref() == Some(SDK_THREAD));
    let off =
        |thread: &microscope_engine::profiler::ProfileThread| thread.blocked + thread.preempted;
    let blocked = threads.iter().map(|thread| thread.blocked).sum::<u64>();
    let preempted = threads.iter().map(|thread| thread.preempted).sum::<u64>();
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let counted = threads.iter().filter(|thread| off(thread) > 0).count() as u64;
    let longest = threads
        .iter()
        .max_by_key(|thread| off(thread))
        .filter(|thread| off(thread) > 0)
        .map(|thread| {
            format!(
                "; longest: {} {}, {}",
                thread.name.as_deref().unwrap_or("thread"),
                thread.tid,
                seconds(off(thread))
            )
        })
        .unwrap_or_default();

    if blocked + preempted >= 1_000_000 {
        writeln!(
            out,
            "{} {} for {}{}: {} blocked, {} preempted{longest}.",
            plural(counted, "thread"),
            if counted == 1 {
                "was off its CPU"
            } else {
                "were off their CPUs"
            },
            seconds(blocked + preempted),
            if counted == 1 { "" } else { " between them" },
            seconds(blocked),
            seconds(preempted)
        )?;
    }
    let lost = profile.off_cpu_lost();
    if lost > 0 {
        writeln!(
            out,
            "{} off a CPU ended in records the kernel dropped, and {} not counted.",
            plural(lost, "interval"),
            if lost == 1 { "is" } else { "are" }
        )?;
    }
    let waited = sdk.iter().map(off).sum::<u64>();
    if waited > 0 {
        writeln!(
            out,
            "microscope's SDK thread was off its CPU for {} more, waiting to restart traced calls.",
            seconds(waited)
        )?;
    }

    Ok(())
}

const SDK_THREAD: &str = "microscope-sdk";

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

    runtime_labels(&names, &labels, limit, out)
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
    labels: &[microscope_engine::profiler::ProfileZone],
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut rows: std::collections::BTreeMap<(u32, u32, String), (u64, u64)> =
        std::collections::BTreeMap::new();
    for label in labels {
        let text = format!("{}={}", label.name, label.value.as_deref().unwrap_or(""));
        let row = rows.entry((label.pid, label.tid, text)).or_default();
        row.0 += u64::try_from(label.end - label.start).unwrap_or(0);
        row.1 += 1;
    }
    if rows.is_empty() {
        return Ok(());
    }

    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let shown = rows.get(..limit).unwrap_or(&rows);
    let width = shown
        .iter()
        .map(|((_, _, text), _)| text.len())
        .max()
        .unwrap_or(0)
        .max("label".len());
    writeln!(out, "\nRuntime labels by thread: {}", rows.len())?;
    writeln!(
        out,
        "  {:>12} {:>8}  {:<width$}  thread",
        "total ms", "spans", "label"
    )?;
    for ((pid, tid, text), (total, spans)) in shown {
        writeln!(
            out,
            "  {:>12.3} {spans:>8}  {text:<width$}  {}",
            *total as f64 / 1e6,
            names.thread(*pid, *tid),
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

#[cfg(test)]
mod tests {
    use microscope_engine::profiler::Profile;

    #[test]
    fn recording_notes_surfaces_and_deduplicates_unsupported_v8_layout_warnings() {
        let reason =
            "V8 11.3 has no layout in this build of microscope (supported: Node 22, 24, 26)";
        let profile = Profile::of_stacks("nanoseconds", &[]).with_settings(&[
            ("v8 runtime pid 4242", &format!("unsupported: {reason}")),
            (
                "v8 runtime /usr/bin/node",
                &format!("unsupported: {reason}"),
            ),
        ]);
        let notes = super::recording_notes(&profile);
        assert_eq!(
            notes,
            vec![format!(
                "/usr/bin/node: JavaScript frames cannot be read: {reason}."
            )]
        );
    }
}
