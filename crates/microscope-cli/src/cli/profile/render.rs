use anyhow::{Context, Result};
use microscope_engine::CodeRole;
use microscope_engine::profiler::{
    CommandIdentity, Costs, DEV_STACK_COPY, Keys, Profile, RunRecord, Source, StackView,
};

use super::super::format::plural;
use super::super::terminal::ColorChoice;
use super::args::{ProfileArgs, ProfileCommand, ReportArgs};
use super::record::symbolize_here;
use super::summary::{
    cost, display_program, off_cpu, pmu_diff_summary_with_runs, resolve_report_event, summary,
};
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

fn resolve_profile_file(args: &ReportArgs, run: Option<&str>) -> Result<std::path::PathBuf> {
    if let Some(file) = &args.file {
        return Ok(file.clone());
    }
    let requested = run.filter(|s| !s.is_empty());
    let run_dir = crate::telemetry_cli::local_run_dir(requested)?;
    let profile = run_dir.join("profile.usprof");
    anyhow::ensure!(
        profile.is_file(),
        "local run {} has no profile.usprof (was it recorded with --collect excluding profile?)",
        run_dir.display()
    );
    Ok(profile)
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
    let is_json = args.json;
    let quiet_stdout = is_json || args.pprof.is_some();
    anyhow::ensure!(
        !args.summary || args.syscall_log().is_some(),
        "--summary is a table of system calls: give --syscalls"
    );
    if args.base.is_some() || args.base_iteration.is_some() {
        anyhow::ensure!(
            args.work.is_some() == args.base_work.is_some(),
            "when comparing with --base or --base-iteration, pass both --work and --base-work to normalize per unit of work"
        );
    }
    if args.base.is_none() && args.base_iteration.is_some() {
        anyhow::ensure!(
            args.iteration.is_some(),
            "--base-iteration without --base compares two repetitions in the same file: also pass --iteration N"
        );
    }

    // A mistyped --set or --config fails here, whatever the report reads.
    if !args.settings.set.is_empty() || args.settings.config.is_some() {
        configured_syntax(args)?;
    }

    let read = {
        let _span = microscope_engine::span!("report read");
        Profile::read(file).with_context(|| format!("reading {}", file.display()))?
    };
    let mut profile = read.profile;
    let mut notes = Vec::new();

    if read.truncated {
        let msg = "The file was cut short; this is the part that was complete.";
        if quiet_stdout {
            notes.push(msg.to_owned());
        } else {
            writeln!(out, "{msg}")?;
        }
    }

    let symbolized = if quiet_stdout {
        symbolize_collecting_notes(&mut profile, &mut notes)
    } else {
        symbolize_here(&mut profile, out)?;
        true
    };

    let rewrites: Vec<microscope_engine::profiler::SymbolRewrite> = args
        .rewrite_symbol
        .iter()
        .map(|spec| microscope_engine::profiler::SymbolRewrite::parse(spec))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if !rewrites.is_empty() {
        profile = profile.with_rewritten_symbols(&rewrites);
    }

    if let Some(dest) = &args.pprof {
        return pprof_report(&profile, args, dest, out);
    }

    if is_json {
        return json_report(
            &profile,
            args,
            &rewrites,
            (read.truncated, symbolized),
            notes,
            out,
        );
    }

    if args.runs {
        return runs_report(&profile, out);
    }

    if let Some(text) = args.syscall_log() {
        return calls_report(&profile, args, text, color, out);
    }

    if let Some(symbol) = &args.disassemble {
        return disassemble_report(&profile, args, &rewrites, symbol, out);
    }

    if args.base.is_some() || args.base_iteration.is_some() || args.focus.is_some() {
        return selected_report(&profile, args, &rewrites, out);
    }
    let _span = microscope_engine::span!("report tables");
    ordinary_report(&profile, args, out)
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
    profile: &Profile,
    args: &ReportArgs,
    dest: &std::path::Path,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let threads = selected_threads(profile, args, false)?;
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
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

fn symbolize_collecting_notes(profile: &mut Profile, notes: &mut Vec<String>) -> bool {
    let _span = microscope_engine::span!("report symbolize");
    let mut all_ok = true;
    for module in profile.symbolize(&microscope_engine::DebugFileOptions::default()) {
        if let Err(why) = &module.source {
            all_ok = false;
            notes.push(format!(
                "{} could not be symbolized, so its addresses stay: {why}",
                module.module
            ));
        }
    }
    all_ok
}

struct BaseJsonProfile {
    profile: Profile,
    truncated: bool,
    symbolized: bool,
    notes: Vec<String>,
}

fn read_base_for_json(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    notes: &mut Vec<String>,
) -> Result<Option<BaseJsonProfile>> {
    args.base
        .as_ref()
        .map(|file| -> Result<BaseJsonProfile> {
            let read = {
                let _span = microscope_engine::span!("report read base");
                Profile::read(file).with_context(|| format!("reading {}", file.display()))?
            };
            let mut base_notes = Vec::new();
            if read.truncated {
                base_notes.push(
                    "The base file was cut short; this is the part that was complete.".to_owned(),
                );
            }
            let mut base = read.profile;
            let base_symbolized = symbolize_collecting_notes(&mut base, &mut base_notes);
            if !rewrites.is_empty() {
                base = base.with_rewritten_symbols(rewrites);
            }
            if base.setting("recorder") != profile.setting("recorder") {
                notes.push(
                    "The two profiles were not recorded by the same build of microscope."
                        .to_owned(),
                );
            }
            Ok(BaseJsonProfile {
                profile: base,
                truncated: read.truncated,
                symbolized: base_symbolized,
                notes: base_notes,
            })
        })
        .transpose()
}

#[expect(
    clippy::too_many_lines,
    reason = "resolves base profile, events, thread/iteration selections, and writes structured JSON"
)]
fn json_report(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    (truncated, symbolized): (bool, bool),
    mut notes: Vec<String>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base_loaded = read_base_for_json(profile, args, rewrites, &mut notes)?;
    let base_truncated = base_loaded.as_ref().is_some_and(|b| b.truncated);
    let base_symbolized = base_loaded.as_ref().is_none_or(|b| b.symbolized);
    let base_notes: Vec<String> = base_loaded
        .as_ref()
        .map(|b| b.notes.clone())
        .unwrap_or_default();
    let base = match base_loaded {
        Some(loaded) => Some(loaded.profile),
        None if args.base_iteration.is_some() => Some(profile.clone()),
        None => None,
    };

    let source = if args.waits {
        Source::Waits
    } else {
        Source::Samples
    };
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    let granularity = args.granularity(profile);
    let view = look(args.look.view());
    let keys = profile.keys(granularity);
    let current_run = selected_run_record(profile, args.iteration)?;
    let base_run = base
        .as_ref()
        .map(|b| selected_run_record(b, args.base_iteration))
        .transpose()?
        .flatten();
    let selection = select_threads(profile, args, false)?;
    let mut query = microscope_engine::profiler::Query {
        source,
        look: view,
        threads: selection.as_ref().map(|sel| sel.rows.clone()),
        event,
        ..microscope_engine::profiler::Query::default()
    };
    let costs_cell = std::cell::OnceCell::new();
    query.transforms = report::transforms(
        &keys,
        Some(&costs_cell),
        || keys.functions(&query),
        &args.reshapes.0,
        false,
        args.limit,
    )?;

    let base_keys = base.as_ref().map(|base| base.keys(granularity));
    let base_query = match (&base, &base_keys) {
        (Some(base), Some(base_keys)) => {
            let mut bq = microscope_engine::profiler::Query {
                source,
                look: view,
                threads: selected_threads(base, args, true)?,
                event: base_event,
                ..microscope_engine::profiler::Query::default()
            };
            let base_cell = std::cell::OnceCell::new();
            bq.transforms = report::transforms(
                base_keys,
                Some(&base_cell),
                || base_keys.functions(&bq),
                &args.reshapes.0,
                true,
                args.limit,
            )?;
            Some(bq)
        }
        _ => None,
    };
    let base_arg = match (&base, &base_keys, &base_query) {
        (Some(b), Some(bk), Some(bq)) => Some((b, display_program(b), bk, bq)),
        _ => None,
    };

    json::write_report(
        profile,
        display_program(profile),
        &keys,
        &query,
        base_arg,
        json::JsonOptions {
            limit: args.limit,
            metric: args.metric.map(Into::into),
            event,
            base_event,
            exact_symbols: args.exact_symbols,
            work: args.work,
            base_work: args.base_work,
            threads: selection.as_ref(),
            current_run: current_run.as_ref(),
            base_run: base_run.as_ref(),
            current: json::JsonSideMeta {
                truncated,
                symbolized,
                notes: &notes,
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
    profile: &Profile,
    args: &ReportArgs,
    filter: &str,
    color: ColorChoice,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let selection = select_threads(profile, args, false)?;
    if args.summary {
        anyhow::ensure!(
            filter.is_empty() && args.focus.is_none(),
            "--summary counts every call: a filter or --focus picks calls for the log"
        );
        return calls::summary(profile, selection.as_ref(), None, args.limit, out);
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
        selection.as_ref(),
        renderers.stdout(),
        out,
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the tree and the flat report, one after the other"
)]
pub(super) fn ordinary_report(
    profile: &Profile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let view = args.look.view();
    let recorded_events = profile.recorded_events();
    let selected_event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let selected_run = selected_run_record(profile, args.iteration)?;
    let selection = select_threads(profile, args, false)?;

    summary(
        profile,
        selected_event,
        selection.as_ref(),
        selected_run.as_ref(),
        args.limit,
        out,
    )?;

    let (source, total) = if args.waits {
        let waited = profile.task_waits().iter().map(|wait| wait.weight).sum();
        (Source::Waits, waited)
    } else if let Some(ev) = selected_event {
        (Source::Samples, profile.event_totals(ev).1)
    } else {
        (Source::Samples, profile.total_weight())
    };
    let scale = report::MetricScale::resolve_for_event_with_run(
        profile,
        source,
        args.metric.map(Into::into),
        selected_event,
        selected_run.as_ref(),
    )?;

    let visible_events: Vec<&microscope_engine::profiler::RecordedEventInfo> =
        recorded_events.iter().filter(|ev| !ev.helper).collect();
    if visible_events.len() > 1 {
        let thread_rows = selection.as_ref().map(|sel| sel.rows.as_slice());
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

    processes(profile, selection.as_ref(), args.limit, out)?;

    let granularity = args.granularity(profile);
    let keys = profile.keys(granularity);
    let threads = selection.as_ref().map(|sel| sel.rows.clone());
    let base_query = microscope_engine::profiler::Query {
        source,
        look: look(view),
        threads,
        event: selected_event,
        ..microscope_engine::profiler::Query::default()
    };
    let sample_costs = std::cell::OnceCell::new();
    let query = microscope_engine::profiler::Query {
        transforms: report::transforms(
            &keys,
            Some(&sample_costs),
            || keys.functions(&base_query),
            &args.reshapes.0,
            false,
            args.limit,
        )?,
        ..base_query
    };
    let total = selected_total(
        profile,
        &keys,
        &query,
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

        let mut costs = keys.functions(&query);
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

        let mut costs = keys.functions(&query);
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
        let thread_rows = selection.as_ref().map(|sel| sel.rows.as_slice());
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
        calls::summary(
            profile,
            selection.as_ref(),
            Some(preview_limit),
            preview_limit,
            out,
        )?;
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
    off_cpu(profile, selection.as_ref(), &mut bookkeeping)?;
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

const fn look(view: StackView) -> microscope_engine::profiler::Look {
    match view {
        StackView::Tasks => microscope_engine::profiler::Look::Tasks,
        StackView::Native => microscope_engine::profiler::Look::Native,
        StackView::Code => microscope_engine::profiler::Look::Code,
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

#[derive(Debug, Clone)]
pub(in crate::cli) struct ThreadSelection {
    pub(super) rows: Vec<u32>,
    pids: Option<Vec<u32>>,
    tids: Vec<u32>,
    matched_pids: Vec<u32>,
}

impl ThreadSelection {
    pub(super) fn matches_pid_tid(&self, pid: u32, tid: u32) -> bool {
        let pid_ok = self.pids.as_ref().is_none_or(|pids| pids.contains(&pid));
        let tid_ok = self.tids.is_empty() || self.tids.contains(&tid);
        pid_ok && tid_ok
    }

    pub(super) fn matches_process(&self, pid: u32) -> bool {
        self.tids.is_empty() && self.pids.as_ref().is_none_or(|pids| pids.contains(&pid))
    }

    pub(super) const fn has_tid_filter(&self) -> bool {
        !self.tids.is_empty()
    }

    pub(super) fn matches_selected_pid(&self, pid: u32) -> bool {
        self.matched_pids.contains(&pid)
    }
}

fn selected_run_record(profile: &Profile, iteration: Option<u32>) -> Result<Option<RunRecord>> {
    let Some(index) = iteration else {
        return Ok(None);
    };
    let records = profile.run_records().ok_or_else(|| {
        anyhow::anyhow!(
            "individual repetitions cannot be recovered from this older or single-run recording; \
             re-record with --repeat N using a current build of microscope"
        )
    })?;
    let record = records
        .into_iter()
        .find(|r| r.index == index)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "repetition {index} does not exist (recording has {} repetitions)",
                profile.run_records().map_or(0, |r| r.len())
            )
        })?;
    Ok(Some(record))
}

fn select_threads(
    profile: &Profile,
    args: &ReportArgs,
    base: bool,
) -> Result<Option<ThreadSelection>> {
    let iteration = if base {
        args.base_iteration
    } else {
        args.iteration
    };
    let iteration_threads =
        selected_run_record(profile, iteration)?.map(|record| record.thread_rows);

    let by_id = !base && (!args.pid.is_empty() || !args.tid.is_empty());
    if !by_id && args.command.is_none() && iteration_threads.is_none() {
        return Ok(None);
    }

    let capture = profile.capture();
    let command_pids = if let Some(text) = &args.command {
        let matched: Vec<u32> = (0..capture.processes.len())
            .filter_map(|idx| {
                let row = u32::try_from(idx).ok()?;
                profile
                    .command_identity(row)
                    .is_some_and(|command| command.text().contains(text))
                    .then(|| capture.process(row).pid)
            })
            .collect();
        if matched.is_empty() {
            anyhow::bail!(
                "no process's command line or recorded name contains {text:?}{}",
                if base { " in the --base profile" } else { "" }
            );
        }
        Some(matched)
    } else {
        None
    };

    let pids = match (command_pids, !base && !args.pid.is_empty()) {
        (Some(cmd), true) => Some(cmd.into_iter().filter(|p| args.pid.contains(p)).collect()),
        (Some(cmd), false) => Some(cmd),
        (None, true) => Some(args.pid.clone()),
        (None, false) => None,
    };
    let tids = if base { Vec::new() } else { args.tid.clone() };

    let mut rows = Vec::new();
    let mut matched_pids = Vec::new();
    for (idx, thread) in capture.threads.iter().enumerate() {
        let Ok(row) = u32::try_from(idx) else {
            continue;
        };
        let pid = capture.process(thread.process).pid;
        if pids.as_ref().is_none_or(|allowed| allowed.contains(&pid))
            && (tids.is_empty() || tids.contains(&thread.tid))
            && iteration_threads
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&row))
        {
            rows.push(row);
            if !matched_pids.contains(&pid) {
                matched_pids.push(pid);
            }
        }
    }

    anyhow::ensure!(
        !rows.is_empty(),
        "no thread of the profile is of the processes and threads selected"
    );

    Ok(Some(ThreadSelection {
        rows,
        pids,
        tids,
        matched_pids,
    }))
}

fn selected_threads(profile: &Profile, args: &ReportArgs, base: bool) -> Result<Option<Vec<u32>>> {
    Ok(select_threads(profile, args, base)?.map(|selection| selection.rows))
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

fn read_base_profile(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    out: &mut impl std::io::Write,
) -> Result<Option<Profile>> {
    args.base
        .as_ref()
        .map(|file| -> Result<Profile> {
            let read = {
                let _span = microscope_engine::span!("report read base");
                Profile::read(file).with_context(|| format!("reading {}", file.display()))?
            };
            if read.truncated {
                writeln!(
                    out,
                    "The base file was cut short; this is the part that was complete."
                )?;
            }
            let mut base = read.profile;
            symbolize_here(&mut base, out)?;
            if !rewrites.is_empty() {
                base = base.with_rewritten_symbols(rewrites);
            }
            if base.setting("recorder") != profile.setting("recorder") {
                writeln!(
                    out,
                    "The two profiles were not recorded by the same build of microscope, which may name some functions differently. Such a function shows as new in one profile and gone in the other."
                )?;
            }
            Ok(base)
        })
        .transpose()
}

pub(super) fn precision_for_event(
    profile: &Profile,
    source: Source,
    event: Option<u32>,
) -> Option<microscope_engine::profiler::SamplingPrecision> {
    if source == Source::Waits {
        return Some(microscope_engine::profiler::SamplingPrecision::Exact);
    }
    let key = match event {
        Some(index) if index > 0 => format!("precision {index}"),
        _ => "precision".to_owned(),
    };
    profile
        .setting(&key)
        .and_then(microscope_engine::profiler::SamplingPrecision::parse_setting)
}

/// The syntax [disassembly] syntax names, over the settings files a
/// session here reads.
fn configured_syntax(args: &ReportArgs) -> Result<microscope_engine::AssemblySyntax> {
    let start = std::env::current_dir().context("cannot read the working directory")?;
    let settings = super::super::config::Files::read(&start, &args.settings.user_file())
        .and_then(|files| files.with_overrides(&args.settings.set).settings(false))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(settings.config.disassembly.syntax.into())
}

#[expect(
    clippy::too_many_lines,
    reason = "resolves base profile, metrics, iteration selections, and renders disassembly diff"
)]
fn disassemble_report(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    symbol: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = read_base_profile(profile, args, rewrites, out)?;
    let source = if args.waits {
        Source::Waits
    } else {
        Source::Samples
    };
    let metric = args.metric.map(Into::into);
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    let current_run = selected_run_record(profile, args.iteration)?;
    let base_run = base
        .as_ref()
        .map(|b| selected_run_record(b, args.base_iteration))
        .transpose()?
        .flatten();
    let scale = report::MetricScale::resolve_for_event_with_run(
        profile,
        source,
        metric,
        event,
        current_run.as_ref(),
    )?;
    let base_scale = base
        .as_ref()
        .map(|base| {
            report::MetricScale::resolve_for_event_with_run(
                base,
                source,
                metric,
                base_event,
                base_run.as_ref(),
            )
            .context("resolving --metric for --base profile")
        })
        .transpose()?;
    if let (Some(base), Some(base_scale)) = (&base, &base_scale) {
        report::ensure_same_unit((profile, &scale), (base, base_scale))?;
    }
    let precision = precision_for_event(profile, source, event);
    let base_precision = base
        .as_ref()
        .and_then(|b| precision_for_event(b, source, base_event));
    let stalls = args.event.is_none();
    let syntax = configured_syntax(args)?;
    let query = microscope_engine::profiler::Query {
        source,
        look: look(args.look.view()),
        threads: selected_threads(profile, args, false)?,
        event,
        ..microscope_engine::profiler::Query::default()
    };
    let mut current = profile
        .disassemble_with_binaries(&query, symbol, syntax, stalls, &args.binaries)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    scale.scale_disassembly(&mut current);
    let base_sym = args.base_symbol.as_deref().unwrap_or(symbol);
    let mut base_code = base
        .as_ref()
        .map(|base| -> Result<microscope_engine::profiler::Disassembly> {
            let base_query = microscope_engine::profiler::Query {
                threads: selected_threads(base, args, true)?,
                event: base_event,
                ..query.clone()
            };
            base.disassemble_with_binaries(&base_query, base_sym, syntax, stalls, &args.binaries)
                .map_err(|error| anyhow::anyhow!("disassembling --base profile: {error}"))
        })
        .transpose()?;
    if let (Some(base_code), Some(base_scale)) = (base_code.as_mut(), base_scale.as_ref()) {
        base_scale.scale_disassembly(base_code);
    }
    if let Some(base) = base.as_ref() {
        pmu_diff_summary_with_runs(
            base,
            profile,
            base_run.as_ref(),
            current_run.as_ref(),
            args.metric,
            args.has_process_filter(),
            true,
            out,
        )?;
        if !args.waits {
            other_shared_events_hint(profile, base, event, out)?;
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
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = match read_base_profile(profile, args, rewrites, out)? {
        Some(b) => Some(b),
        None if args.base_iteration.is_some() => Some(profile.clone()),
        None => None,
    };
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    let current_run = selected_run_record(profile, args.iteration)?;
    let base_run = base
        .as_ref()
        .map(|b| selected_run_record(b, args.base_iteration))
        .transpose()?
        .flatten();
    if let Some(base) = base.as_ref() {
        pmu_diff_summary_with_runs(
            base,
            profile,
            base_run.as_ref(),
            current_run.as_ref(),
            args.metric,
            args.has_process_filter(),
            false,
            out,
        )?;
        if !args.waits {
            other_shared_events_hint(profile, base, event, out)?;
        }
    }
    report::write(
        profile,
        base.as_ref(),
        &report::Options {
            tree: args.tree,
            limit: args.limit,
            min_percent: args.min_percent,
            max_depth: args.max_depth,
            granularity: args.granularity(profile),
            source: if args.waits {
                Source::Waits
            } else {
                Source::Samples
            },
            look: look(args.look.view()),
            focus: args.focus.as_deref(),
            invert: args.invert,
            reshapes: &args.reshapes.0,
            threads: selected_threads(profile, args, false)?.as_deref(),
            base_threads: match &base {
                Some(base) => selected_threads(base, args, true)?,
                None => None,
            }
            .as_deref(),
            metric: args.metric.map(Into::into),
            event,
            base_event,
            normalize_symbols: !args.exact_symbols,
            work: args.work,
            base_work: args.base_work,
            current_run: current_run.as_ref(),
            base_run: base_run.as_ref(),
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
