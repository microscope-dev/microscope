use std::collections::BTreeMap;
use std::io::Write;

use anyhow::Result;
use microscope_engine::profiler::Profile;
use microscope_engine::syscalls::fds::FdTable;
use microscope_engine::syscalls::{Abi, Errno, Filter, Losses, SyscallStats, TraceEvent};

use super::render::ThreadSelection;
use super::report;
use crate::cli::terminal::{Renderer, Role};
use crate::present::syscalls::summary::{self, Column};
use crate::present::syscalls::{self as present, Context, Kind, Tokens};

pub struct Lines<'a> {
    start: Option<u64>,
    fds: FdTable,
    filter: Option<Filter>,
    renderer: Renderer<'a>,
}

impl<'a> Lines<'a> {
    pub fn new(start: Option<u64>, filter: Option<Filter>, renderer: Renderer<'a>) -> Self {
        Self {
            start,
            fds: FdTable::default(),
            filter,
            renderer,
        }
    }

    pub fn line(&mut self, event: &TraceEvent, wanted: bool) -> Option<String> {
        let TraceEvent::Call(call) = event else {
            self.fds.apply(event);
            let shown = match (event, &self.filter) {
                (TraceEvent::Signal { signal, .. }, Some(filter)) => {
                    filter.signals.contains(signal)
                }
                _ => true,
            };

            let thread = match *event {
                TraceEvent::Signal { thread, .. } | TraceEvent::ThreadExit { thread, .. } => {
                    Some(thread.get())
                }
                TraceEvent::Exit { process, .. } => Some(process.get()),
                _ => None,
            };

            let tokens = present::other(event).filter(|_| wanted && shown)?;
            return Some(self.lead(event.time(), thread, &tokens));
        };

        let fds = &self.fds;
        let shown = wanted
            && self.filter.as_ref().is_none_or(|filter| {
                let paths = microscope_engine::syscalls::filter::paths(call);
                let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
                filter.shows(call, &paths, &|fd| {
                    fds.describe(call.process, fd)
                        .map(|description| description.text.to_string())
                })
            });

        let before = Context {
            fds: Some(&self.fds),
            before: true,
        };
        let mut tokens = shown.then(|| present::entry(call, before));
        self.fds.apply_call(call);
        let mut tokens = tokens.take()?;
        let after = Context {
            fds: Some(&self.fds),
            before: false,
        };
        tokens.0.extend(present::returned(call, after).0);
        if let Some(took) = call.duration() {
            tokens.push(Kind::Time, format!(" <{}>", present::duration(took)));
        }

        Some(self.lead(call.time(), Some(call.thread.get()), &tokens))
    }

    fn lead(&mut self, time: u64, thread: Option<u32>, tokens: &Tokens) -> String {
        let start = *self.start.get_or_insert(time);
        #[expect(clippy::cast_precision_loss, reason = "seconds to show")]
        let seconds = time.saturating_sub(start) as f64 / 1e9;
        let time = self.renderer.paint(Role::Muted, format!("{seconds:>11.6}"));
        let thread = thread.map_or_else(String::new, |thread| thread.to_string());
        let thread = self.renderer.paint(Role::Name, format!("{thread:>7}"));
        format!("{time} {thread} {}", self.paint(tokens))
    }

    fn paint(&self, tokens: &Tokens) -> String {
        tokens
            .0
            .iter()
            .map(|token| {
                let role = match token.kind {
                    Kind::Name | Kind::Pid => Some(Role::Name),
                    Kind::Number => Some(Role::Number),
                    Kind::String => Some(Role::String),
                    Kind::Constant => Some(Role::Type),
                    Kind::Fd | Kind::Path | Kind::Address => Some(Role::Metadata),
                    Kind::Error => Some(Role::Error),
                    Kind::Comment | Kind::Time => Some(Role::Muted),
                    Kind::Missing => Some(Role::Warning),
                    Kind::Punctuation | Kind::Text => None,
                };

                role.map_or_else(
                    || token.text.clone(),
                    |role| self.renderer.paint(role, &token.text).to_string(),
                )
            })
            .collect()
    }
}

fn none_kept(profile: &Profile) -> Option<String> {
    if profile.has_syscalls() {
        return None;
    }

    Some(profile.setting("syscalls not recorded").map_or_else(
        || "the recording kept no system calls; record them with --syscalls calls".to_owned(),
        |why| format!("the recording kept no system calls: {why}"),
    ))
}

pub fn log(
    profile: &Profile,
    filter: Option<Filter>,
    focus: Option<&str>,
    threads: Option<&ThreadSelection>,
    renderer: Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    if let Some(why) = none_kept(profile) {
        anyhow::bail!(why);
    }

    let syscalls = profile.syscalls();
    let (start, _) = profile.span();
    let mut lines = Lines::new(Some(start.cast_unsigned()), filter, renderer);
    let mut through: BTreeMap<u32, bool> = BTreeMap::new();
    for recorded in &syscalls.events {
        let thread_matches = threads.is_none_or(|selection| match &recorded.event {
            TraceEvent::Call(call) => {
                selection.matches_pid_tid(call.process.get(), call.thread.get())
            }
            TraceEvent::Signal {
                process, thread, ..
            }
            | TraceEvent::Exec {
                process, thread, ..
            }
            | TraceEvent::ThreadExit {
                process, thread, ..
            } => selection.matches_pid_tid(process.get(), thread.get()),
            TraceEvent::Spawn {
                parent,
                parent_thread,
                ..
            } => selection.matches_pid_tid(parent.get(), parent_thread.get()),
            TraceEvent::Exit { process, .. } => selection.matches_process(process.get()),
            TraceEvent::Descriptor { .. } | TraceEvent::Lost { .. } => false,
        });
        let wanted = thread_matches
            && match (focus, &recorded.event) {
                (Some(function), TraceEvent::Call(_)) => recorded.stack.is_some_and(|row| {
                    *through.entry(row).or_insert_with(|| {
                        profile
                            .syscall_stack(row)
                            .0
                            .iter()
                            .any(|name| name == function)
                    })
                }),
                (Some(_), _) => false,
                (None, _) => true,
            };

        if let Some(line) = lines.line(&recorded.event, wanted) {
            writeln!(out, "{line}")?;
        }
    }

    trace_notes(profile, syscalls.lost, out)
}

fn trace_notes(profile: &Profile, lost: Losses, out: &mut impl Write) -> Result<()> {
    if profile.setting("syscall engine") == Some("ptrace") {
        writeln!(
            out,
            "Traced with ptrace, which stops the program at each traced call: it ran slower than it would, and each call's time includes the stop."
        )?;
    }

    for (count, says) in [
        (
            lost.dropped,
            "records the kernel had no room for: some calls lack detail, and counts may be short",
        ),
        (
            lost.unseen,
            "calls never returned where the trace could see: they are not counted",
        ),
        (
            lost.capped,
            "calls were over the cap: counted, but not kept",
        ),
        (
            lost.overflowed,
            "calls came while the kernel's ring was full: counted, but not kept",
        ),
    ] {
        if count > 0 {
            writeln!(out, "{count} {says}.")?;
        }
    }

    Ok(())
}

fn errno_name(abi: Abi, number: u16) -> String {
    present::errno_for(abi, Errno(number)).0
}

pub(super) struct FilteredSyscalls {
    pub syscalls: microscope_data::analysis::RecordedSyscalls,
    pub per_call: BTreeMap<microscope_engine::syscalls::SyscallId, SyscallStats>,
    pub total_calls: u64,
    pub failed_calls: u64,
    pub total_ns: u64,
    pub per_process_only: bool,
}

impl FilteredSyscalls {
    pub(super) fn collect(profile: &Profile, threads: Option<&ThreadSelection>) -> Option<Self> {
        if !profile.has_syscalls() {
            return None;
        }
        let all_syscalls = profile.syscalls();
        let syscalls = threads.map_or_else(
            || all_syscalls.clone(),
            |selection| {
                all_syscalls
                    .filter_threads(|pid, tid| selection.matches_pid_tid(pid.get(), tid.get()))
            },
        );
        let per_process_only = per_process_only_for_selection(&all_syscalls, &syscalls, threads);
        let per_call = syscalls.stats().per_call();
        let total_calls = per_call.values().map(|stats| stats.calls).sum();
        let failed_calls = per_call.values().map(|stats| stats.errors).sum();
        let total_ns = per_call.values().map(|stats| stats.total_ns).sum();
        Some(Self {
            syscalls,
            per_call,
            total_calls,
            failed_calls,
            total_ns,
            per_process_only,
        })
    }
}

pub(super) fn syscall_display_name(id: microscope_engine::syscalls::SyscallId) -> String {
    let base = id.display_name();
    match id.abi {
        Abi::X86_64 | Abi::DarwinBsd => base.into_owned(),
        abi => format!("{base}@{}", abi.suffix()),
    }
}

fn per_process_only_for_selection(
    all: &microscope_data::analysis::RecordedSyscalls,
    filtered: &microscope_data::analysis::RecordedSyscalls,
    threads: Option<&ThreadSelection>,
) -> bool {
    let Some(selection) = threads.filter(|sel| sel.has_tid_filter()) else {
        return false;
    };
    if filtered
        .counted
        .by_call
        .values()
        .any(|stats| stats.calls > 0)
    {
        return false;
    }
    all.counted.by_call.iter().any(|(&(pid, tid, _), stats)| {
        tid.get() == 0 && stats.calls > 0 && selection.matches_selected_pid(pid.get())
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "renders syscall totals, per-process fallback notes, call table, and call-site table"
)]
pub fn summary(
    profile: &Profile,
    threads: Option<&ThreadSelection>,
    call_limit: Option<usize>,
    site_limit: usize,
    out: &mut impl Write,
) -> Result<()> {
    if let Some(why) = none_kept(profile) {
        anyhow::bail!(why);
    }

    let Some(filtered) = FilteredSyscalls::collect(profile, threads) else {
        return Ok(());
    };
    let FilteredSyscalls {
        syscalls,
        per_call: calls,
        total_calls: made,
        failed_calls: failed,
        per_process_only,
        ..
    } = filtered;
    let (start, end) = profile.span();
    let program = super::summary::display_program(profile);

    if per_process_only && made == 0 {
        writeln!(
            out,
            "{program}: syscall totals were recorded per-process (use --pid to view process totals)"
        )?;
        return trace_notes(profile, syscalls.lost, out);
    }

    writeln!(
        out,
        "{program}: {made} system calls, {failed} failed, over {:.3} s",
        end.saturating_sub(start) as f64 / 1e9
    )?;
    if per_process_only {
        writeln!(
            out,
            "Note: syscall totals were recorded per-process; counts above include only individually captured calls for the selected thread."
        )?;
    }

    trace_notes(profile, syscalls.lost, out)?;
    writeln!(out)?;
    if let Some(limit) = call_limit {
        let rows = calls
            .iter()
            .map(|(&id, stats)| (syscall_display_name(id), stats))
            .collect();
        for line in summary::labelled(rows, &Column::DEFAULT, "syscall", limit) {
            writeln!(out, "{line}")?;
        }
        if calls.len() > limit {
            let extra = calls.len() - limit;
            let noun = if extra == 1 {
                "system call"
            } else {
                "system calls"
            };
            writeln!(
                out,
                "and {extra} more {noun}, counted in the total; --syscalls --summary shows all",
            )?;
        }
    } else {
        for line in summary::table(&calls, &Column::DEFAULT) {
            writeln!(out, "{line}")?;
        }
    }

    let sites = profile.syscall_sites(&syscalls);
    if sites.is_empty() {
        return Ok(());
    }

    let columns = [
        Column::TimePercent,
        Column::TotalTime,
        Column::Calls,
        Column::Errors,
        Column::P99,
        Column::Name,
    ];

    let sampled_calls: u64 = sites.values().map(|stats| stats.calls).sum();
    writeln!(out)?;
    if made > 0 && sampled_calls < made {
        let sampled_label = report::grouped(u128::from(sampled_calls));
        let made_label = report::grouped(u128::from(made));
        if profile.setting("syscalls") == Some("counts") {
            let noun = if sampled_calls == 1 { "call" } else { "calls" };
            writeln!(
                out,
                "By call site ({sampled_label} slow or failed {noun} of {made_label}; --syscalls calls attributes every call):",
            )?;
        } else {
            writeln!(
                out,
                "By call site ({sampled_label} of {made_label} calls sampled):",
            )?;
        }
    } else {
        writeln!(out, "By call site:")?;
    }
    let rows = sites
        .iter()
        .map(|(site, stats)| (site.clone(), stats))
        .collect();
    for line in summary::labelled(rows, &columns, "site", site_limit) {
        writeln!(out, "{line}")?;
    }

    if sites.len() > site_limit {
        writeln!(
            out,
            "and {} more sites, counted in the total; --limit shows more",
            sites.len() - site_limit
        )?;
    }

    Ok(())
}

const BRIEF: usize = 3;

pub fn brief(profile: &Profile, out: &mut impl Write) -> Result<()> {
    if !profile.has_syscalls() {
        return Ok(());
    }

    let syscalls = profile.syscalls();
    let calls = syscalls.stats().per_call();
    let made: u64 = calls.values().map(|stats| stats.calls).sum();
    let failed: u64 = calls.values().map(|stats| stats.errors).sum();
    writeln!(out, "microscope: {made} system calls, {failed} failed")?;

    let named = |call: &microscope_engine::syscalls::SyscallId| call.display_name().into_owned();
    let mut busiest: Vec<_> = calls.iter().collect();
    busiest.sort_by_key(|(_, stats)| std::cmp::Reverse(stats.total_ns));
    if !busiest.is_empty() {
        let busiest: Vec<String> = busiest
            .iter()
            .take(BRIEF)
            .map(|(call, stats)| {
                let plural = if stats.calls == 1 { "" } else { "s" };
                format!(
                    "{} {} in {} call{plural}",
                    named(call),
                    present::duration(stats.total_ns),
                    stats.calls,
                )
            })
            .collect();
        writeln!(out, "  most time:  {}", busiest.join(", "))?;
    }

    let mut failing: Vec<(String, u64)> = calls
        .iter()
        .flat_map(|(call, stats)| {
            stats.errors_by_errno.iter().map(move |(&errno, &count)| {
                (
                    format!("{} {}", named(call), errno_name(call.abi, errno)),
                    count,
                )
            })
        })
        .collect();
    failing.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    if !failing.is_empty() {
        let failing: Vec<String> = failing
            .iter()
            .take(BRIEF)
            .map(|(what, count)| format!("{what} × {count}"))
            .collect();
        writeln!(out, "  failed:     {}", failing.join(", "))?;
    }

    let sites = profile.syscall_sites(&syscalls);
    let p99 = |stats: &SyscallStats| stats.quantile_ns(0.99).unwrap_or(stats.max_ns);
    let mut slowest: Vec<_> = sites
        .iter()
        .filter(|(site, stats)| site.as_str() != "no stack" && stats.timed > 0 && p99(stats) > 0)
        .collect();
    slowest.sort_by_key(|(_, stats)| std::cmp::Reverse(p99(stats)));
    if !slowest.is_empty() {
        let slowest: Vec<String> = slowest
            .iter()
            .take(BRIEF)
            .map(|(site, stats)| format!("{site} {} p99", present::duration(p99(stats))))
            .collect();
        writeln!(out, "  slowest:    {}", slowest.join(", "))?;
    }

    let mut notes = Vec::new();
    trace_notes(profile, syscalls.lost, &mut notes)?;
    for note in String::from_utf8_lossy(&notes).lines() {
        writeln!(out, "  {note}")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_name_dispatches_by_syscall_abi() {
        assert_eq!(errno_name(Abi::X86_64, 60), "ENOSTR");
        assert_eq!(errno_name(Abi::DarwinBsd, 60), "ETIMEDOUT");
    }
}
