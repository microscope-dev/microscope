use std::collections::BTreeMap;
use std::sync::Arc;

use microscope_engine::ExitStatus;

use super::super::terminal::{Renderer, Role};
use super::{exit_code, exit_role, stop};
use crate::present::format::exception;

pub fn view_explanation(
    expression: &str,
    explanation: &microscope_engine::ViewExplanation,
    renderer: Renderer<'_>,
) -> String {
    let type_name = explanation
        .type_info
        .as_ref()
        .map_or("<unknown type>", |info| &info.name);

    let mut lines = vec![format!(
        "`{expression}` has type {}",
        renderer.paint(Role::Type, type_name)
    )];

    match &explanation.presentation {
        Some(presentation) if presentation.shape == microscope_engine::PresentedShape::Raw => {
            lines.push(format!(
                "{} binds, but shows the value as stored: {}",
                presentation.view,
                presentation
                    .problem
                    .as_ref()
                    .map_or_else(|| "it failed".to_owned(), ToString::to_string)
            ));
        }
        Some(presentation) => {
            lines.push(format!("presented by {}", presentation.view));
            lines.push(format!(
                "as {}",
                renderer.paint(Role::Value, &presentation.summary)
            ));
            if let Some(problem) = &presentation.problem {
                lines.push(format!("the summary stopped short: {problem}"));
            }
        }
        None if !explanation.enabled => lines
            .push("views are off, so it shows as stored; `set views on` turns them on".to_owned()),
        None if explanation.candidates.is_empty() => {
            lines.push("no view's pattern matches the type, so it shows as stored".to_owned());
        }
        None => lines.push("no view binds, so it shows as stored".to_owned()),
    }

    if !explanation.candidates.is_empty() {
        lines.push("views tried, in order:".to_owned());
        lines.extend(candidate_lines(&explanation.candidates, "  "));
    }

    lines.extend(drawing_lines(&explanation.visualizers, ""));

    lines.join("\n")
}

fn drawing_lines(drawings: &[microscope_engine::VisualizerBinding], indent: &str) -> Vec<String> {
    if drawings.is_empty() {
        return Vec::new();
    }

    let mut lines = vec![format!("{indent}drawings, which only the web page draws:")];
    lines.extend(drawings.iter().map(|drawing| {
        drawing.rejection.as_ref().map_or_else(
            || {
                format!(
                    "{indent}  {}({}) by {}, with the renderer from {}",
                    drawing.name,
                    drawing
                        .inputs
                        .iter()
                        .map(AsRef::as_ref)
                        .collect::<Vec<&str>>()
                        .join(", "),
                    drawing.view,
                    drawing.origin.as_deref().unwrap_or("nowhere"),
                )
            },
            |rejection| {
                format!(
                    "{indent}  {} by {}, line {}: {rejection}",
                    drawing.name, drawing.view, drawing.line
                )
            },
        )
    }));
    lines
}

fn candidate_lines<'a>(
    candidates: &'a [microscope_engine::ViewCandidate],
    indent: &'a str,
) -> impl Iterator<Item = String> + 'a {
    candidates.iter().map(move |candidate| {
        format!(
            "{indent}{}: {}",
            candidate.view,
            candidate.rejection.as_deref().unwrap_or("binds")
        )
    })
}

pub fn type_views(
    name: &str,
    types: &[microscope_engine::TypeViews],
    renderer: Renderer<'_>,
) -> String {
    if types.is_empty() {
        return format!("no type is named `{name}`");
    }

    let mut lines = Vec::new();

    for views in types {
        lines.push(format!(
            "{} in {}",
            renderer.paint(Role::Type, &views.type_info.name),
            renderer.paint(Role::Metadata, views.module.display())
        ));

        if let Some(problem) = view_type_problem(&views.type_info.kind) {
            lines.push(format!(
                "  {problem}; binding errors below are not a layout verdict"
            ));
        }

        match views.presented_by() {
            Some(view) => lines.push(format!("  presented by {view}")),
            None if views.extended_by().is_some() => {
                lines.push("  no view presents it; an `extend` binds".to_owned());
            }
            None if views.candidates.is_empty() => {
                lines.push("  no view's pattern matches it".to_owned());
            }
            None => lines.push("  no view binds".to_owned()),
        }

        if !views.candidates.is_empty() {
            lines.push("  views tried, in order:".to_owned());
            lines.extend(candidate_lines(&views.candidates, "    "));
        }

        lines.extend(drawing_lines(&views.visualizers, "  "));
    }

    lines.join("\n")
}

const fn view_type_problem(kind: &microscope_engine::TypeKind) -> Option<&'static str> {
    use microscope_engine::TypeKind;
    match kind {
        TypeKind::Record {
            incomplete: true, ..
        }
        | TypeKind::Union {
            incomplete: true, ..
        }
        | TypeKind::Variant {
            incomplete: true, ..
        }
        | TypeKind::Named { target: None, .. } => Some("incomplete debug type"),
        TypeKind::Opaque { .. } => Some("unsupported type representation"),
        _ => None,
    }
}

fn bound_type_lines(
    types: Vec<(
        &microscope_engine::TypeViews,
        &Arc<microscope_engine::ViewName>,
    )>,
    renderer: Renderer<'_>,
    lines: &mut Vec<String>,
) {
    let mut groups = BTreeMap::<String, Vec<&microscope_engine::TypeViews>>::new();
    for (views, view) in types {
        groups.entry(view.to_string()).or_default().push(views);
    }
    for (view, types) in groups {
        #[expect(
            clippy::indexing_slicing,
            reason = "each group holds the type that made it"
        )]
        let example = renderer.paint(Role::Type, &types[0].type_info.name);
        if types.len() == 1 {
            lines.push(format!("  {example} by {view}"));
        } else {
            lines.push(format!(
                "  {} types by {view}; example: {example}",
                types.len()
            ));
        }
    }
}

pub(super) fn view_cause(rejection: &str, name: &str) -> String {
    let mut cause = rejection.replace(&format!("`{name}`"), "`<type>`");
    for (start, end) in [("its type is `", "`"), ("record type '", "' has no member")] {
        if let Some((prefix, rest)) = cause.split_once(start)
            && let Some((_, suffix)) = rest.rsplit_once(end)
        {
            cause = format!("{prefix}{start}<type>{end}{suffix}");
        }
    }
    if let Some((prefix, suffix)) = cause.split_once("cannot be converted to")
        && let Some(type_start) = prefix.rfind(": `")
    {
        cause = format!(
            "{}: `<type>` cannot be converted to{suffix}",
            &prefix[..type_start]
        );
    }
    cause
}

fn refused_type_lines(
    check: &microscope_engine::ViewCheck,
    renderer: Renderer<'_>,
    lines: &mut Vec<String>,
) -> bool {
    let mut failed = false;
    let refused = check
        .types
        .iter()
        .filter(|views| views.presented_by().is_none() && views.extended_by().is_none())
        .collect::<Vec<_>>();

    if !refused.is_empty() {
        lines.push("not presented, though views match them:".to_owned());
        let mut groups = BTreeMap::<(u8, String), Vec<&microscope_engine::TypeViews>>::new();
        for views in refused {
            let category = match view_type_problem(&views.type_info.kind) {
                Some("incomplete debug type") => 0,
                Some(_) => 1,
                None => 2,
            };
            let cause = views
                .candidates
                .iter()
                .map(|candidate| {
                    format!(
                        "{}: {}",
                        candidate.view,
                        view_cause(
                            candidate.rejection.as_deref().unwrap_or("binds"),
                            &views.type_info.name
                        )
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            groups.entry((category, cause)).or_default().push(views);
            failed |= views
                .candidates
                .iter()
                .any(|candidate| !microscope_engine::is_built_in_view(&candidate.view));
        }
        let mut previous = None;
        for ((category, _), types) in groups {
            if previous != Some(category) {
                lines.push(
                    match category {
                        0 => "  incomplete debug types (not a layout verdict):",
                        1 => "  unsupported type representations:",
                        _ => "  binding failures:",
                    }
                    .to_owned(),
                );
                previous = Some(category);
            }
            #[expect(
                clippy::indexing_slicing,
                reason = "each group holds the type that made it"
            )]
            let example = &types[0];
            lines.push(format!(
                "    {} {}; example: {} in {}",
                types.len(),
                if types.len() == 1 { "type" } else { "types" },
                renderer.paint(Role::Type, &example.type_info.name),
                example.module.display()
            ));
            lines.extend(candidate_lines(&example.candidates, "      "));
        }
    }

    failed
}

pub fn view_check(check: &microscope_engine::ViewCheck, renderer: Renderer<'_>) -> (String, bool) {
    let mut lines = Vec::new();
    let mut failed = false;
    let presented = check
        .types
        .iter()
        .filter_map(|views| Some((views, views.presented_by()?)))
        .collect::<Vec<_>>();

    if !presented.is_empty() {
        lines.push("presented:".to_owned());
        bound_type_lines(presented, renderer, &mut lines);
    }

    let extended = check
        .types
        .iter()
        .filter_map(|views| Some((views, views.extended_by()?)))
        .collect::<Vec<_>>();

    if !extended.is_empty() {
        lines.push("extended, with no view presenting them:".to_owned());
        bound_type_lines(extended, renderer, &mut lines);
    }

    failed |= refused_type_lines(check, renderer, &mut lines);

    if !check.unused.is_empty() {
        failed = true;
        for matched in [false, true] {
            let unused = check
                .unused
                .iter()
                .filter(|view| {
                    check.types.iter().any(|ty| {
                        ty.candidates
                            .iter()
                            .any(|candidate| candidate.view == **view)
                    }) == matched
                })
                .collect::<Vec<_>>();
            if !unused.is_empty() {
                lines.push(
                    if matched {
                        "views that match types but bind none:"
                    } else {
                        "views not tried for any type (absent or shadowed):"
                    }
                    .to_owned(),
                );
                lines.extend(unused.iter().map(|view| format!("  {view}")));
            }
        }
    }

    failed |= unbound_drawings(check, &mut lines);
    if lines.is_empty() {
        lines.push("no view's pattern matches any type".to_owned());
    } else {
        lines.push("grouped by view and cause; use `views explain TYPE` (or `microscope debug views explain PROGRAM TYPE`) for every exact candidate and rejection".to_owned());
    }

    if !check.kernels.is_empty() {
        lines.push("kernels, and what they are built from:".to_owned());
        for kernel in check.kernels.iter() {
            lines.push(format!("  {} ({}):", kernel.name, kernel.origin));
            lines.extend(kernel.source.lines().map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("    {line}")
                }
            }));
        }
    }

    if !check.renderers.is_empty() {
        lines.push("renderers, which only the web page runs:".to_owned());
        for renderer in check.renderers.iter() {
            lines.push(format!("  {} ({}):", renderer.name, renderer.origin));
            lines.extend(renderer.source.lines().map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("    {line}")
                }
            }));
        }
    }

    (lines.join("\n"), failed)
}

fn unbound_drawings(check: &microscope_engine::ViewCheck, lines: &mut Vec<String>) -> bool {
    let mut unbound = check
        .types
        .iter()
        .flat_map(|views| views.visualizers.iter())
        .filter(|drawing| drawing.rejection.is_some())
        .map(|drawing| {
            (
                Arc::clone(&drawing.view),
                drawing.line,
                drawing.name.clone(),
                drawing.rejection.clone().unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();

    unbound.sort_by(|left, right| (&left.0.source, left.1).cmp(&(&right.0.source, right.1)));
    unbound.dedup();
    if unbound.is_empty() {
        return false;
    }

    lines.push("drawings that do not bind:".to_owned());
    lines.extend(unbound.iter().map(|(view, line, name, rejection)| {
        format!("  {name} by {view}, line {line}: {rejection}")
    }));
    unbound
        .iter()
        .any(|(view, ..)| !microscope_engine::is_built_in_view(view))
}

pub fn member(member: &microscope_engine::Member, renderer: Renderer<'_>) -> String {
    let process = member.process.map_or_else(String::new, |process| {
        format!(" process {}", renderer.paint(Role::Metadata, process))
    });
    let command = if member.command.is_empty() {
        String::new()
    } else {
        format!(" ({})", elide_command(&member.command))
    };

    format!(
        "{}{process}{command}",
        renderer.paint(Role::Metadata, format!("[{}]", member.number))
    )
}

fn elide_command(command: &str) -> String {
    const LONGEST: usize = 60;
    let (program, arguments) = command.split_once(' ').unwrap_or((command, ""));
    let program = program.rsplit('/').next().unwrap_or(program);
    let command = if arguments.is_empty() {
        program.to_owned()
    } else {
        format!("{program} {arguments}")
    };
    if command.chars().count() <= LONGEST {
        return command;
    }

    let mut short = command.chars().take(LONGEST - 1).collect::<String>();
    short.push('…');
    short
}

fn exit_description(status: &ExitStatus, renderer: Renderer<'_>) -> String {
    match status {
        ExitStatus::Code(code) => format!(
            "{} with status {}",
            renderer.paint(exit_role(*code), "exited"),
            exit_code(*code, renderer)
        ),
        ExitStatus::CodeWithRaw { code, raw } => format!(
            "{} with status {} (exit_group code {})",
            renderer.paint(exit_role(*code), "exited"),
            exit_code(*code, renderer),
            exit_code(*raw, renderer)
        ),
        ExitStatus::Terminated(info) => format!(
            "{} by {}",
            renderer.paint(Role::Error, "terminated"),
            exception(&info.description, info.code, renderer)
        ),
    }
}

pub fn group_event(
    event: &microscope_engine::GroupEvent,
    members: &[microscope_engine::Member],
    renderer: Renderer<'_>,
) -> Option<String> {
    use microscope_engine::GroupEvent;

    let member = |number: microscope_engine::MemberNumber| {
        members
            .iter()
            .find(|member| member.number == number)
            .map_or_else(
                || {
                    renderer
                        .paint(Role::Metadata, format!("[{number}]"))
                        .to_string()
                },
                |member| self::member(member, renderer),
            )
    };
    let number = |number: microscope_engine::MemberNumber| {
        renderer
            .paint(Role::Metadata, format!("[{number}]"))
            .to_string()
    };

    Some(match event {
        GroupEvent::MemberJoined {
            member: joined,
            parent,
            executed,
            ..
        } => {
            let started = parent.map_or_else(String::new, |parent| {
                format!(", started by {}", number(parent))
            });
            let executed = executed.as_ref().map_or_else(String::new, |program| {
                format!(
                    ", as it executed {}",
                    renderer.paint(Role::Metadata, program.display())
                )
            });
            format!(
                "{} {}{started}{executed}",
                member(*joined),
                renderer.paint(Role::Success, "joined")
            )
        }
        GroupEvent::MemberExited {
            member: exited,
            status,
        } => {
            format!("{} {}", number(*exited), exit_description(status, renderer))
        }
        GroupEvent::MemberWatched {
            member: left,
            program,
        } => format!(
            "{} executed {}, which microscope watches until it runs a program to debug",
            number(*left),
            renderer.paint(Role::Metadata, program.display())
        ),
        GroupEvent::MemberDetached { member: detached } => format!(
            "{} {}",
            member(*detached),
            renderer.paint(Role::Success, "detached")
        ),
        GroupEvent::ProcessUnfollowed {
            process,
            program,
            reason,
        } => format!(
            "{}: process {} executed {}, which microscope cannot load: {reason}",
            renderer.paint(Role::Error, "error"),
            renderer.paint(Role::Metadata, process),
            renderer.paint(Role::Metadata, program.display())
        ),
        GroupEvent::BreakpointNotMirrored {
            member: behind,
            breakpoint,
            reason,
        } => format!(
            "{}: breakpoint {} could not be updated in {}: {reason}",
            renderer.paint(Role::Error, "error"),
            renderer.paint(Role::Metadata, breakpoint),
            member(*behind)
        ),
        GroupEvent::MemberLost { member: lost } => format!(
            "{}: the session of {} failed, so its process was released or killed",
            renderer.paint(Role::Error, "error"),
            member(*lost)
        ),
        GroupEvent::ProcessWatched { .. }
        | GroupEvent::GroupStopped { .. }
        | GroupEvent::GroupExited => return None,
    })
}

pub fn processes(
    members: &[microscope_engine::Member],
    selected: microscope_engine::MemberNumber,
    renderer: Renderer<'_>,
) -> String {
    use microscope_engine::MemberState;

    members
        .iter()
        .map(|member| {
            let mark = if member.number == selected { "*" } else { " " };
            let state = match &member.state {
                MemberState::NotStarted => "not started".to_owned(),
                MemberState::Running => renderer.paint(Role::Success, "running").to_string(),
                MemberState::Stopped(reason) => stop(reason, renderer),
                MemberState::Exited(status) => exit_description(status, renderer),
                MemberState::Watched(program) => format!(
                    "watched, running {}",
                    renderer.paint(Role::Metadata, program.display())
                ),
                MemberState::Detached => "detached".to_owned(),
                MemberState::Lost => renderer.paint(Role::Error, "lost").to_string(),
            };
            format!("{mark} {}  {state}", self::member(member, renderer))
        })
        .collect::<Vec<_>>()
        .join("\n")
}
