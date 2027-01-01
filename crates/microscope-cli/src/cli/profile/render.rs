use anyhow::{Context, Result};
use microscope_engine::CodeRole;
use microscope_engine::profiler::{
    CommandIdentity, Costs, DEV_STACK_COPY, Keys, Profile, Source, StackView,
};

use super::super::format::plural;
use super::super::terminal::ColorChoice;
use super::args::{ProfileArgs, ProfileCommand, ReportArgs, VisualArg};
use super::load::{
    LoadOptions, PreparedProfile, PreparedSide, ThreadSelection, configured_syntax,
    precision_for_event, resolve_profile_file, validate_report_args,
};
use super::summary::{cost, display_program, off_cpu, pmu_diff_summary_with_runs, summary};
use super::{calls, json, report};

pub fn run_profile(args: &ProfileArgs, color: Option<ColorChoice>) -> std::process::ExitCode {
    if let Some(command) = &args.command {
        return match command {
            ProfileCommand::Symbolize(sym) => super::record::run_symbolize(sym),
            ProfileCommand::Fleet(fleet) => super::super::query::run_command(fleet),
        };
    }

    match resolve_profile_file(&args.report, args.run.as_deref()).and_then(|file| {
        render_report_file(
            &file,
            &args.report,
            color.unwrap_or_default(),
            &mut std::io::stdout().lock(),
        )
    }) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => super::super::failed(&error),
    }
}

#[cfg(test)]
pub(super) fn render_report(
    args: &ReportArgs,
    color: ColorChoice,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let file = args
        .file
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("expected a profile file"))?;
    render_report_file(file, args, color, out)
}

fn render_report_file(
    file: &std::path::Path,
    args: &ReportArgs,
    color: ColorChoice,
    out: &mut impl std::io::Write,
) -> Result<()> {
    validate_report_args(args)?;
    if let Some(visual_mode) = args.visual {
        crate::present::kitty::require_visual_terminal(visual_mode.as_str())?;
    }

    let options = if args.pprof.is_some() {
        LoadOptions::pprof()
    } else if args.json || args.visual.is_some() || args.selection_json {
        LoadOptions::full()
    } else if args.runs {
        LoadOptions::runs()
    } else if args.syscall_log().is_some() {
        LoadOptions::calls()
    } else if args.disassemble.is_some() {
        LoadOptions::disassemble()
    } else if args.base.is_some() || args.base_iteration.is_some() || args.focus.is_some() {
        LoadOptions::selected()
    } else {
        LoadOptions::ordinary()
    };

    let prepared = PreparedProfile::load(file, args, options)?;
    if args.selection_json {
        return super::visual::write_profile_selection_json(&prepared, args, out);
    }
    if let Some(visual_mode) = args.visual {
        match visual_mode {
            VisualArg::Inline => {
                if super::visual::try_render_inline(&prepared, args)? {
                    prepared.write_text_notes(out)?;
                    return Ok(());
                }
            }
            VisualArg::Interactive => {
                if super::visual::try_render_interactive(&prepared, args)? {
                    return Ok(());
                }
            }
        }
    }

    let quiet_stdout = args.json || args.pprof.is_some();
    if !quiet_stdout {
        prepared.write_text_notes(out)?;
    }

    if let Some(dest) = &args.pprof {
        return pprof_report(&prepared, dest, out);
    }

    if args.json {
        return json_report(&prepared, args, out);
    }

    if args.runs {
        return runs_report(prepared.head_profile(), out);
    }

    if let Some(text) = args.syscall_log() {
        return calls_report(&prepared, args, text, color, out);
    }

    if let Some(symbol) = &args.disassemble {
        return disassemble_report(&prepared, args, symbol, out);
    }

    if args.base.is_some() || args.base_iteration.is_some() || args.focus.is_some() {
        return selected_report(&prepared, args, out);
    }
    let _span = microscope_engine::span!("report tables");
    ordinary_report_prepared(&prepared, args, out)
}

fn runs_report(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let unit = report::event_unit(profile, Source::Samples, None);
    let Some(report) = super::diagnostics::RepetitionsReport::from_profile(profile, &unit) else {
        writeln!(
            out,
            "Single-run recording ({} samples, {}); record with --repeat N to inspect multiple repetitions.",
            profile.samples(),
            report::format_weight(profile.total_weight().into(), &unit, false)
        )?;
        return Ok(());
    };
    report.write_text(out)
}

fn pprof_report(
    prepared: &PreparedProfile,
    dest: &std::path::Path,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let profile = prepared.head_profile();
    let threads = prepared.threads().map(|sel| sel.rows.clone());
    let event = prepared.event();
    let (value_type, value_unit) = event
        .and_then(|idx| {
            profile
                .recorded_events()
                .into_iter()
                .find(|ev| ev.index == idx)
        })
        .map_or((None, None), |ev| {
            let value_type = if ev.unit == "nanoseconds" {
                "cpu".to_owned()
            } else {
                ev.name
            };
            (Some(value_type), Some(ev.unit))
        });

    let options = microscope_data::capture::pprof::Options {
        threads,
        event,
        value_type,
        value_unit,
    };

    if dest.as_os_str() == "-" {
        microscope_data::capture::pprof::write_gz(profile.capture(), &options, out)
            .context("writing pprof to stdout")?;
        return Ok(());
    }

    let file =
        std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let writer = std::io::BufWriter::new(file);
    microscope_data::capture::pprof::write_gz(profile.capture(), &options, writer)
        .with_context(|| format!("writing pprof to {}", dest.display()))?;
    eprintln!("microscope: wrote pprof profile to {}", dest.display());
    Ok(())
}

fn json_report(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let head = prepared.head();
    let keys = head.keys(prepared.granularity());
    let base_keys = prepared.base().map(|b| b.keys(prepared.granularity()));
    let base_arg = match (prepared.base(), &base_keys) {
        (Some(base), Some(bk)) => Some((
            base.profile(),
            display_program(base.profile()),
            bk,
            base.query(),
        )),
        _ => None,
    };
    let head_notes = prepared.head_json_notes();
    let base_notes = prepared.base_json_notes();
    let (base_truncated, base_symbolized) = prepared
        .base()
        .map_or((false, true), |b| (b.truncated, b.symbolized));

    json::write_report(
        head.profile(),
        display_program(head.profile()),
        &keys,
        prepared.head_query(),
        base_arg,
        json::JsonOptions {
            limit: args.limit,
            metric: args.metric.map(Into::into),
            event: prepared.event(),
            base_event: prepared.base_event(),
            exact_symbols: !prepared.normalize_symbols(),
            work: args.work,
            base_work: args.base_work,
            threads: prepared.threads(),
            current_run: head.run(),
            base_run: prepared.base().and_then(PreparedSide::run),
            current: json::JsonSideMeta {
                truncated: head.truncated,
                symbolized: head.symbolized,
                notes: &head_notes,
            },
            base: json::JsonSideMeta {
                truncated: base_truncated,
                symbolized: base_symbolized,
                notes: &base_notes,
            },
        },
        out,
    )
}

fn calls_report(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    filter: &str,
    color: ColorChoice,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let profile = prepared.head_profile();
    let selection = prepared.threads();
    if args.summary {
        anyhow::ensure!(
            filter.is_empty() && args.focus.is_none(),
            "--summary counts every call: a filter or --focus picks calls for the log"
        );
        return calls::summary(profile, selection, None, args.limit, out);
    }

    let expressions: Vec<String> = filter.split_whitespace().map(str::to_owned).collect();
    let filter = (!expressions.is_empty())
        .then(|| {
            microscope_engine::syscalls::Filter::parse(
                &expressions,
                &crate::present::syscalls::signal_named,
            )
        })
        .transpose()
        .map_err(|error| anyhow::anyhow!("--syscall-filter: {error}"))?;
    let renderers = super::super::Renderers::detect(color, false);
    calls::log(
        profile,
        filter,
        args.focus.as_deref(),
        selection,
        renderers.stdout(),
        out,
    )
}

#[cfg(test)]
pub(super) fn ordinary_report(
    profile: &Profile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let prepared =
        PreparedProfile::from_loaded(profile.clone(), None, args, LoadOptions::ordinary())?;
    ordinary_report_prepared(&prepared, args, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the tree and the flat report, one after the other"
)]
pub(super) fn ordinary_report_prepared(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let profile = prepared.head_profile();
    let recorded_events = profile.recorded_events();
    let selected_event = prepared.event();
    let selected_run = prepared.head().run();
    let selection = prepared.threads();
    let scale = prepared
        .head_scale()
        .context("missing metric scale for profile report")?;

    summary(
        profile,
        selected_event,
        selection,
        selected_run,
        args.limit,
        out,
    )?;

    let total = if prepared.source() == Source::Waits {
        profile.task_waits().iter().map(|wait| wait.weight).sum()
    } else if let Some(ev) = selected_event {
        profile.event_totals(ev).1
    } else {
        profile.total_weight()
    };

    let visible_events: Vec<&microscope_engine::profiler::RecordedEventInfo> =
        recorded_events.iter().filter(|ev| !ev.helper).collect();
    if visible_events.len() > 1 {
        let thread_rows = prepared.head().thread_rows();
        let listed: Vec<String> = visible_events
            .iter()
            .map(|ev| {
                let (count, _) =
                    super::summary::filtered_event_totals(profile, Some(ev.index), thread_rows);
                format!("{} ({count} samples)", ev.name)
            })
            .collect();
        let active_name = selected_event
            .and_then(|idx| recorded_events.iter().find(|e| e.index == idx))
            .map_or("primary", |e| e.name.as_str());
        writeln!(
            out,
            "Recorded events: {} — showing {active_name} (use --event <NAME> to select another).",
            listed.join(", ")
        )?;
    }

    processes(profile, selection, args.limit, out)?;

    let keys = prepared.head().keys(prepared.granularity());
    let query = prepared.head_query();
    let total = selected_total(
        profile,
        &keys,
        query,
        total,
        selected_event
            .and_then(|idx| recorded_events.iter().find(|e| e.index == idx))
            .map(|e| e.unit.as_str()),
        out,
    )?;
    if args.metric.is_some() {
        let qualifier = if scale.is_identity() {
            ""
        } else {
            ", scaled from time share × PMU total"
        };
        writeln!(
            out,
            "Metric: {} ({}{qualifier})",
            scale.unit,
            report::format_weight(scale.scale(total).into(), &scale.unit, false)
        )?;
    }

    let percent = |value: u64| {
        if total == 0 {
            0.0
        } else {
            value as f64 * 100.0 / total as f64
        }
    };

    writeln!(out)?;
    if args.tree {
        anyhow::ensure!(
            args.min_percent.is_finite() && (0.0..=100.0).contains(&args.min_percent),
            "--min-percent must be between 0 and 100"
        );
        let tree = keys.aggregate(&microscope_engine::profiler::Query {
            invert: args.invert,
            ..query.clone()
        });
        #[expect(
            clippy::indexing_slicing,
            reason = "a tree has one entry per node in each column"
        )]
        let tree: Vec<microscope_engine::profiler::CallNode> = (0..tree.len())
            .map(|node| microscope_engine::profiler::CallNode {
                parent: (tree.parent[node] != microscope_engine::profiler::NO_KEY)
                    .then_some(tree.parent[node] as usize),
                name: keys.exact_name(tree.key[node]),
                own: tree.own[node],
                total: tree.total[node],
            })
            .collect();

        let mut children: Vec<Vec<usize>> = vec![Vec::new(); tree.len()];
        let mut roots = Vec::new();
        for (index, node) in tree.iter().enumerate() {
            match node.parent.and_then(|parent| children.get_mut(parent)) {
                Some(siblings) => siblings.push(index),
                None => roots.push(index),
            }
        }

        let by_total = |nodes: &mut Vec<usize>| {
            nodes.sort_by_key(|&node| {
                (
                    std::cmp::Reverse(tree.get(node).map(|node| node.total)),
                    node,
                )
            });
        };

        for list in &mut children {
            by_total(list);
        }

        by_total(&mut roots);

        let mut pending: Vec<(usize, usize)> =
            roots.into_iter().rev().map(|root| (root, 0)).collect();

        while let Some((index, depth)) = pending.pop() {
            let Some(node) = tree.get(index) else {
                continue;
            };
            if percent(node.total) < args.min_percent {
                continue;
            }

            if args.metric.is_some() {
                if args.invert {
                    write!(
                        out,
                        "{:6.2}% {:>18}",
                        percent(node.total),
                        report::format_weight(scale.scale(node.total).into(), &scale.unit, false)
                    )?;
                } else {
                    write!(
                        out,
                        "{:6.2}% {:6.2}% {:>18} {:>18}",
                        percent(node.total),
                        percent(node.own),
                        report::format_weight(scale.scale(node.total).into(), &scale.unit, false),
                        report::format_weight(scale.scale(node.own).into(), &scale.unit, false),
                    )?;
                }
            } else if args.invert {
                write!(out, "{:6.2}%", percent(node.total))?;
            } else {
                write!(
                    out,
                    "{:6.2}% {:6.2}%",
                    percent(node.total),
                    percent(node.own)
                )?;
            }
            writeln!(out, "  {}{}", "  ".repeat(depth), node.name)?;
            if args.max_depth.is_none_or(|max| depth < max)
                && let Some(children) = children.get(index)
            {
                pending.extend(children.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    } else if args.metric.is_some() {
        writeln!(
            out,
            "{:>7} {:>7} {:>18} {:>18}  function",
            "own%", "total%", "own", "total"
        )?;

        let mut costs = keys.functions(query);
        let left_out = leave_out_runtime(&keys, &mut costs, args.look.view());
        for cost in costs.rows.iter().take(args.limit) {
            writeln!(
                out,
                "{:6.2}% {:6.2}% {:>18} {:>18}  {}",
                percent(cost.own),
                percent(cost.total),
                report::format_weight(scale.scale(cost.own).into(), &scale.unit, false),
                report::format_weight(scale.scale(cost.total).into(), &scale.unit, false),
                keys.exact_name(cost.key)
            )?;
        }
        write!(out, "{left_out}")?;
    } else {
        writeln!(out, "{:>7} {:>7}  function", "own", "total")?;

        let mut costs = keys.functions(query);
        let left_out = leave_out_runtime(&keys, &mut costs, args.look.view());
        for cost in costs.rows.iter().take(args.limit) {
            writeln!(
                out,
                "{:6.2}% {:6.2}%  {}",
                percent(cost.own),
                percent(cost.total),
                keys.exact_name(cost.key)
            )?;
        }
        write!(out, "{left_out}")?;
    }

    // When a multi-event recording is viewed without `--event`, also print a
    // compact per-event breakdown for every secondary event so one `report`
    // invocation surfaces all recorded hotspots immediately.
    if args.event.is_none() && !args.waits && visible_events.len() > 1 {
        let sub_limit = args.limit.min(10);
        let thread_rows = prepared.head().thread_rows();
        for ev in visible_events.iter().skip(1) {
            let (ev_samples, ev_weight) =
                super::summary::filtered_event_totals(profile, Some(ev.index), thread_rows);
            writeln!(out)?;
            writeln!(
                out,
                "Event: {} ({ev_samples} samples, {})",
                ev.name,
                report::format_weight(ev_weight.into(), &ev.unit, false)
            )?;
            if ev_samples == 0 || ev_weight == 0 {
                continue;
            }
            let ev_query = microscope_engine::profiler::Query {
                event: Some(ev.index),
                ..query.clone()
            };
            let mut ev_costs = keys.functions(&ev_query);
            leave_out_runtime(&keys, &mut ev_costs, args.look.view());
            let ev_total = ev_costs.weight.max(1);
            writeln!(out, "{:>7} {:>7}  function", "own", "total")?;
            for cost in ev_costs.rows.iter().take(sub_limit) {
                writeln!(
                    out,
                    "{:6.2}% {:6.2}%  {}",
                    cost.own as f64 * 100.0 / ev_total as f64,
                    cost.total as f64 * 100.0 / ev_total as f64,
                    keys.exact_name(cost.key)
                )?;
            }
        }
    }

    if profile.has_syscalls() {
        const INLINE_SYSCALL_LIMIT: usize = 5;
        let preview_limit = args.limit.min(INLINE_SYSCALL_LIMIT);
        writeln!(out)?;
        calls::summary(profile, selection, Some(preview_limit), preview_limit, out)?;
    }

    truncations(profile, out)?;

    let shared_aliases = microscope_engine::profiler::parse_symbol_aliases(profile.capture());
    if !shared_aliases.is_empty() {
        writeln!(out)?;
        writeln!(
            out,
            "Note: symbols marked `(= ...)` share identical machine code; samples cannot distinguish \
             which alias callers intended (cost is counted once, never split)."
        )?;
    }

    let mut bookkeeping = Vec::new();
    cost(profile, &mut bookkeeping)?;
    off_cpu(profile, selection, &mut bookkeeping)?;
    if !bookkeeping.is_empty() {
        writeln!(out)?;
        out.write_all(&bookkeeping)?;
    }
    Ok(())
}

/// Drops the functions of a runtime without time of their own, such as those
/// that start the program, and returns a line that says so.
fn leave_out_runtime(keys: &Keys<'_>, costs: &mut Costs, view: StackView) -> String {
    let every = costs.rows.len();
    if view != StackView::Native {
        let chosen = |key| matches!(keys.role(key), CodeRole::Ordinary | CodeRole::Library);
        costs.rows.retain(|cost| cost.own > 0 || chosen(cost.key));
    }

    match every - costs.rows.len() {
        0 => String::new(),
        count => format!(
            "Left out: {} of the runtime without own time; \
             `--stacks native` lists every function.\n",
            plural(count as u64, "function")
        ),
    }
}

fn truncations(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let truncations = json::TruncationCount::collect(profile);
    let mut limited = 0;
    let mut interpreted_ended = 0;
    let interpreted_label =
        microscope_data::capture::records::Truncation::InterpretedEnded.describe();
    if !truncations.is_empty() {
        writeln!(out)?;
        writeln!(out, "Stacks that end short of their outermost frame:")?;
        for entry in truncations {
            writeln!(out, "  {:>8}  {}", entry.count, entry.reason)?;
            if entry.reason == "kernel call chain limit" {
                limited = entry.count;
            } else if entry.reason == interpreted_label {
                interpreted_ended = entry.count;
            }
        }
    }

    if limited > 0 {
        writeln!(
            out,
            "{} went past the {} addresses the kernel's call chain holds.",
            plural(limited, "stack"),
            microscope_engine::profiler::CHAIN_LIMIT
        )?;
    }

    if let Some(mut warning) = super::summary::interpreted_truncation_warning(interpreted_ended) {
        warning[..1].make_ascii_uppercase();
        writeln!(out, "{warning}.")?;
    }

    let exhausted = profile.stack_copy_exhausted();
    let copied = profile
        .setting("stack bytes")
        .and_then(|bytes| bytes.parse::<u32>().ok());
    if let Some(copied) = copied
        && let Some(hint) = stack_copy_hint(exhausted, copied)
    {
        writeln!(out, "{hint}")?;
    }

    Ok(())
}

/// What to do about stacks the copy cut short: copy more while that gains much,
/// otherwise only frame pointers reach deeper.
pub(super) fn stack_copy_hint(exhausted: u64, copied: u32) -> Option<String> {
    if exhausted == 0 {
        return None;
    }
    let ran_out = format!(
        "{} ran out of copied stack ({copied} bytes)",
        plural(exhausted, "stack")
    );
    Some(if copied < DEV_STACK_COPY {
        format!(
            "{ran_out}; record with --set record.stack-bytes={} (or build with frame pointers, e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to see their outermost frames.",
            copied.saturating_mul(2).min(DEV_STACK_COPY)
        )
    } else {
        format!(
            "{ran_out}, the most perf copies; build with frame pointers (e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to unwind deeper stacks."
        )
    })
}

pub(super) fn selected_total(
    profile: &Profile,
    keys: &microscope_engine::profiler::Keys<'_>,
    query: &microscope_engine::profiler::Query,
    total: u64,
    event_unit: Option<&str>,
    out: &mut impl std::io::Write,
) -> Result<u64> {
    if query.threads.is_none() {
        return Ok(total);
    }

    let selected = keys.functions(query).weight;
    let unit = event_unit.unwrap_or_else(|| profile.setting("weight").unwrap_or("nanoseconds"));
    writeln!(out)?;
    writeln!(
        out,
        "Selected: {} of {}.",
        weight_text(unit, selected),
        weight_text(unit, total)
    )?;
    Ok(selected)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
pub(super) fn weight_text(unit: &str, value: u64) -> String {
    match unit {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => {
            let noun = unit.strip_suffix('s').unwrap_or(unit);
            if value == 1 {
                format!("1 {noun}")
            } else {
                format!("{} {noun}s", report::grouped(u128::from(value)))
            }
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages need no more precision than f64's"
)]
fn processes(
    profile: &Profile,
    threads: Option<&ThreadSelection>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    const WIDEST_COMMAND: usize = 100;
    let mut processes =
        std::collections::BTreeMap::<u32, (u32, u64, std::collections::BTreeSet<u32>)>::new();
    for thread in profile.threads().into_iter().filter(|thread| {
        thread.samples > 0
            && threads.is_none_or(|selection| selection.matches_pid_tid(thread.pid, thread.tid))
    }) {
        let process = processes
            .entry(thread.process)
            .or_insert_with(|| (thread.pid, 0, std::collections::BTreeSet::new()));
        process.1 += thread.weight;
        process.2.insert(thread.tid);
    }
    if processes.len() < 2 {
        return Ok(());
    }
    if profile
        .setting("runs")
        .and_then(|r| r.parse::<u32>().ok())
        .is_some_and(|r| r > 1)
    {
        let distinct_commands: std::collections::BTreeSet<_> = processes
            .keys()
            .map(|row| profile.command_identity(*row).map(CommandIdentity::text))
            .collect();
        if distinct_commands.len() <= 1 {
            return Ok(());
        }
    }

    let total: u64 = processes.values().map(|process| process.1).sum();
    let mut rows: Vec<_> = processes.into_iter().collect();
    rows.sort_by_key(|(row, (_, weight, _))| (std::cmp::Reverse(*weight), *row));

    writeln!(out)?;
    writeln!(out, "Processes:")?;
    writeln!(out, "{:>8} {:>7} {:>7}  command", "pid", "threads", "share")?;
    for (row, (pid, weight, threads)) in rows.iter().take(limit) {
        let command = match profile.command_identity(*row) {
            Some(CommandIdentity::Argv(command)) => command.to_owned(),
            Some(CommandIdentity::Comm(name)) => format!("[comm: {name}; argv not read]"),
            None => "[command line not read]".to_owned(),
        };
        let command = shortened(command, WIDEST_COMMAND);
        writeln!(
            out,
            "{pid:>8} {:>7} {:>6.2}%  {command}",
            threads.len(),
            *weight as f64 * 100.0 / total.max(1) as f64
        )?;
    }
    if rows.len() > limit {
        writeln!(
            out,
            "  and {} more",
            match rows.len() - limit {
                1 => "1 process".to_owned(),
                more => format!("{more} processes"),
            }
        )?;
    }
    Ok(())
}

fn shortened(command: String, widest: usize) -> String {
    if command.chars().count() <= widest {
        return command;
    }

    let program = command.split(' ').next().unwrap_or_default();
    let command = match program.rfind('/') {
        Some(slash) if slash > 0 => format!("…{}", &command[slash..]),
        _ => command,
    };
    match command.char_indices().nth(widest) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command,
    }
}

fn disassemble_report(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    symbol: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let profile = prepared.head_profile();
    let source = prepared.source();
    let event = prepared.event();
    let base_event = prepared.base_event();
    let scale = prepared
        .head_scale()
        .context("missing metric scale for disassembly")?;
    let precision = precision_for_event(profile, source, event);
    let base_precision = prepared
        .base_profile()
        .and_then(|b| precision_for_event(b, source, base_event));
    let stalls = args.event.is_none();
    let syntax = configured_syntax(args)?;

    let mut current = profile
        .disassemble_with_binaries(
            prepared.head_query(),
            symbol,
            syntax,
            stalls,
            &args.binaries,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    scale.scale_disassembly(&mut current);

    let base_sym = args.base_symbol.as_deref().unwrap_or(symbol);
    let mut base_code = prepared
        .base()
        .map(|base| -> Result<microscope_engine::profiler::Disassembly> {
            let base_query = prepared
                .base_query()
                .context("missing base query for disassembly")?;
            base.profile()
                .disassemble_with_binaries(base_query, base_sym, syntax, stalls, &args.binaries)
                .map_err(|error| anyhow::anyhow!("disassembling --base profile: {error}"))
        })
        .transpose()?;
    if let (Some(base_code), Some(base_scale)) = (base_code.as_mut(), prepared.base_scale()) {
        base_scale.scale_disassembly(base_code);
    }
    if let Some(base) = prepared.base() {
        pmu_diff_summary_with_runs(
            base.profile(),
            profile,
            base.run(),
            prepared.head().run(),
            args.metric,
            args.has_process_filter(),
            true,
            out,
        )?;
        if !args.waits {
            other_shared_events_hint(profile, base.profile(), event, out)?;
        }
    }
    report::write_disassembly(
        symbol,
        &current,
        base_code.as_ref(),
        &scale.unit,
        report::DisassemblyOptions {
            base_symbol: args.base_symbol.as_deref(),
            precision,
            base_precision,
            exact_ip_samples: profile.setting("exact ip samples"),
            limit: Some(args.limit),
            min_percent: args.min_percent,
        },
        out,
    )
}

fn selected_report(
    prepared: &PreparedProfile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let profile = prepared.head_profile();
    let event = prepared.event();
    if let Some(base) = prepared.base() {
        pmu_diff_summary_with_runs(
            base.profile(),
            profile,
            base.run(),
            prepared.head().run(),
            args.metric,
            args.has_process_filter(),
            false,
            out,
        )?;
        if !args.waits {
            other_shared_events_hint(profile, base.profile(), event, out)?;
        }
    }
    report::write(
        profile,
        prepared.base_profile(),
        &report::Options {
            tree: args.tree,
            limit: args.limit,
            min_percent: args.min_percent,
            max_depth: args.max_depth,
            granularity: prepared.granularity(),
            source: prepared.source(),
            look: prepared.look(),
            focus: args.focus.as_deref(),
            invert: args.invert,
            reshapes: &args.reshapes.0,
            threads: prepared.threads().map(|sel| sel.rows.as_slice()),
            base_threads: prepared.base_threads().map(|sel| sel.rows.as_slice()),
            metric: args.metric.map(Into::into),
            event,
            base_event: prepared.base_event(),
            normalize_symbols: prepared.normalize_symbols(),
            work: args.work,
            base_work: args.base_work,
            current_run: prepared.head().run(),
            base_run: prepared.base().and_then(PreparedSide::run),
        },
        out,
    )
}

fn other_shared_events_hint(
    profile: &Profile,
    base: &Profile,
    selected_event: Option<u32>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let current_events = profile.recorded_events();
    let base_events = base.recorded_events();
    let active_name = selected_event
        .and_then(|idx| current_events.iter().find(|e| e.index == idx))
        .map(|e| e.name.as_str());
    let other_shared: Vec<&str> = current_events
        .iter()
        .filter(|ev| !ev.helper)
        .filter(|ev| Some(ev.name.as_str()) != active_name)
        .filter(|ev| base_events.iter().any(|b| b.name == ev.name))
        .map(|ev| ev.name.as_str())
        .collect();
    if !other_shared.is_empty() {
        writeln!(
            out,
            "Other recorded events in both profiles: {} (pass --event <NAME> to diff).",
            other_shared.join(", ")
        )?;
    }
    Ok(())
}
