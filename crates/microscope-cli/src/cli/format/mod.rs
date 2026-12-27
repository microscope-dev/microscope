use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use microscope_engine::{
    Backtrace, Breakpoint, BreakpointLocation, Condition, ConditionOwner, ExitStatus, HitCondition,
    InvalidatedWatchpoint, LanguageException, LanguageExceptionKind, LineNumber, ManagedPlace,
    ModuleId, ModuleImage, StackSegment, StateSnapshot, StepKind, StopReason, TaskSnapshot,
    ThreadActivity, ThreadState, WatchScope, Watchpoint, WatchpointHit,
};

use super::commands::{COMMANDS, Command, CommandSpec, aliases};
use super::terminal::{Renderer, Role};
use super::value;
use crate::present::frames;

pub use crate::present::format::*;

const HEX_DUMP_BYTES_PER_LINE: usize = 16;

pub const fn task_ending(ending: microscope_engine::TaskEnding) -> &'static str {
    match ending {
        microscope_engine::TaskEnding::Finished => "finished",
        microscope_engine::TaskEnding::Cancelled => "was cancelled",
    }
}

pub fn help(
    aliases: &BTreeMap<String, String>,
    renderer: Renderer<'_>,
    shown: fn(Command) -> bool,
) -> String {
    let commands = || COMMANDS.iter().filter(|command| shown(command.command));
    let name_width = commands().map(|command| command.name.len()).max();
    let alias_width = commands().map(|command| alias_list(command).len()).max();
    let (name_width, alias_width) = (name_width.unwrap_or(0), alias_width.unwrap_or(0));
    let mut output = "commands:".to_owned();
    for command in commands() {
        let aliases = alias_list(command);
        let rendered_aliases = if aliases.is_empty() {
            String::new()
        } else {
            renderer.paint(Role::Alias, &aliases).to_string()
        };

        let _ = write!(
            output,
            "\n  {}{}  {rendered_aliases}{}  {}",
            renderer.paint(Role::Command, command.name),
            " ".repeat(name_width - command.name.len()),
            " ".repeat(alias_width - aliases.len()),
            command.summary
        );
    }

    if !aliases.is_empty() {
        let width = aliases.keys().map(String::len).max().unwrap_or(0);
        output.push_str("\n\naliases from the settings:");
        for (alias, expansion) in aliases {
            let _ = write!(
                output,
                "\n  {}  {expansion}",
                renderer.paint(Role::Alias, format_args!("{alias:<width$}"))
            );
        }
    }

    output.push_str("\n\nUse `help <command>` for aliases and usage.");
    output
}

fn alias_list(command: &CommandSpec) -> String {
    aliases(command).collect::<Vec<_>>().join(", ")
}

pub fn command_help(command: &CommandSpec, renderer: Renderer<'_>) -> String {
    let mut output = format!("  {}", command.summary);
    let aliases = alias_list(command);
    if !aliases.is_empty() {
        let _ = write!(
            output,
            "\n  {}: {}",
            renderer.paint(Role::Muted, "aliases"),
            renderer.paint(Role::Alias, aliases)
        );
    }

    if command.takes_arguments() {
        let _ = write!(
            output,
            "\n  {}: {}",
            renderer.paint(Role::Muted, "usage"),
            command.usage
        );
    }

    output
}

pub fn catchpoint(catchpoint: &microscope_engine::Catchpoint, renderer: Renderer<'_>) -> String {
    format!(
        "{} {}",
        renderer.paint(Role::Success, "catchpoint"),
        catchpoint_line(catchpoint, renderer)
    )
}

fn catchpoint_line(catchpoint: &microscope_engine::Catchpoint, renderer: Renderer<'_>) -> String {
    let mut names: Vec<String> = catchpoint
        .calls
        .iter()
        .map(|call| call.display_name().into_owned())
        .collect();
    names.dedup();

    let calls = if names.is_empty() {
        "every system call".to_owned()
    } else {
        names.join(", ")
    };

    let phase = match catchpoint.phase {
        microscope_engine::CatchPhase::Entry => "at entry",
        microscope_engine::CatchPhase::Exit => "at exit",
        microscope_engine::CatchPhase::Both => "at entry and exit",
    };

    let condition = catchpoint
        .condition
        .as_ref()
        .map(|condition| format!(", if {}", condition.expression().text()))
        .unwrap_or_default();

    format!(
        "{}: {} {phase}{condition}",
        renderer.paint(Role::Metadata, format!("c{}", catchpoint.id)),
        renderer.paint(Role::Name, calls)
    )
}

pub fn catchpoints(
    catchpoints: &[microscope_engine::Catchpoint],
    renderer: Renderer<'_>,
) -> String {
    if catchpoints.is_empty() {
        return renderer.paint(Role::Metadata, "no catchpoints").to_string();
    }

    catchpoints
        .iter()
        .map(|catchpoint| {
            format!(
                "{}, {}",
                catchpoint_line(catchpoint, renderer),
                plural(catchpoint.hit_count, "hit")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn deleted(what: &str, renderer: Renderer<'_>) -> String {
    format!("{} {what}", renderer.paint(Role::Success, "deleted"))
}

fn breakpoint_location(location: &BreakpointLocation, renderer: Renderer<'_>) -> String {
    match location {
        BreakpointLocation::Image(address) => {
            format!("image address {}", renderer.paint(Role::Metadata, address))
        }
        BreakpointLocation::Virtual(address) => {
            format!(
                "virtual address {}",
                renderer.paint(Role::Metadata, address)
            )
        }
        BreakpointLocation::Managed(managed) => match &managed.place {
            ManagedPlace::Line { path, line } => renderer
                .paint(Role::Metadata, renderer.location(Path::new(&**path), line))
                .to_string(),
            ManagedPlace::Function { name } => {
                format!("function {}", renderer.paint(Role::Name, name))
            }
        },
    }
}

fn hit_condition(
    condition: Option<HitCondition>,
    hit_count: u64,
    renderer: Renderer<'_>,
) -> Option<String> {
    let condition = condition?;
    let mut text = format!("stops at hits {}", renderer.paint(Role::Name, condition));
    if !condition.may_stop_after(hit_count) {
        text.push_str(" (no later hit can stop)");
    }

    Some(text)
}

fn caught_stop(stop: &microscope_engine::SyscallStop, renderer: Renderer<'_>) -> String {
    format!(
        "{} at {} {} {}",
        renderer.paint(Role::Current, "stopped"),
        catchpoint_ids(&stop.catchpoints, renderer),
        if stop.returned.is_some() {
            "as the call returned:"
        } else {
            "as the call began:"
        },
        renderer.paint(Role::Name, crate::present::syscalls::caught(stop))
    )
}

fn catchpoint_ids(ids: &[microscope_engine::CatchpointId], renderer: Renderer<'_>) -> String {
    let noun = if ids.len() == 1 {
        "catchpoint"
    } else {
        "catchpoints"
    };

    let ids: Vec<String> = ids
        .iter()
        .map(|id| renderer.paint(Role::Metadata, format!("c{id}")).to_string())
        .collect();
    format!("{noun} {}", ids.join(", "))
}

pub fn condition_owner(owner: ConditionOwner) -> String {
    match owner {
        ConditionOwner::Breakpoint(id) => format!("breakpoint {id}"),
        ConditionOwner::Watchpoint(id) => format!("watchpoint {id}"),
        ConditionOwner::Catchpoint(id) => format!("catchpoint {id}"),
    }
}

pub fn breakpoint(breakpoint: &Breakpoint, placed: &[Placed], renderer: Renderer<'_>) -> String {
    let heading = format!(
        "{} {} set",
        renderer.paint(
            Role::Success,
            if breakpoint.temporary {
                "temporary breakpoint"
            } else {
                "breakpoint"
            }
        ),
        renderer.paint(Role::Metadata, breakpoint.id),
    );

    let mut options = String::new();
    let stops = hit_condition(breakpoint.hit_condition, breakpoint.hit_count, renderer);

    match (stops, &breakpoint.condition) {
        (Some(stops), Some(condition)) => {
            let _ = write!(
                options,
                ", {stops} where {}",
                renderer.paint(Role::Value, condition)
            );
        }
        (Some(stops), None) => {
            let _ = write!(options, ", {stops}");
        }
        (None, Some(condition)) => {
            let _ = write!(
                options,
                ", stops where {}",
                renderer.paint(Role::Value, condition)
            );
        }
        (None, None) => {}
    }

    if let Some(message) = &breakpoint.log_message {
        let _ = write!(
            options,
            ", logs \"{}\"",
            renderer.paint(Role::Value, message)
        );
    }

    if let Some(pending) = crate::present::breakpoints::pending_message(breakpoint) {
        if placed.is_empty() {
            return format!(
                "{heading}, {}{options}",
                renderer.paint(Role::Warning, pending)
            );
        }
        let _ = write!(options, ", {}", renderer.paint(Role::Warning, pending));
    }

    if let [only] = placed {
        return format!("{heading} at {}{options}", self::placed(only, renderer));
    }

    let mut output = if placed.is_empty() {
        format!("{heading}, pending until a module with its code loads{options}")
    } else {
        format!("{heading} at {} locations{options}", placed.len())
    };

    for location in placed {
        let described = self::placed(location, renderer);

        if location.source.is_none() {
            let _ = write!(output, "\n  {described}");
        } else {
            let _ = write!(
                output,
                "\n  {}  {described}",
                breakpoint_address(&location.location, renderer)
            );
        }
    }

    output
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub location: BreakpointLocation,

    pub function: Option<Arc<str>>,
    pub source: Option<(Arc<PathBuf>, LineNumber)>,

    pub module: Option<Arc<PathBuf>>,
}

pub fn placed(placed: &Placed, renderer: Renderer<'_>) -> String {
    let mut output = match (&placed.function, &placed.source) {
        (Some(function), Some((path, line))) => format!(
            "{} at {}",
            renderer.paint(Role::Name, function),
            renderer.paint(Role::Metadata, renderer.location(path, line))
        ),
        (None, Some((path, line))) => renderer
            .paint(Role::Metadata, renderer.location(path, line))
            .to_string(),
        (Some(_), None) if matches!(placed.location, BreakpointLocation::Managed(_)) => {
            breakpoint_location(&placed.location, renderer)
        }
        (Some(function), None) => format!(
            "{} at {}",
            renderer.paint(Role::Name, function),
            breakpoint_address(&placed.location, renderer)
        ),
        (None, None) => breakpoint_location(&placed.location, renderer),
    };

    if let Some(module) = &placed.module {
        let name = module.file_name().map_or_else(
            || module.display().to_string(),
            |name| name.display().to_string(),
        );
        let _ = write!(output, " in {}", renderer.paint(Role::Name, name));
    }

    output
}

fn breakpoint_address(location: &BreakpointLocation, renderer: Renderer<'_>) -> String {
    match location {
        BreakpointLocation::Image(address) => renderer.paint(Role::Metadata, address).to_string(),
        BreakpointLocation::Virtual(address) => renderer.paint(Role::Metadata, address).to_string(),
        BreakpointLocation::Managed(_) => renderer.paint(Role::Metadata, "managed").to_string(),
    }
}

pub fn unbound_breakpoints(breakpoints: &[Breakpoint], renderer: Renderer<'_>) -> Option<String> {
    let unbound: Vec<&Breakpoint> = breakpoints
        .iter()
        .filter(|breakpoint| breakpoint.enabled && breakpoint.ready_locations().next().is_none())
        .collect();
    if unbound.is_empty() {
        return None;
    }

    let heading = if unbound.len() == 1 {
        "warning: 1 breakpoint never bound:"
    } else {
        "warning: breakpoints never bound:"
    };
    let mut output = format!("{}", renderer.paint(Role::Warning, heading));
    for breakpoint in unbound {
        let _ = write!(
            output,
            "\n  breakpoint {} ({})",
            renderer.paint(Role::Metadata, breakpoint.id),
            renderer.paint(Role::Name, &breakpoint.spec),
        );
        if let Some(pending) = crate::present::breakpoints::pending_message(breakpoint) {
            let _ = write!(output, ": {pending}");
        }
    }
    Some(output)
}

pub fn breakpoint_hit_condition(breakpoint: &Breakpoint, renderer: Renderer<'_>) -> String {
    format!(
        "{} {} {}, hit {} so far",
        renderer.paint(Role::Success, "breakpoint"),
        renderer.paint(Role::Metadata, breakpoint.id),
        hit_condition(breakpoint.hit_condition, breakpoint.hit_count, renderer)
            .unwrap_or_else(|| "stops at every hit".to_owned()),
        plural(breakpoint.hit_count, "time"),
    )
}

pub fn watchpoint_hit_condition(watchpoint: &Watchpoint, renderer: Renderer<'_>) -> String {
    format!(
        "{} {} {}, hit {} so far",
        renderer.paint(Role::Success, "watchpoint"),
        renderer.paint(Role::Metadata, watchpoint.id),
        hit_condition(watchpoint.hit_condition, watchpoint.hit_count, renderer)
            .unwrap_or_else(|| "stops at every hit".to_owned()),
        plural(watchpoint.hit_count, "time"),
    )
}

pub fn breakpoints(rows: &[(&Breakpoint, Vec<Placed>)], renderer: Renderer<'_>) -> String {
    if rows.is_empty() {
        return renderer.paint(Role::Metadata, "no breakpoints").to_string();
    }

    let (branch, last) = if renderer.unicode() {
        ("\u{251c} ", "\u{2514} ")
    } else {
        ("|- ", "`- ")
    };

    let mut table = Table::new(&["Id", "On", "Hits", "Where", "Options"], &[2]);
    for (breakpoint, placed) in rows {
        let place = match placed.as_slice() {
            [only] => self::placed(only, renderer),
            [] => renderer.paint(Role::Name, &breakpoint.spec).to_string(),
            several => format!(
                "{}, {} locations",
                renderer.paint(Role::Name, &breakpoint.spec),
                several.len()
            ),
        };

        let mut options = counted_options(
            breakpoint.hit_condition,
            breakpoint.hit_count,
            breakpoint.condition.as_ref(),
            renderer,
        );
        if let Some(message) = &breakpoint.log_message {
            options.push(format!("log \"{}\"", renderer.paint(Role::Value, message)));
        }

        if breakpoint.temporary {
            options.push("temporary".to_owned());
        }

        if let Some(pending) = crate::present::breakpoints::pending_message(breakpoint) {
            options.push(renderer.paint(Role::Warning, pending).to_string());
        } else if placed.is_empty() {
            options.push(renderer.paint(Role::Warning, "pending").to_string());
        }

        table.row(
            vec![
                renderer.paint(Role::Metadata, breakpoint.id).to_string(),
                enabled_mark(breakpoint.enabled, renderer),
                breakpoint.hit_count.to_string(),
                place,
                options.join("  "),
            ],
            if placed.len() > 1 {
                placed
                    .iter()
                    .enumerate()
                    .map(|(index, location)| {
                        format!(
                            "{}{}  {}",
                            if index + 1 == placed.len() {
                                last
                            } else {
                                branch
                            },
                            breakpoint_address(&location.location, renderer),
                            self::placed(location, renderer)
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            },
        );
    }

    table.render(3, renderer)
}

fn enabled_mark(enabled: bool, renderer: Renderer<'_>) -> String {
    match (enabled, renderer.unicode()) {
        (true, true) => renderer.paint(Role::Success, "\u{25cf}").to_string(),
        (true, false) => renderer.paint(Role::Success, "+").to_string(),
        (false, true) => renderer.paint(Role::Muted, "\u{25cb}").to_string(),
        (false, false) => renderer.paint(Role::Muted, "-").to_string(),
    }
}

fn counted_options(
    hit: Option<HitCondition>,
    hit_count: u64,
    condition: Option<&Condition>,
    renderer: Renderer<'_>,
) -> Vec<String> {
    let mut options = Vec::new();

    if let Some(hit) = hit {
        let mut text = format!("hits {}", renderer.paint(Role::Name, hit));
        if !hit.may_stop_after(hit_count) {
            text.push_str(" (no later hit can stop)");
        }

        options.push(text);
    }

    if let Some(condition) = condition {
        options.push(format!("if {}", renderer.paint(Role::Value, condition)));
    }

    options
}

struct Table {
    headings: Vec<String>,

    right: &'static [usize],
    rows: Vec<(Vec<String>, Vec<String>)>,
}

impl Table {
    fn new(headings: &[&str], right: &'static [usize]) -> Self {
        Self {
            headings: headings.iter().map(|&heading| heading.to_owned()).collect(),
            right,
            rows: Vec::new(),
        }
    }

    fn row(&mut self, cells: Vec<String>, beneath: Vec<String>) {
        self.rows.push((cells, beneath));
    }

    fn render(self, beneath: usize, renderer: Renderer<'_>) -> String {
        let columns = self.headings.len();

        let shown = if self.rows.iter().all(|(cells, _)| {
            columns
                .checked_sub(1)
                .and_then(|last| cells.get(last))
                .is_none_or(String::is_empty)
        }) {
            columns - 1
        } else {
            columns
        };

        let widths = (0..shown)
            .map(|column| {
                self.rows
                    .iter()
                    .filter_map(|(cells, _)| cells.get(column))
                    .map(|cell| visible_width(cell))
                    .chain(self.headings.get(column).map(String::len))
                    .max()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();

        let indent = widths
            .iter()
            .take(beneath)
            .map(|width| width + 2)
            .sum::<usize>();

        let line = |cells: &[String]| {
            let mut line = String::new();
            for (column, (cell, width)) in cells.iter().zip(&widths).enumerate() {
                let padding = " ".repeat(width - visible_width(cell));
                if column > 0 {
                    line.push_str("  ");
                }

                if self.right.contains(&column) {
                    line.push_str(&padding);
                    line.push_str(cell);
                } else {
                    line.push_str(cell);
                    if column + 1 < shown {
                        line.push_str(&padding);
                    }
                }
            }

            line.trim_end().to_owned()
        };

        let headings = self
            .headings
            .iter()
            .map(|heading| renderer.paint(Role::Muted, heading).to_string())
            .collect::<Vec<_>>();
        let mut lines = vec![line(&headings)];

        for (cells, under) in &self.rows {
            lines.push(line(cells));
            lines.extend(
                under
                    .iter()
                    .map(|text| format!("{}{text}", " ".repeat(indent))),
            );
        }

        lines.join("\n")
    }
}

fn visible_width(text: &str) -> usize {
    super::terminal::plain(text).chars().count()
}

fn watch_scope_suffix(scope: &WatchScope) -> String {
    match scope {
        WatchScope::Location | WatchScope::Static { .. } => String::new(),
        WatchScope::ThreadLocal { thread } => format!(" (thread {thread}'s instance)"),
        WatchScope::Frame { thread, activation } => {
            format!(" (frame {activation} of thread {thread})")
        }

        WatchScope::Task { task, activation } => {
            format!(" (frame {activation:#x} below the top of task {task}'s stack)")
        }
        WatchScope::Interpreted { thread, frame, .. } => {
            format!(" (interpreted frame {frame} of thread {thread})")
        }
    }
}

pub fn watchpoint_set(watchpoint: &Watchpoint, renderer: Renderer<'_>) -> String {
    let mut output = format!(
        "{} {} set on {}: {} at {} using {}{}",
        renderer.paint(Role::Success, "watchpoint"),
        renderer.paint(Role::Metadata, watchpoint.id),
        renderer.paint(Role::Name, watch_subject(watchpoint)),
        plural(watchpoint.byte_size, "byte"),
        renderer.paint(Role::Metadata, watchpoint.address),
        plural(watchpoint.coverage.len() as u64, "hardware slot"),
        watch_scope_suffix(&watchpoint.scope),
    );

    if let Some(condition) = &watchpoint.condition {
        let _ = write!(
            output,
            ", stops where {}",
            renderer.paint(Role::Value, condition)
        );
    }

    output
}

pub fn watchpoint_condition(watchpoint: &Watchpoint, renderer: Renderer<'_>) -> String {
    let id = renderer.paint(Role::Metadata, watchpoint.id);
    watchpoint.condition.as_ref().map_or_else(
        || format!("watchpoint {id} stops unconditionally"),
        |condition| {
            format!(
                "watchpoint {id} stops where {} holds",
                renderer.paint(Role::Value, condition)
            )
        },
    )
}

pub fn watchpoints(watchpoints: &[Watchpoint], renderer: Renderer<'_>) -> String {
    if watchpoints.is_empty() {
        return renderer.paint(Role::Metadata, "no watchpoints").to_string();
    }

    let mut table = Table::new(&["Id", "On", "Hits", "Watching", "Where", "Options"], &[2]);
    for watchpoint in watchpoints {
        let mut options = vec![watchpoint.access.to_string()];
        options.extend(counted_options(
            watchpoint.hit_condition,
            watchpoint.hit_count,
            watchpoint.condition.as_ref(),
            renderer,
        ));

        table.row(
            vec![
                renderer.paint(Role::Metadata, watchpoint.id).to_string(),
                enabled_mark(watchpoint.enabled, renderer),
                watchpoint.hit_count.to_string(),
                renderer
                    .paint(Role::Name, watch_subject(watchpoint))
                    .to_string(),
                format!(
                    "{} at {}{}",
                    plural(watchpoint.byte_size, "byte"),
                    renderer.paint(Role::Metadata, watchpoint.address),
                    watch_scope_suffix(&watchpoint.scope),
                ),
                options.join("  "),
            ],
            Vec::new(),
        );
    }

    table.render(3, renderer)
}

fn watchpoint_invalidations(
    invalidated: &[InvalidatedWatchpoint],
    renderer: Renderer<'_>,
) -> String {
    invalidated
        .iter()
        .map(|entry| {
            format!(
                "{} {} {}: {}",
                renderer.paint(Role::Warning, "deleted"),
                renderer.paint(
                    Role::Metadata,
                    format!("watchpoint {}", entry.watchpoint.id)
                ),
                renderer.paint(Role::Name, watch_subject(&entry.watchpoint)),
                invalidation_text(entry.reason)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn watchpoint_hits(
    hits: &[WatchpointHit],
    watchpoints: &[Watchpoint],
    image: Option<&ModuleImage>,
    first: &str,
    renderer: Renderer<'_>,
) -> String {
    hits.iter()
        .enumerate()
        .map(|(index, hit)| {
            let watchpoint = watchpoints
                .iter()
                .find(|watchpoint| watchpoint.id == hit.watchpoint);
            let type_info = watchpoint.and_then(|watchpoint| watchpoint.type_info.as_ref());
            let (old, new) = value::hit_values(hit, type_info, image);

            let thread = if index == 0 {
                first.to_owned()
            } else {
                format!(" in thread {}", renderer.paint(Role::Metadata, hit.thread))
            };

            format!(
                "{} by {}{}{thread}{}",
                renderer.paint(Role::Current, "stopped"),
                renderer.paint(Role::Metadata, format!("watchpoint {}", hit.watchpoint)),
                watchpoint.map_or_else(
                    || format!(" (hit {})", hit.hit_count),
                    |watchpoint| format!(
                        " ({}, hit {}) on {}",
                        watchpoint.access,
                        hit.hit_count,
                        renderer.paint(Role::Name, watch_subject(watchpoint))
                    )
                ),
                if hit.changed() {
                    format!("\n  old: {old}\n  new: {new}")
                } else {
                    format!("\n  value: {new} (unchanged)")
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn numbered_hits(
    noun: &str,
    hits: impl ExactSizeIterator<Item = (u64, u64)>,
    renderer: Renderer<'_>,
) -> String {
    let plural = if hits.len() == 1 { "" } else { "s" };
    let hits = hits
        .map(|(id, hit)| format!("{} (hit {hit})", renderer.paint(Role::Metadata, id)))
        .collect::<Vec<_>>()
        .join(", ");

    format!("{noun}{plural} {hits}")
}

pub fn language_exception(
    raised: &LanguageException,
    place: &str,
    renderer: Renderer<'_>,
) -> String {
    format!(
        "{} {}{place}:\n{}",
        renderer.paint(Role::Error, "stopped"),
        exception_kind(raised.kind),
        renderer.paint(Role::Error, &raised.message)
    )
}

fn exception_summary(raised: &LanguageException, renderer: Renderer<'_>) -> String {
    format!(
        "{} {}: {}",
        renderer.paint(Role::Error, "stopped"),
        exception_kind(raised.kind),
        renderer.paint(
            Role::Error,
            raised.message.lines().next().unwrap_or_default()
        )
    )
}

const fn exception_kind(kind: LanguageExceptionKind) -> &'static str {
    match kind {
        LanguageExceptionKind::Raised => "as an exception was raised",
        LanguageExceptionKind::Unhandled => "by an unhandled exception",
        LanguageExceptionKind::Fatal => "by a fatal runtime error",
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per stop reason")]
pub fn stop(reason: &StopReason, renderer: Renderer<'_>) -> String {
    let stopped = |role| renderer.paint(role, "stopped");

    match reason {
        StopReason::Attach => format!("{} after attaching", stopped(Role::Current)),
        StopReason::Entry => format!("{} at the program entry", stopped(Role::Current)),
        StopReason::Breakpoint { hits, .. } => format!(
            "{} at {}",
            stopped(Role::Current),
            numbered_hits(
                "breakpoint",
                hits.iter().map(|hit| (hit.breakpoint.get(), hit.hit_count)),
                renderer
            )
        ),
        StopReason::Watchpoint { hits } => format!(
            "{} by {}",
            stopped(Role::Current),
            numbered_hits(
                "watchpoint",
                hits.iter().map(|hit| (hit.watchpoint.get(), hit.hit_count)),
                renderer
            )
        ),
        StopReason::WatchpointInvalidated { invalidated } => {
            watchpoint_invalidations(invalidated, renderer)
        }
        StopReason::Syscall(stop) => caught_stop(stop, renderer),
        StopReason::WatchpointArmFailed {
            thread_id,
            description,
        } => format!(
            "{} new thread {} before it ran: watchpoints could not be armed: {description}",
            stopped(Role::Error),
            renderer.paint(Role::Metadata, thread_id)
        ),
        StopReason::Step { kind } => {
            format!("{} after {}", stopped(Role::Current), step_name(*kind))
        }
        StopReason::StepIncomplete { kind, description } => format!(
            "{} before the {} completed: {description}",
            stopped(Role::Warning),
            step_name(*kind)
        ),
        StopReason::TaskEnded { kind, task, ending } => format!(
            "{} as task {task} {}, after {}",
            stopped(Role::Current),
            task_ending(*ending),
            step_name(*kind)
        ),
        StopReason::FutureDropped { kind } => format!(
            "{} after {}, whose future was dropped,",
            stopped(Role::Current),
            step_name(*kind)
        ),
        StopReason::Pause => format!("inferior {}", renderer.paint(Role::Current, "paused")),
        StopReason::Jump => format!(
            "{} where the thread was moved to resume",
            stopped(Role::Current)
        ),
        StopReason::Assignment => format!(
            "{} where the thread assigned the variable",
            stopped(Role::Current)
        ),
        StopReason::Exception(info) => format!(
            "{} by {}",
            stopped(Role::Error),
            exception(&info.description, info.code, renderer)
        ),
        StopReason::LanguageException(raised) => exception_summary(raised, renderer),
        StopReason::RuntimeEvent { description } => format!(
            "{} at the runtime's report of an event it could not read: {description}",
            stopped(Role::Warning)
        ),
        StopReason::ProgramBreakpoint {
            address: Some(address),
        } => format!(
            "{} by the program's breakpoint instruction at {}",
            stopped(Role::Current),
            renderer.paint(Role::Metadata, address)
        ),
        StopReason::ProgramBreakpoint { address: None } => {
            format!(
                "{} at the program's debugger statement",
                stopped(Role::Current)
            )
        }
        StopReason::Exec { followed: true } => format!(
            "{} as the inferior executed a program",
            stopped(Role::Current)
        ),
        StopReason::Exec { followed: false } => format!(
            "inferior {} a program microscope cannot load",
            renderer.paint(Role::Warning, "executed")
        ),
        StopReason::ThreadExited { thread_id, status } => format!(
            "thread {} {}: {}",
            renderer.paint(Role::Metadata, thread_id),
            renderer.paint(Role::Warning, "exited"),
            match status {
                ExitStatus::Code(code) => format!("status {}", exit_code(*code, renderer)),
                ExitStatus::CodeWithRaw { code, raw } => format!(
                    "status {} (exit_group code {})",
                    exit_code(*code, renderer),
                    exit_code(*raw, renderer)
                ),
                ExitStatus::Terminated(info) => exception(&info.description, info.code, renderer),
            }
        ),
        StopReason::CoreDump { exception: None } => format!(
            "{} without a recorded signal",
            renderer.paint(Role::Warning, "dumped")
        ),
        StopReason::CoreDump {
            exception: Some(info),
        } => format!(
            "process {} by {}",
            renderer.paint(Role::Error, "terminated"),
            exception(&info.description, info.code, renderer)
        ),
        StopReason::Unclassifiable { description } => format!(
            "inferior {} for an unclassifiable reason: {description}",
            stopped(Role::Error)
        ),
        StopReason::Exited(ExitStatus::Code(code)) => format!(
            "inferior {} with status {}",
            renderer.paint(exit_role(*code), "exited"),
            exit_code(*code, renderer)
        ),
        StopReason::Exited(ExitStatus::CodeWithRaw { code, raw }) => format!(
            "inferior {} with status {} (exit_group code {})",
            renderer.paint(exit_role(*code), "exited"),
            exit_code(*code, renderer),
            exit_code(*raw, renderer)
        ),
        StopReason::Exited(ExitStatus::Terminated(info)) => format!(
            "inferior {} by {}",
            renderer.paint(Role::Error, "terminated"),
            exception(&info.description, info.code, renderer)
        ),
    }
}

const fn step_name(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Instruction => "instruction step",
        StepKind::OverInstruction => "instruction next",
        StepKind::IntoSource => "source step",
        StepKind::OverSource => "source next",
        StepKind::Out => "frame return",
        StepKind::Advance => "advance",
        StepKind::IntoNewTask => "new task step",
    }
}

const fn exit_role(code: i64) -> Role {
    if code == 0 {
        Role::Success
    } else {
        Role::Error
    }
}

fn exit_code(code: i64, renderer: Renderer<'_>) -> String {
    renderer.paint(exit_role(code), code).to_string()
}

pub fn threads(snapshot: &StateSnapshot, renderer: Renderer<'_>) -> String {
    snapshot
        .threads
        .iter()
        .map(|thread| {
            let marker = if snapshot.selected
                == Some(microscope_engine::ExecutionContext::Thread(thread.id))
            {
                renderer.paint(Role::Current, "*").to_string()
            } else {
                " ".to_owned()
            };

            let state = match &thread.state {
                ThreadState::Running => "running".to_owned(),
                ThreadState::Stopped {
                    reason: Some(reason),
                } => format!("stopped: {}", stop(reason, renderer)),
                ThreadState::Stopped { reason: None } => "stopped".to_owned(),
            };

            let name = thread
                .name
                .as_ref()
                .map(|name| {
                    format!(
                        " {}",
                        renderer.paint(Role::Name, format_args!("\"{name}\""))
                    )
                })
                .unwrap_or_default();
            let activity = match &thread.activity {
                Some(ThreadActivity::Task { task, stack }) => {
                    let place = match stack {
                        StackSegment::System => " on its runtime's stack",
                        StackSegment::Signal => " on its signal stack",
                        _ => "",
                    };

                    format!(
                        " — {}{place}",
                        renderer.paint(Role::Metadata, format_args!("[{}]", task.number))
                    )
                }
                Some(ThreadActivity::Idle) => " — idle".to_owned(),
                Some(ThreadActivity::Unknown(reason)) => format!(
                    " — {}",
                    renderer.paint(Role::Warning, format_args!("unknown: {reason}"))
                ),
                Some(ThreadActivity::Outside) | None => String::new(),
            };
            let mut labels = String::new();
            for label in thread.labels.iter() {
                let role = if label.value.is_ok() {
                    Role::Metadata
                } else {
                    Role::Warning
                };
                let _ = write!(
                    labels,
                    " {}",
                    renderer.paint(role, format_args!("[{label}]"))
                );
            }

            format!(
                "{marker} {}{name} {state}{labels}{activity}",
                renderer.paint(Role::Metadata, thread.id)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn task(task: &TaskSnapshot, place: &str, selected: bool, renderer: Renderer<'_>) -> String {
    task_with_prefix(task, place, selected, "", renderer)
}

pub fn task_with_prefix(
    task: &TaskSnapshot,
    place: &str,
    selected: bool,
    prefix: &str,
    renderer: Renderer<'_>,
) -> String {
    let marker = if selected {
        renderer.paint(Role::Current, "*").to_string()
    } else {
        " ".to_owned()
    };

    let detail = task
        .detail
        .as_deref()
        .map(|detail| format!(" — {detail}"))
        .unwrap_or_default();
    let thread = task
        .thread
        .map(|thread| format!(" (thread {})", renderer.paint(Role::Metadata, thread)))
        .unwrap_or_default();
    let labels = task_labels(task)
        .map(|labels| format!(" {}", renderer.paint(Role::Name, labels)))
        .unwrap_or_default();

    let number = format!("[{}]", task.id.number);
    let number = renderer.paint(Role::Metadata, &number);
    if task.stackless {
        let what = task.detail.as_deref().unwrap_or(task.noun);
        let place = if place.is_empty() {
            String::new()
        } else {
            format!(" — {place}")
        };
        return format!("{marker} {prefix}{number} {what}{place}{labels}{thread}");
    }

    format!("{marker} {prefix}{number} {place}{detail}{labels}{thread}")
}

fn task_callback(
    task: &TaskSnapshot,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> String {
    let Some(callback) = task.resume.as_ref() else {
        return String::new();
    };
    let Some(function) = callback.function.as_deref() else {
        return String::new();
    };
    let at = location_source(callback, images, renderer)
        .map(|source| format!(" at {}", renderer.paint(Role::Metadata, source)))
        .unwrap_or_default();
    format!("callback {}{at}", renderer.paint(Role::Name, function))
}

pub fn task_creation(
    task: &TaskSnapshot,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> Option<String> {
    let creation = task.creation.as_ref()?;
    let source = location_source(creation, images, renderer);

    let by = creation
        .function
        .as_ref()
        .map(|function| format!(" by {}", renderer.paint(Role::Name, function)));
    let at = source.map(|source| format!(" at {}", renderer.paint(Role::Metadata, source)));

    (by.is_some() || at.is_some()).then(|| {
        format!(
            "created{}{}",
            by.unwrap_or_default(),
            at.unwrap_or_default()
        )
    })
}

fn location_source(
    location: &microscope_engine::TaskLocation,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> Option<String> {
    location
        .source
        .as_ref()
        .and_then(|source| {
            let file = images.get(&location.module?)?.source_file(source.file)?;
            Some(renderer.location(&file.path, source.line))
        })
        .or_else(|| {
            location
                .recorded
                .as_ref()
                .map(|place| renderer.location(std::path::Path::new(&*place.path), place.line))
        })
}

pub fn task_place(
    task: &TaskSnapshot,
    trace: &microscope_engine::Result<Backtrace>,
    images: &BTreeMap<ModuleId, Arc<ModuleImage>>,
    renderer: Renderer<'_>,
) -> String {
    if task.stackless {
        return task_callback(task, images, renderer);
    }
    match trace {
        Ok(trace) => trace.user_frame().map_or_else(
            || {
                task_function(task, trace)
                    .or_else(|| {
                        trace
                            .frames
                            .iter()
                            .find(|frame| {
                                matches!(frame.kind, microscope_engine::FrameKind::Awaited { .. })
                            })
                            .map(|frame| elide_arguments(&frame_code(frame, images)))
                    })
                    .map_or_else(
                        || renderer.paint(Role::Metadata, "<runtime code>").to_string(),
                        |place| renderer.paint(Role::Name, place).to_string(),
                    )
            },
            |frame| {
                let name = renderer.paint(Role::Name, frames::code(frame));
                code::frame_source(frame, images, renderer).map_or_else(
                    || name.to_string(),
                    |source| format!("{name} at {}", renderer.paint(Role::Metadata, source)),
                )
            },
        ),
        Err(error) => renderer
            .paint(Role::Metadata, format_args!("<{error}>"))
            .to_string(),
    }
}

const MAX_GROUP_IDS: usize = 8;

pub fn task_group(noun: &str, place: &str, numbers: &[u64], renderer: Renderer<'_>) -> String {
    let mut listed = numbers
        .iter()
        .take(MAX_GROUP_IDS)
        .map(|number| renderer.paint(Role::Metadata, number).to_string())
        .collect::<Vec<_>>()
        .join(", ");

    let remaining = numbers.len().saturating_sub(MAX_GROUP_IDS);
    if remaining > 0 {
        let _ = write!(
            listed,
            ", {}",
            renderer.paint(Role::Metadata, format_args!("... (+{remaining} more)"))
        );
    }

    format!(
        "{} in {place}: {listed}",
        plural(numbers.len() as u64, noun)
    )
}

mod code;
mod views;

pub use code::*;
pub use views::*;

#[cfg(test)]
mod tests;
