use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use microscope_engine::{
    ByteOrder, Disassembly, DisassemblyQuery, DisassemblyRange, ExecutionContext, MAX_WINDOW_AFTER,
    ModuleId, ModuleImage, RegisterRole, StackFrame, StackFrameId, StopContext, TaskId,
    TaskSnapshot, ThreadId, VirtualAddress,
};

use super::super::format::{self, plural};
use super::super::terminal::{Renderer, Role};
use super::super::{CommandSession, ReplUi};
use super::parse::{
    FrameTarget, TaskTraces, command_line, inspects, parse_count, selects, shell_quoted,
};
use super::{
    CommandSpec, DISASSEMBLY_CONTEXT_AFTER, DISASSEMBLY_CONTEXT_BEFORE, STACKLESS, TASK_PAGE,
    line_command, parse_address,
};

pub(super) async fn select_thread(session: &CommandSession, argument: &str) -> Result<String> {
    let id = argument
        .parse()
        .map_err(|_| anyhow!("invalid thread ID: {argument}"))?;

    session.debugger().select_context(ThreadId::new(id)).await?;
    let renderer = session.renderers.stdout();

    Ok(format!(
        "{} thread {}",
        renderer.paint(Role::Success, "selected"),
        renderer.paint(Role::Metadata, id)
    ))
}

async fn task_list(
    session: &CommandSession,
) -> Result<(Vec<TaskSnapshot>, Vec<Arc<str>>, Vec<Arc<str>>)> {
    let mut tasks = Vec::new();
    let mut gaps = Vec::new();
    let mut notes = Vec::new();
    let mut from = None;

    loop {
        let page = session.debugger().tasks(from, TASK_PAGE).await?;
        tasks.extend(page.tasks.iter().cloned());
        gaps.extend(page.gaps.iter().cloned());
        notes.extend(page.notes.iter().cloned());
        match page.next {
            Some(next) => from = Some(next),
            None => return Ok((tasks, gaps, notes)),
        }
    }
}

async fn task_traces(session: &CommandSession) -> Result<TaskTraces> {
    let (tasks, gaps, notes) = task_list(session).await?;
    traced(session, tasks, gaps, notes).await
}

async fn traced(
    session: &CommandSession,
    tasks: Vec<TaskSnapshot>,
    gaps: Vec<Arc<str>>,
    notes: Vec<Arc<str>>,
) -> Result<TaskTraces> {
    let snapshot = session.debugger().snapshot().await?;
    let stop = snapshot
        .stop_id
        .ok_or_else(|| anyhow!("the program is not stopped"))?;

    let mut traced = Vec::with_capacity(tasks.len());
    for task in tasks {
        let trace = if task.stackless {
            Err(microscope_engine::Error::TaskUnavailable {
                task: task.id,
                reason: STACKLESS.into(),
            })
        } else {
            session
                .debugger()
                .at(StopContext {
                    stop,
                    execution: ExecutionContext::Task(task.id),
                    frame: StackFrameId::INNERMOST,
                })
                .backtrace()
                .await
        };
        traced.push((task, trace));
    }

    let images = source_images(
        session,
        traced
            .iter()
            .filter_map(|(_, trace)| trace.as_ref().ok())
            .flat_map(|trace| trace.frames.iter()),
    )
    .await?;

    Ok(TaskTraces {
        selected: snapshot.selected,
        tasks: traced,
        gaps,
        notes,
        images,
    })
}

pub(super) async fn tasks(
    session: &CommandSession,
    line: &str,
    arguments: &[&str],
    spec: &CommandSpec,
) -> Result<String> {
    let (mut all, mut grouped, mut stacks) = (false, false, false);

    for argument in arguments {
        match *argument {
            "-a" => all = true,
            "-g" => grouped = true,
            "-t" => stacks = true,
            _ => return Err(spec.usage_error()),
        }
    }

    let name = line_command(line).map_or(spec.name, |(_, name)| name);
    let traces = task_traces(session).await?;
    let noun = traces.tasks.first().map_or("task", |(task, _)| task.noun);
    let renderer = session.renderers.stdout();

    let mut shown = traces
        .tasks
        .iter()
        .filter(|(task, _)| all || !task.internal)
        .collect::<Vec<_>>();
    shown.sort_by_key(|(task, _)| task.id);

    if traces.tasks.is_empty() {
        match (traces.gaps.as_slice(), traces.notes.as_slice()) {
            ([], []) => bail!("the program has no {name}"),
            ([], notes) => bail!("{}", notes.join("; ")),
            (gaps, _) => bail!("{name} could not be read: {}", gaps.join("; ")),
        }
    }

    let mut lines = Vec::new();

    if grouped {
        let mut groups: Vec<(String, Vec<u64>)> = Vec::new();
        for (task, trace) in &shown {
            let mut place = format::task_place(task, trace, &traces.images, renderer);
            if place.is_empty() {
                place = renderer.paint(Role::Metadata, "<no callback>").to_string();
            }
            match groups.iter_mut().find(|(known, _)| *known == place) {
                Some((_, numbers)) => numbers.push(task.id.number),
                None => groups.push((place, vec![task.id.number])),
            }
        }

        lines.extend(
            groups
                .iter()
                .map(|(place, numbers)| format::task_group(noun, place, numbers, renderer)),
        );
    } else {
        render_task_list(&shown, &traces, stacks, renderer, &mut lines);
    }

    for gap in &traces.gaps {
        lines.push(format!("some {name} could not be read: {gap}"));
    }

    let hidden = traces.tasks.len() - shown.len();
    if hidden > 0 {
        lines.push(
            renderer
                .paint(
                    Role::Metadata,
                    format_args!(
                        "the runtime runs {} for itself; `{name} -a` lists them",
                        plural(hidden as u64, &format!("more {noun}"))
                    ),
                )
                .to_string(),
        );
    }

    Ok(lines.join("\n"))
}

fn render_task_list(
    shown: &[&(
        TaskSnapshot,
        microscope_engine::Result<microscope_engine::Backtrace>,
    )],
    traces: &TaskTraces,
    stacks: bool,
    renderer: Renderer<'_>,
    lines: &mut Vec<String>,
) {
    let ids: BTreeSet<TaskId> = shown.iter().map(|(task, _)| task.id).collect();
    let mut children: BTreeMap<TaskId, Vec<usize>> = BTreeMap::new();
    let mut roots = Vec::new();

    for (index, (task, _)) in shown.iter().enumerate() {
        if let Some(parent) = task.parent
            && parent != task.id
            && ids.contains(&parent)
        {
            children.entry(parent).or_default().push(index);
        } else {
            roots.push(index);
        }
    }

    let mut visited = BTreeSet::new();
    let mut stack: Vec<(usize, String, Option<bool>)> = Vec::new();
    for root in roots.into_iter().rev() {
        stack.push((root, String::new(), None));
    }

    let mut next_unvisited = 0;
    loop {
        while let Some((index, prefix, is_last)) = stack.pop() {
            let Some((task, trace)) = shown.get(index) else {
                continue;
            };
            if !visited.insert(task.id) {
                continue;
            }

            let (branch, child_prefix) = match is_last {
                None => ("", prefix.clone()),
                Some(true) => (
                    if renderer.unicode() {
                        "└── "
                    } else {
                        "\\-- "
                    },
                    format!("{prefix}    "),
                ),
                Some(false) => (
                    if renderer.unicode() {
                        "├── "
                    } else {
                        "|-- "
                    },
                    format!(
                        "{prefix}{}",
                        if renderer.unicode() { "│   " } else { "|   " }
                    ),
                ),
            };
            let full_prefix = format!("{prefix}{branch}");
            let place = format::task_place(task, trace, &traces.images, renderer);
            lines.push(format::task_with_prefix(
                task,
                &place,
                traces.is_selected(task),
                &full_prefix,
                renderer,
            ));

            if stacks {
                let backtrace = match trace {
                    Ok(trace) => format::backtrace(
                        trace,
                        u32::MAX,
                        None,
                        None,
                        &traces.images,
                        false,
                        renderer,
                    ),
                    Err(error) => error.to_string(),
                };
                lines.extend(
                    backtrace
                        .lines()
                        .map(|line| format!("{child_prefix}    {line}")),
                );
            }

            if let Some(kids) = children.get(&task.id) {
                for (pos, &kid) in kids.iter().enumerate().rev() {
                    let last = pos + 1 == kids.len();
                    stack.push((kid, child_prefix.clone(), Some(last)));
                }
            }
        }

        // Handle any cyclic tasks that had no root ancestor.
        let mut found = false;
        while let Some((task, _)) = shown.get(next_unvisited) {
            let index = next_unvisited;
            next_unvisited += 1;
            if !visited.contains(&task.id) {
                stack.push((index, String::new(), None));
                found = true;
                break;
            }
        }
        if !found {
            break;
        }
    }
}

pub(super) async fn task(
    session: &CommandSession,
    line: &str,
    arguments: &[&str],
    ui: Option<&ReplUi>,
) -> Result<String> {
    let name = line_command(line).map_or("task", |(_, name)| name);
    let renderer = session.renderers.stdout();
    let (tasks, _, _) = task_list(session).await?;
    let Some(&argument) = arguments.first() else {
        let selected = session.debugger().snapshot().await?.selected;
        let task = tasks
            .into_iter()
            .find(|task| selects(selected, task))
            .ok_or_else(|| anyhow!("no {name} is selected"))?;

        let traces = traced(session, vec![task], Vec::new(), Vec::new()).await?;
        let (task, trace) = traces
            .tasks
            .first()
            .ok_or_else(|| anyhow!("the selected {name} was not traced"))?;
        let place = format::task_place(task, trace, &traces.images, renderer);
        let line = format::task(task, &place, true, renderer);

        return Ok(
            match format::task_creation(task, &traces.images, renderer) {
                Some(creation) => format!("{line}\n    {creation}"),
                None => line,
            },
        );
    };

    let number = argument
        .parse::<u64>()
        .map_err(|_| anyhow!("invalid {name} ID: {argument}"))?;

    let mut found = tasks
        .iter()
        .map(|task| task.id)
        .filter(|id| id.number == number);
    let id = found.next().ok_or_else(|| anyhow!("no {name} {number}"))?;
    if found.next().is_some() {
        bail!("several runtimes have a {name} {number}");
    }

    let command = line
        .trim_start()
        .split_once(char::is_whitespace)
        .and_then(|(_, rest)| rest.trim_start().split_once(char::is_whitespace))
        .map(|(_, command)| command.trim());
    let Some(command) = command else {
        session.debugger().select_context(id).await?;
        return Ok(format!(
            "{} {name} {}",
            renderer.paint(Role::Success, "selected"),
            renderer.paint(Role::Metadata, number)
        ));
    };

    let (spec, _) =
        line_command(command).ok_or_else(|| anyhow!("unknown command in `{command}`"))?;
    if !inspects(spec.command) {
        bail!(
            "{name} {number} can only run commands that inspect, not `{}`",
            spec.name
        );
    }

    let snapshot = session.debugger().snapshot().await?;
    session.debugger().select_context(id).await?;

    let expanded = session.expand_alias(command);
    let expanded = expanded.as_deref().unwrap_or(command);
    let output = match command_line(expanded) {
        Ok((spec, format, rest, arguments)) => {
            session
                .map_not_running(
                    Box::pin(session.execute_shared(expanded, spec, format, rest, &arguments, ui))
                        .await,
                )
                .await
        }
        Err(error) => Err(error),
    };
    if let Some(previous) = snapshot.selected {
        session.debugger().select_context(previous).await?;
        if let Some(frame) = snapshot
            .selected_frame
            .filter(|frame| *frame != StackFrameId::INNERMOST)
        {
            session.debugger().select_frame(frame).await?;
        }
    }

    output
}

async fn source_images(
    session: &CommandSession,
    frames: impl Iterator<Item = &StackFrame>,
) -> Result<BTreeMap<ModuleId, Arc<ModuleImage>>> {
    let modules = frames
        .filter(|frame| {
            frame.source.is_some()
                || matches!(frame.kind, microscope_engine::FrameKind::Awaited { .. })
        })
        .filter_map(|frame| frame.module)
        .collect::<std::collections::BTreeSet<_>>();
    let mut images = BTreeMap::new();

    for module in modules {
        images.insert(
            module,
            session.debugger().loaded_module_image(module).await?,
        );
    }

    Ok(images)
}

pub(super) async fn disassemble(
    session: &CommandSession,
    target: Option<&str>,
    count: Option<&str>,
) -> Result<String> {
    let count = count
        .map(|count| {
            parse_count(count)
                .and_then(|count| u32::try_from(count).ok())
                .filter(|count| (1..=MAX_WINDOW_AFTER).contains(count))
                .ok_or_else(|| {
                    anyhow!("instruction count must be between 1 and {MAX_WINDOW_AFTER}")
                })
        })
        .transpose()?;

    let (code_address, marked) = match target {
        None => selected_code(session).await?,
        Some(target) => match selected_code(session).await {
            Ok(selected) => selected,
            Err(error)
                if matches!(
                    error.downcast_ref::<microscope_engine::Error>(),
                    Some(microscope_engine::Error::NotRunning)
                ) =>
            {
                return disassemble_static(session, target, count);
            }
            Err(error) => return Err(error),
        },
    };

    let address = match target {
        None => code_address,
        Some(target) if target.strip_prefix('*').unwrap_or(target).starts_with("0x") => {
            parse_address(target.strip_prefix('*').unwrap_or(target))?
        }
        Some(name) => match session.debugger().runtime_address(name).await {
            Ok(address) => address,
            Err(runtime_error) => {
                if let Some(rendered) =
                    disassemble_live_inlined(session, name, count, marked).await?
                {
                    return Ok(rendered);
                }
                return Err(runtime_error.into());
            }
        },
    };

    let range = count.map_or(DisassemblyRange::Function(address), |after| {
        DisassemblyRange::Window {
            address,
            before: 0,
            after,
        }
    });
    let disassembly = match disassemble_query(session, range).await {
        Err(microscope_engine::Error::NoFunctionContainsAddress(_)) if target.is_none() => {
            disassemble_query(
                session,
                DisassemblyRange::Window {
                    address: marked,
                    before: DISASSEMBLY_CONTEXT_BEFORE,
                    after: DISASSEMBLY_CONTEXT_AFTER,
                },
            )
            .await?
        }
        Err(microscope_engine::Error::NoFunctionContainsAddress(address)) => {
            bail!(
                "no function or code symbol contains {address}; give an instruction count to disassemble from it"
            )
        }
        result => result?,
    };

    render_disassembly(session, &disassembly, marked).await
}

fn disassemble_static(
    session: &CommandSession,
    target: &str,
    count: Option<u32>,
) -> Result<String> {
    let executable = session.debugger().executable();
    let image = session.debugger().module_image();
    let (modules, module_id) =
        microscope_engine::static_module_snapshot(executable.clone(), &image);
    let stripped = target.strip_prefix('*').unwrap_or(target);
    let static_target = if stripped.starts_with("0x") {
        microscope_engine::StaticDisassemblyTarget::Address(parse_address(stripped)?)
    } else {
        microscope_engine::StaticDisassemblyTarget::Symbol(target)
    };
    let disassembly = match microscope_engine::disassemble_image(
        &executable,
        &image,
        module_id,
        microscope_engine::LoadBias::new(0),
        static_target,
        count,
        session.syntax,
    ) {
        Err(microscope_engine::Error::NoFunctionContainsAddress(address)) => {
            bail!(
                "no function or code symbol contains {address}; give an instruction count to disassemble from it"
            )
        }
        result => result?,
    };

    let mut images = BTreeMap::new();
    images.insert(module_id, image);

    Ok(format::disassembly(
        &disassembly,
        None,
        &modules,
        &images,
        session.settings.config.disassembly.show_bytes,
        session.renderers.stdout(),
    ))
}

async fn disassemble_live_inlined(
    session: &CommandSession,
    name: &str,
    count: Option<u32>,
    marked: VirtualAddress,
) -> Result<Option<String>> {
    let modules = session.debugger().loaded_modules().await?;
    for record in modules.modules.iter() {
        let image = session
            .debugger()
            .loaded_module_image(record.module.id)
            .await?;
        if let Some(disassembly) = microscope_engine::disassemble_inlined_symbol(
            &record.path,
            &image,
            record.module.id,
            record.module.load_bias,
            name,
            count,
            session.syntax,
        )? {
            return Ok(Some(
                render_disassembly(session, &disassembly, marked).await?,
            ));
        }
    }
    Ok(None)
}

pub(super) async fn render_disassembly(
    session: &CommandSession,
    disassembly: &Disassembly,
    marked: VirtualAddress,
) -> Result<String> {
    let mut images = BTreeMap::new();

    for module in format::disassembly_modules(disassembly) {
        images.insert(
            module,
            session.debugger().loaded_module_image(module).await?,
        );
    }

    let modules = session.debugger().loaded_modules().await?;

    Ok(format::disassembly(
        disassembly,
        Some(marked),
        &modules,
        &images,
        session.settings.config.disassembly.show_bytes,
        session.renderers.stdout(),
    ))
}

pub(super) async fn disassemble_query(
    session: &CommandSession,
    range: DisassemblyRange,
) -> microscope_engine::Result<Disassembly> {
    session
        .debugger()
        .disassemble(DisassemblyQuery {
            range,
            syntax: session.syntax,
        })
        .await
}

pub(super) async fn selected_code(
    session: &CommandSession,
) -> Result<(VirtualAddress, VirtualAddress)> {
    if selected_level(session).await? == 0 {
        let program_counter = selected_instruction(session).await?;
        return Ok((program_counter, program_counter));
    }

    let location = match session.debugger().current_location().await {
        Ok(location) => location,
        Err(microscope_engine::Error::AddressOutsideModule) => {
            let instruction = selected_instruction(session).await?;
            return Ok((instruction, instruction));
        }
        Err(error) => return Err(error.into()),
    };

    let modules = session.debugger().loaded_modules().await?;
    let module = modules
        .modules
        .iter()
        .find(|record| record.module.id == location.module)
        .ok_or(microscope_engine::Error::ModuleNotLoaded(location.module))?;

    Ok((
        module.module.virtual_address(location.image.address)?,
        location.address,
    ))
}

async fn selected_instruction(session: &CommandSession) -> Result<VirtualAddress> {
    let level = selected_level(session).await?;
    if level != 0 {
        let trace = session.debugger().backtrace().await?;
        return trace
            .frames
            .iter()
            .find(|frame| frame.level == level)
            .ok_or_else(|| anyhow!("the selected frame {level} no longer exists"))?
            .instruction
            .ok_or_else(|| anyhow!("frame {level} is suspended and has no code running"));
    }

    let registers = session.debugger().registers().await?;

    registers
        .registers
        .iter()
        .find(|value| value.register.role == Some(RegisterRole::ProgramCounter))
        .and_then(|value| <[u8; 8]>::try_from(value.bytes.as_deref()?).ok())
        .map(|bytes| {
            VirtualAddress::new(match registers.target.byte_order {
                ByteOrder::Little => u64::from_le_bytes(bytes),
                ByteOrder::Big => u64::from_be_bytes(bytes),
            })
        })
        .ok_or_else(|| microscope_engine::Error::LocationUnavailable.into())
}

async fn selected_level(session: &CommandSession) -> Result<u32> {
    Ok(session
        .debugger()
        .snapshot()
        .await?
        .selected_frame
        .unwrap_or(StackFrameId::INNERMOST)
        .get())
}

pub(super) async fn frame(session: &CommandSession, target: FrameTarget) -> Result<String> {
    let selected_level = selected_level(session).await?;
    let selected = u64::from(selected_level);
    let trace = session.debugger().backtrace().await?;
    let outermost = trace.frames.len().saturating_sub(1) as u64;

    let folded = if session.shows_runtime_frames() {
        Vec::new()
    } else {
        crate::present::frames::folded_frames(&trace, selected_level)
    };
    let shown = |level: &u64| {
        !usize::try_from(*level)
            .ok()
            .and_then(|index| folded.get(index))
            .is_some_and(|folded| *folded)
    };
    let steps = |count: u64| usize::try_from(count).unwrap_or(usize::MAX);

    let level = match target {
        FrameTarget::Selected => selected,
        FrameTarget::Level(level) if level > outermost => {
            bail!(
                "frame {level} does not exist; the backtrace has {} frames",
                trace.frames.len()
            )
        }
        FrameTarget::Level(level) => level,
        FrameTarget::Outward(_) if selected >= outermost => {
            bail!(
                "the outermost frame is selected (unwind stopped: {})",
                trace.termination
            )
        }
        FrameTarget::Outward(count) => (selected + 1..=outermost)
            .filter(shown)
            .take(steps(count))
            .last()
            .ok_or_else(|| {
                anyhow!(
                    "the outermost frame shown is selected; `bt -r` shows the runtime's frames past it"
                )
            })?,
        FrameTarget::Inward(_) if selected == 0 => bail!("the innermost frame is selected"),
        FrameTarget::Inward(count) => (0..selected)
            .rev()
            .filter(shown)
            .take(steps(count))
            .last()
            .unwrap_or(0),
    };

    let index = trace
        .frames
        .iter()
        .position(|frame| u64::from(frame.level) == level)
        .ok_or_else(|| anyhow!("the backtrace has no frame {level}"))?;
    let (iterates, frame) = trace
        .loop_iterators()
        .into_iter()
        .zip(trace.frames.iter())
        .nth(index)
        .ok_or_else(|| anyhow!("the backtrace has no frame {level}"))?;
    let frame = session.debugger().select_frame(frame.id).await?;

    let renderer = session.renderers.stdout();
    let modules = session.debugger().loaded_modules().await?;
    let images = source_images(session, std::iter::once(&frame)).await?;
    let mut output = format::stack_frame(
        &frame,
        iterates,
        Some(&modules),
        &images,
        true,
        false,
        renderer,
    );

    let placed = frame
        .recorded
        .as_ref()
        .is_some_and(|recorded| recorded.place.is_some());
    if frame.source.is_some() || placed {
        output.push('\n');
        match source_context(session).await {
            Ok(context) => output.push_str(&session.source_listing(&context, true).await),
            Err(error) => {
                _ = write!(
                    output,
                    "{}: {error}",
                    renderer.paint(Role::Warning, "source unavailable")
                );
            }
        }
    }

    Ok(output)
}

pub(super) async fn location(session: &CommandSession) -> Result<String> {
    describe_location(session, true).await
}

pub(super) async fn describe_location(
    session: &CommandSession,
    with_address: bool,
) -> Result<String> {
    let renderer = session.renderers.stdout();
    let location = match session.debugger().current_location().await {
        Ok(location) => location,
        Err(microscope_engine::Error::AddressOutsideModule) => {
            return Ok(format!(
                "{} at {} outside every loaded module",
                renderer.paint(Role::Name, "<unknown>"),
                renderer.paint(
                    Role::Metadata,
                    format_args!("{:#018x}", selected_instruction(session).await?)
                )
            ));
        }
        Err(microscope_engine::Error::FrameInterpreted) => {
            let selected = session.debugger().snapshot().await?.selected_frame;
            let trace = session.debugger().backtrace().await?;
            let frame = trace
                .frames
                .iter()
                .find(|frame| Some(frame.id) == selected)
                .ok_or_else(|| anyhow!("the selected frame is not in the backtrace"))?;
            return Ok(format::interpreted_location(frame, renderer));
        }
        Err(error) => return Err(error.into()),
    };

    if location.image.function.is_none() {
        let selected = session.debugger().snapshot().await?.selected_frame;
        let trace = session.debugger().backtrace().await?;
        if let Some(frame) = trace
            .frames
            .iter()
            .find(|frame| Some(frame.id) == selected && frame.recorded.is_some())
        {
            return Ok(format::interpreted_location(frame, renderer));
        }
    }

    describe(session, &location, with_address).await
}

pub(super) async fn describe(
    session: &CommandSession,
    location: &microscope_engine::ExecutionLocation,
    with_address: bool,
) -> Result<String> {
    let renderer = session.renderers.stdout();
    let name = format::code_name(
        location.image.function.as_ref(),
        location.image.symbol.as_ref(),
    );

    let source = match &location.image.source {
        Some(source) => session
            .debugger()
            .loaded_module_image(location.module)
            .await?
            .source_file(source.file)
            .map(|file| renderer.location(&file.path, source.line)),
        None => None,
    };

    if let Some(source) = source {
        let mut text = format!(
            "{} at {}",
            renderer.paint(Role::Name, name),
            renderer.paint(Role::Metadata, source)
        );
        if with_address {
            let _ = write!(
                text,
                " ({})",
                renderer.paint(Role::Metadata, location.address)
            );
        }

        return Ok(text);
    }

    let modules = session.debugger().loaded_modules().await?;

    Ok(format!(
        "{} at {} from {}",
        renderer.paint(Role::Name, name),
        renderer.paint(Role::Metadata, location.address),
        renderer.paint(
            Role::Metadata,
            format::module_name(&modules, location.module)
                .unwrap_or_else(|| "<unknown module>".to_owned())
        )
    ))
}

pub(super) async fn source_context(
    session: &CommandSession,
) -> microscope_engine::Result<microscope_engine::SourceContext> {
    let [before, after] = session.settings.config.source.context;
    let mut context = session.debugger().source_context(before.max(after)).await?;
    let line = context.line.get();
    let first = line.saturating_sub(u64::from(before));
    let last = line.saturating_add(u64::from(after));
    context.lines = context
        .lines
        .iter()
        .filter(|source| (first..=last).contains(&source.number.get()))
        .cloned()
        .collect();

    Ok(context)
}

pub(super) async fn backtrace(
    session: &CommandSession,
    limit: Option<usize>,
    raw: bool,
) -> Result<String> {
    let selected = selected_level(session).await?;
    let trace = session.debugger().backtrace().await?;

    let modules = if trace
        .frames
        .iter()
        .any(|frame| frame.module.is_some() && frame.source.is_none())
    {
        Some(session.debugger().loaded_modules().await?)
    } else {
        None
    };

    let images = source_images(session, trace.frames.iter()).await?;

    Ok(format::backtrace(
        &trace,
        selected,
        limit,
        modules.as_ref(),
        &images,
        raw,
        session.renderers.stdout(),
    ))
}

pub(super) async fn edit(session: &CommandSession) -> Result<String> {
    let context = source_context(session).await?;
    let path = std::path::absolute(&*context.path)?;
    let quoted = shell_quoted(&path.to_string_lossy());
    let line = context.line.to_string();
    let template = &session.settings.config.ui.editor;

    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "the editor template's placeholders"
    )]
    let command = if template.trim().is_empty() {
        let editor = ["VISUAL", "EDITOR"]
            .into_iter()
            .find_map(|name| {
                std::env::var(name)
                    .ok()
                    .filter(|editor| !editor.trim().is_empty())
            })
            .ok_or_else(|| anyhow!("no editor is set; set [ui] editor, VISUAL, or EDITOR"))?;
        format!("{editor} +{line} {quoted}")
    } else {
        template.replace("{path}", &quoted).replace("{line}", &line)
    };

    let status = tokio::task::spawn_blocking(move || {
        let mut editor = crate::sys::command("sh").args(["-c", &command]).spawn()?;
        super::super::wait_for_child(&mut editor)
    })
    .await??;

    if let Some(status) = status
        && !status.success()
    {
        bail!("the editor exited with {status}");
    }

    Ok(String::new())
}

pub(super) async fn source_listing(
    session: &CommandSession,
    context: &microscope_engine::SourceContext,
    located: bool,
) -> String {
    let mut marks = BTreeMap::new();

    if let Ok(snapshot) = session.debugger().snapshot().await {
        for breakpoint in snapshot.breakpoints.iter() {
            for placed in super::traps::placed_in(session, &session.debugger(), breakpoint).await {
                if let Some((path, line)) = placed.source
                    && path == context.recorded
                {
                    let enabled = marks.entry(line).or_insert(false);
                    *enabled |= breakpoint.enabled;
                }
            }
        }
    }

    let renderer = session.renderers.stdout();
    let source = &session.settings.config.source;
    let lexed = (renderer.is_colored() && source.highlight)
        .then(|| lexed(session, &context.path))
        .flatten();
    let tab_width = usize::from(source.tab_width);
    let text = |line: &microscope_engine::SourceLine| {
        let spans = lexed
            .as_ref()
            .and_then(|lexed| lexed.get(usize::try_from(line.number.get()).ok()?.checked_sub(1)?))
            .filter(|(text, _)| **text == *line.text)
            .map_or(&[][..], |(_, spans)| &spans[..]);
        super::super::highlight::render(&line.text, spans, tab_width, renderer)
    };

    format::source_context(context, &marks, located, &text, renderer)
}

fn lexed(
    session: &CommandSession,
    path: &std::path::Path,
) -> Option<std::sync::Arc<super::super::Lexed>> {
    let language = super::super::highlight::Language::of(path)?;
    let modified = std::fs::metadata(path).ok()?.modified().ok();
    let cached = session
        .highlights
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path)
        .filter(|(when, _)| *when == modified)
        .map(|(_, lexed)| lexed.clone());
    if cached.is_some() {
        return cached;
    }

    let text = std::fs::read_to_string(path).ok()?;
    let spans = super::super::highlight::lex(&text, language);
    let lexed = std::sync::Arc::new(
        text.split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .zip(spans)
            .collect::<Vec<_>>(),
    );

    session
        .highlights
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_owned(), (modified, lexed.clone()));

    Some(lexed)
}
