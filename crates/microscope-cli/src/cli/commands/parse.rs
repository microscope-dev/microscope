use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use microscope_engine::{
    Backtrace, BreakpointId, ExecutionContext, ModuleId, ModuleImage, TaskSnapshot, WatchpointId,
    WatchpointSpec,
};

use super::super::format;
use super::super::terminal::{Renderer, Role};
use super::{
    Command, CommandSpec, DEFAULT_HEX_DUMP_BYTES, MAX_HEX_DUMP_BYTES, parse_address,
    resolve_command,
};

#[derive(Clone, Copy)]
pub(super) enum FrameTarget {
    Selected,

    Level(u64),

    Outward(u64),

    Inward(u64),
}

pub(super) fn parse_frame_target(
    spec: &CommandSpec,
    argument: Option<&str>,
) -> Result<FrameTarget> {
    let number = argument
        .map(|value| value.parse::<u64>().map_err(|_| spec.usage_error()))
        .transpose()?;
    Ok(match (spec.command, number) {
        (Command::Frame, None) => FrameTarget::Selected,
        (Command::Frame, Some(level)) => FrameTarget::Level(level),
        (Command::Up, count) => FrameTarget::Outward(count.unwrap_or(1)),
        (Command::Down, count) => FrameTarget::Inward(count.unwrap_or(1)),
        _ => return Err(spec.usage_error()),
    })
}

pub(super) fn parse_count(value: &str) -> Option<u64> {
    value.strip_prefix("0x").map_or_else(
        || value.parse().ok(),
        |digits| u64::from_str_radix(digits, 16).ok(),
    )
}

pub(super) fn parse_memory_byte_count(value: Option<&str>, spec: &CommandSpec) -> Result<u64> {
    let Some(value) = value else {
        return Ok(DEFAULT_HEX_DUMP_BYTES);
    };

    parse_count(value)
        .filter(|count| (1..=MAX_HEX_DUMP_BYTES).contains(count))
        .ok_or_else(|| spec.usage_error())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CountedId {
    Breakpoint(BreakpointId),
    Watchpoint(WatchpointId),
}

impl CountedId {
    pub(super) fn describe(self, renderer: Renderer<'_>) -> String {
        match self {
            Self::Breakpoint(id) => format!("breakpoint {}", renderer.paint(Role::Metadata, id)),
            Self::Watchpoint(id) => format!("watchpoint {}", renderer.paint(Role::Metadata, id)),
        }
    }
}

pub(super) fn parse_counted_id(argument: &str, spec: &CommandSpec) -> Result<CountedId> {
    argument
        .strip_prefix('w')
        .map_or_else(
            || {
                argument
                    .parse()
                    .map(|id| CountedId::Breakpoint(BreakpointId::new(id)))
            },
            |digits| {
                digits
                    .parse()
                    .map(|id| CountedId::Watchpoint(WatchpointId::new(id)))
            },
        )
        .map_err(|_| spec.usage_error())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameLine {
    Number(u64),
    Offset(i64),
}

pub(super) fn frame_line(written: &str) -> Result<Option<FrameLine>> {
    if let Some(offset) = written.strip_prefix(['+', '-']) {
        let lines = offset
            .parse::<i64>()
            .ok()
            .filter(|_| offset.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or_else(|| anyhow!("invalid line offset '{written}'"))?;
        return Ok(Some(FrameLine::Offset(if written.starts_with('-') {
            -lines
        } else {
            lines
        })));
    }

    if !written.is_empty() && written.bytes().all(|byte| byte.is_ascii_digit()) {
        let line = written
            .parse()
            .map_err(|_| anyhow!("invalid line number '{written}'"))?;
        if line == 0 {
            bail!("source line numbers are one-based");
        }

        return Ok(Some(FrameLine::Number(line)));
    }

    Ok(None)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BreakLine<'a> {
    pub location: Option<Cow<'a, str>>,
    pub condition: Option<&'a str>,
    pub hits: Option<&'a str>,
    pub log: Option<String>,
    pub disabled: bool,
}

const BREAK_OPTIONS: [&str; 4] = ["if", "hits", "log", "disabled"];

pub fn parse_break<'a>(line: &'a str, spec: &CommandSpec) -> Result<BreakLine<'a>> {
    let words = option_words(line);
    let starts = words
        .iter()
        .enumerate()
        .filter(|(_, (_, word))| BREAK_OPTIONS.contains(word))
        .map(|(index, &(offset, word))| (index, offset, word))
        .collect::<Vec<_>>();
    let first = starts.first().map_or(words.len(), |&(index, _, _)| index);
    let mut parsed = BreakLine::default();

    match words.get(..first) {
        Some([]) => {}
        Some([(_, location)]) => parsed.location = Some(unquoted_location(location)?),
        Some([(_, location), (_, hits)]) => {
            parsed.location = Some(unquoted_location(location)?);
            parsed.hits = Some(hits);
        }
        _ => return Err(spec.usage_error()),
    }

    for (index, &(_, offset, keyword)) in starts.iter().enumerate() {
        let end = starts
            .get(index + 1)
            .map_or(line.len(), |&(_, next, _)| next);
        let text = line[offset + keyword.len()..end].trim();
        if text.is_empty() != (keyword == "disabled") {
            return Err(spec.usage_error());
        }

        let twice = || anyhow!("`{keyword}` is given twice");
        match keyword {
            "disabled" if !parsed.disabled => parsed.disabled = true,
            "if" if parsed.condition.is_none() => parsed.condition = Some(text),
            "hits" if parsed.hits.is_none() => parsed.hits = Some(text),
            "log" if parsed.log.is_none() => parsed.log = Some(unquoted(text, "a log message")?),
            _ => return Err(twice()),
        }
    }

    Ok(parsed)
}

fn option_words(line: &str) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let (mut depth, mut quote, mut escaped) = (0_usize, None, false);
    let mut start = None;
    let mut characters = line.char_indices();

    while let Some((offset, character)) = characters.next() {
        if let Some(closing) = quote {
            match character {
                _ if escaped => escaped = false,
                '\\' if closing == '"' => escaped = true,
                _ if character == closing => quote = None,
                _ => {}
            }

            continue;
        }

        if character.is_whitespace() && depth == 0 {
            if let Some(begun) = start.take() {
                words.push((begun, &line[begun..offset]));
            }

            continue;
        }

        start.get_or_insert(offset);
        match character {
            '"' | '`' => quote = Some(character),
            '\'' => {
                let length = char_literal_length(&line[offset..]);
                for _ in 1..length {
                    characters.next();
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }

    if let Some(begun) = start {
        words.push((begun, &line[begun..]));
    }

    words
}

fn char_literal_length(text: &str) -> usize {
    let mut characters = text.chars().skip(1);
    let length = match characters.next() {
        Some('\\') => {
            characters.next();
            characters
                .position(|character| character == '\'')
                .map(|end| end + 4)
        }
        Some('\'') | None => None,
        Some(_) => (characters.next() == Some('\'')).then_some(3),
    };

    length.unwrap_or(1)
}

fn unquoted_location(word: &str) -> Result<Cow<'_, str>> {
    if word.starts_with('"') {
        Ok(Cow::Owned(unquoted(word, "a location")?))
    } else {
        Ok(Cow::Borrowed(word))
    }
}

fn unquoted(text: &str, what: &str) -> Result<String> {
    let Some(inner) = text.strip_prefix('"') else {
        return Ok(text.to_owned());
    };

    let mut message = String::new();
    let mut characters = inner.chars();

    while let Some(character) = characters.next() {
        match character {
            '"' if characters.as_str().trim().is_empty() => return Ok(message),
            '"' => bail!("{what} in quotes ends at its closing quote"),
            '\\' => match characters.next() {
                Some(escaped @ ('"' | '\\')) => message.push(escaped),
                Some(other) => {
                    message.push('\\');
                    message.push(other);
                }
                None => break,
            },
            other => message.push(other),
        }
    }

    bail!("{what} in quotes needs its closing quote")
}

pub(super) fn parse_ids(
    words: &[&str],
    watches: bool,
    most: usize,
    spec: &CommandSpec,
) -> Result<Option<Vec<CountedId>>> {
    if words == ["all"] {
        return Ok(None);
    }

    let mut ids = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for word in words {
        let (watch, digits) = word
            .strip_prefix('w')
            .map_or((watches, *word), |digits| (true, digits));
        let (first, last) = digits.split_once('-').unwrap_or((digits, digits));
        let parse = |digits: &str| digits.parse::<u64>().map_err(|_| spec.usage_error());
        let (first, last) = (parse(first)?, parse(last)?);
        if first > last {
            bail!("range {word} is empty");
        }

        for id in first..=last {
            if ids.len() > most {
                break;
            }

            let id = if watch {
                CountedId::Watchpoint(WatchpointId::new(id))
            } else {
                CountedId::Breakpoint(BreakpointId::new(id))
            };

            if seen.insert(id) {
                ids.push(id);
            }
        }
    }

    Ok(Some(ids))
}

pub(super) fn known_ids(
    words: &[&str],
    watches: bool,
    known: &std::collections::BTreeSet<CountedId>,
    spec: &CommandSpec,
) -> Result<Option<Vec<CountedId>>> {
    let Some(ids) = parse_ids(words, watches, known.len(), spec)? else {
        return Ok(None);
    };

    if let Some(id) = ids.iter().find(|id| !known.contains(id)) {
        bail!("{} was not found", id.describe(Renderer::new(false)));
    }

    Ok(Some(ids))
}

pub(super) fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn parse_display_ids(
    words: &[&str],
    most: usize,
    spec: &CommandSpec,
) -> Result<Option<Vec<u64>>> {
    parse_ids(words, false, most, spec)?
        .map(|ids| {
            ids.into_iter()
                .map(|id| match id {
                    CountedId::Breakpoint(id) => Ok(id.get()),
                    CountedId::Watchpoint(_) => Err(spec.usage_error()),
                })
                .collect()
        })
        .transpose()
}

pub(super) fn describe_ids(ids: &[CountedId], renderer: Renderer<'_>) -> String {
    let list = |kind: &str, ids: Vec<u64>| -> Option<String> {
        if ids.is_empty() {
            return None;
        }

        let numbers = ids
            .iter()
            .map(|id| renderer.paint(Role::Metadata, id).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "{kind}{} {numbers}",
            if ids.len() == 1 { "" } else { "s" }
        ))
    };

    let breakpoints = ids
        .iter()
        .filter_map(|id| match id {
            CountedId::Breakpoint(id) => Some(id.get()),
            CountedId::Watchpoint(_) => None,
        })
        .collect();
    let watchpoints = ids
        .iter()
        .filter_map(|id| match id {
            CountedId::Watchpoint(id) => Some(id.get()),
            CountedId::Breakpoint(_) => None,
        })
        .collect();

    [
        list("breakpoint", breakpoints),
        list("watchpoint", watchpoints),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" and ")
}

pub(super) fn parse_watch_location(
    argument: &str,
    spec: &CommandSpec,
) -> Result<Option<WatchpointSpec>> {
    if !argument.starts_with("0x") {
        return Ok(None);
    }

    let (address, byte_count) = argument.split_once(':').ok_or_else(|| spec.usage_error())?;
    Ok(Some(WatchpointSpec::Location {
        address: parse_address(address).map_err(|_| spec.usage_error())?,
        byte_size: parse_count(byte_count).ok_or_else(|| spec.usage_error())?,
    }))
}

pub fn is_python_function_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|character| character == '_' || character.is_alphanumeric())
        })
}

pub fn python_name_hint(name: &str, program: &microscope_engine::ModuleImage) -> Option<String> {
    (is_python_function_name(name) && crate::present::debug_information::interprets_python(program))
        .then(|| format!("write a Python function with `py:`, as in `py:{name}`"))
}

pub fn join_lines(first: &str, second: &str) -> String {
    match (first.is_empty(), second.is_empty()) {
        (true, _) => second.to_owned(),
        (false, true) => first.to_owned(),
        (false, false) => format!("{first}\n{second}"),
    }
}

pub(super) fn parse_expression(text: &str) -> Result<microscope_engine::Expression> {
    microscope_engine::Expression::parse(text)
        .map_err(|error| anyhow!(format::expression_error(text, &error)))
}

pub(super) fn command_line(line: &str) -> Result<(&'static CommandSpec, &str, &str, Vec<&str>)> {
    let mut words = line.split_whitespace();
    let written = words.next().unwrap_or_default();
    let (entered, format) = written.split_once('/').unwrap_or((written, ""));
    let rest = line.trim_start()[written.len()..].trim();
    let spec = resolve_command(entered)?;
    let arguments = words.collect::<Vec<_>>();

    if !format.is_empty() {
        match spec.command {
            Command::Print | Command::Pp | Command::Display => {
                if let Some(letter) = format.chars().find(|letter| !"xdrpl".contains(*letter)) {
                    bail!("unknown format '/{letter}'; print takes /x, /d, /r, /p, and /l");
                }
            }
            Command::Ptype => {
                if format != "o" {
                    bail!("unknown format '/{format}'; ptype takes /o");
                }
            }
            _ => bail!("unknown format '/{format}'; {} takes none", spec.name),
        }
    }

    let (minimum, maximum) = spec.arity();
    if !(minimum..=maximum).contains(&arguments.len()) {
        return Err(spec.usage_error());
    }

    Ok((spec, format, rest, arguments))
}

pub(super) struct TaskTraces {
    pub(super) selected: Option<ExecutionContext>,
    pub(super) tasks: Vec<(TaskSnapshot, microscope_engine::Result<Backtrace>)>,

    pub(super) gaps: Vec<Arc<str>>,
    pub(super) notes: Vec<Arc<str>>,
    pub(super) images: BTreeMap<ModuleId, Arc<ModuleImage>>,
}

impl TaskTraces {
    pub(super) fn is_selected(&self, task: &TaskSnapshot) -> bool {
        selects(self.selected, task)
    }
}

pub(super) fn selects(selected: Option<ExecutionContext>, task: &TaskSnapshot) -> bool {
    match selected {
        Some(ExecutionContext::Task(id)) => id == task.id,
        Some(ExecutionContext::Thread(thread)) => task.thread == Some(thread),
        None => false,
    }
}

pub(super) const fn inspects(command: Command) -> bool {
    matches!(
        command,
        Command::Print
            | Command::Whatis
            | Command::Ptype
            | Command::Examine
            | Command::Disassemble
            | Command::Where
            | Command::List
            | Command::Backtrace
            | Command::Frame
            | Command::Registers
    )
}

pub(super) fn expression_error(text: &str, error: microscope_engine::Error) -> anyhow::Error {
    match error {
        microscope_engine::Error::Expression(error) => {
            anyhow!(format::expression_error(text, &error))
        }
        error => error.into(),
    }
}

pub async fn loaded_images(
    debugger: &microscope_engine::DebuggerHandle,
) -> Vec<std::sync::Arc<microscope_engine::ModuleImage>> {
    let Ok(loaded) = debugger.loaded_modules().await else {
        return vec![debugger.module_image()];
    };

    let mut images = Vec::new();

    for record in loaded.modules.iter() {
        if let Ok(image) = debugger.loaded_module_image(record.module.id).await {
            images.push(image);
        }
    }

    if images.is_empty() {
        images.push(debugger.module_image());
    }

    images
}

pub fn executes_programs(images: &[std::sync::Arc<microscope_engine::ModuleImage>]) -> bool {
    const EXECUTES: [&str; 11] = [
        "execve",
        "execveat",
        "fexecve",
        "execv",
        "execvp",
        "execvpe",
        "execl",
        "execlp",
        "execle",
        "posix_spawn",
        "posix_spawnp",
    ];

    images.iter().any(|image| {
        EXECUTES.iter().any(|name| image.imports_function(name))
            // Go starts programs without libc; stripped Go binaries keep
            // `syscall.forkExec` in `.gopclntab` symbols rather than DWARF.
            || image.functions_named("syscall.forkExec").next().is_some()
            || image.symbols_named("syscall.forkExec").next().is_some()
    })
}
