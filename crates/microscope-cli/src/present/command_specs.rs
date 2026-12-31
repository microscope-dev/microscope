use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use microscope_engine::{BreakpointSpec, LineNumber, SignalPolicy, VirtualAddress};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Handle,
    Catch,
    Views,
    Break,
    Tbreak,
    Rbreak,
    Breakpoints,
    Info,
    Delete,
    Enable,
    Disable,
    Ignore,
    Hits,
    Condition,
    Watch,
    AccessWatch,
    ReadWatch,
    Watchpoints,
    Unwatch,
    Run,
    Continue,
    Print,
    Pp,
    Draw,
    Call,
    Display,
    Undisplay,
    Whatis,
    Ptype,
    Set,
    Globals,
    Stepi,
    Nexti,
    Step,
    Next,
    Finish,
    Advance,
    Jump,
    Examine,
    Disassemble,
    Address,
    Where,
    List,
    Edit,
    Context,
    Backtrace,
    Frame,
    Up,
    Down,
    Registers,
    Threads,
    Thread,
    Processes,
    Process,
    Detach,
    Save,
    Profile,
    Tasks,
    Task,
    Clear,
    Help,
    Quit,
}

pub struct CommandSpec {
    pub command: Command,
    pub name: &'static str,
    pub aliases: &'static [&'static str],

    pub usage: &'static str,
    pub summary: &'static str,

    pub repeatable: bool,
}

impl CommandSpec {
    pub fn arity(&self) -> (usize, usize) {
        self.usage
            .split(" | ")
            .map(Self::form_arity)
            .reduce(|(low, high), (minimum, maximum)| (low.min(minimum), high.max(maximum)))
            .unwrap_or((0, 0))
    }

    fn form_arity(form: &str) -> (usize, usize) {
        let mut grouped = false;
        let mut range = (0, 0);

        for word in form.split_whitespace().skip(1) {
            let optional = grouped || word.starts_with('[');
            grouped = optional && !word.ends_with(']');
            let (minimum, maximum) = range;
            range = if word.ends_with("...]") {
                (minimum, usize::MAX)
            } else if word.ends_with("...>") {
                (minimum + 1, usize::MAX)
            } else if optional {
                (minimum, maximum.saturating_add(1))
            } else {
                (minimum + 1, maximum.saturating_add(1))
            };
        }

        range
    }

    pub fn takes_arguments(&self) -> bool {
        self.arity().1 != 0
    }

    pub fn usage_error(&self) -> anyhow::Error {
        anyhow!("usage: {}", self.usage)
    }
}

macro_rules! command {
    ($command:ident, $name:literal, [$($alias:literal),*], $usage:literal, $summary:literal $(, $flag:ident)?) => {
        CommandSpec {
            command: Command::$command,
            name: $name,
            aliases: &[$($alias),*],
            usage: $usage,
            summary: $summary,
            repeatable: command!(@repeatable $($flag)?),
        }
    };
    (@repeatable) => { false };
    (@repeatable repeatable) => { true };
}

pub const INFO_SUBCOMMANDS: [&str; 7] = [
    "breakpoints",
    "watchpoints",
    "signals",
    "modules",
    "core",
    "symbol",
    "view",
];

pub const COMMANDS: &[CommandSpec] = &[
    command!(
        Break,
        "break",
        ["b"],
        "break [location] [if condition...] [hits hit-condition] [log message] [disabled]",
        "Set a breakpoint at a function, js:NAME (JavaScript function), file:line, file:function, or 0xaddress, or at the selected frame's line, line N of its file, or +N lines on"
    ),
    command!(
        Tbreak,
        "tbreak",
        [],
        "tbreak [location] [if condition...] [hits hit-condition] [log message] [disabled]",
        "Set a breakpoint that the stop it causes deletes"
    ),
    command!(
        Rbreak,
        "rbreak",
        [],
        "rbreak <regex>",
        "Set a breakpoint at every function of the loaded modules whose name matches"
    ),
    command!(
        Breakpoints,
        "breakpoints",
        [],
        "breakpoints",
        "List logical breakpoints"
    ),
    command!(
        Info,
        "info",
        [],
        "info breakpoints|watchpoints|signals|modules|calls|core|symbol|view [argument...]",
        "Show debugger information, the loaded modules and where their debug information came from, the symbol and section containing an address, or which view presents an expression's value and why"
    ),
    command!(
        Handle,
        "handle",
        [],
        "handle <signal> [action] [action] [action]",
        "Show or change how a signal is handled: stop|nostop, print|noprint, pass|nopass"
    ),
    command!(
        Catch,
        "catch",
        [],
        "catch [exception] [on|off] | catch exec [on|off] | catch syscall [entry|exit] [call...] [if <expr>]",
        "Show or choose which exceptions language runtimes report stop, such as rust-panic, stop each time the program executes one, or stop at system calls, every one when none is named; $arg0..$arg5, $ret, and $path read the call"
    ),
    command!(
        Delete,
        "delete",
        ["del", "d"],
        "delete <ids...>",
        "Delete breakpoints, watchpoints wID, and catchpoints cID, by id, range such as 3-5, or all breakpoints"
    ),
    command!(
        Enable,
        "enable",
        [],
        "enable <ids...>",
        "Enable breakpoints, and watchpoints wID, by id, range such as 3-5 or w1-2, or all"
    ),
    command!(
        Disable,
        "disable",
        [],
        "disable <ids...>",
        "Disable breakpoints, and watchpoints wID, keeping their conditions and counts, by id, range such as 3-5 or w1-2, or all"
    ),
    command!(
        Ignore,
        "ignore",
        [],
        "ignore <id> <count>",
        "Skip a breakpoint's, or watchpoint wID's, next count hits, then stop at every hit; 0 stops at the next"
    ),
    command!(
        Hits,
        "hits",
        [],
        "hits <id> <hit-condition|always>",
        "Choose which hits of a breakpoint, or watchpoint wID, stop, such as >=5, ==3, or %10"
    ),
    command!(
        Condition,
        "condition",
        [],
        "condition <id> [expression...]",
        "Stop at a breakpoint, or watchpoint wID, only where an expression such as x > 3 && p->next != NULL holds; without one, always"
    ),
    command!(
        Watch,
        "watch",
        [],
        "watch [-w] <expression|0xaddress:byte-count> [if condition...]",
        "Stop when a store changes watched memory; with -w, at every store, even of the same value; with if, only where the condition holds"
    ),
    command!(
        AccessWatch,
        "awatch",
        [],
        "awatch <expression|0xaddress:byte-count> [if condition...]",
        "Stop when watched memory is read or written, and with if, the condition holds"
    ),
    command!(
        ReadWatch,
        "rwatch",
        [],
        "rwatch <expression|0xaddress:byte-count> [if condition...]",
        "Stop when watched memory is read, and with if, the condition holds"
    ),
    command!(
        Watchpoints,
        "watchpoints",
        [],
        "watchpoints",
        "List armed watchpoints"
    ),
    command!(
        Unwatch,
        "unwatch",
        [],
        "unwatch <ids...>",
        "Delete watchpoints by id, range such as 1-3, or all"
    ),
    command!(Run, "run", ["r"], "run", "Launch the inferior"),
    command!(
        Continue,
        "continue",
        ["c"],
        "continue",
        "Continue execution",
        repeatable
    ),
    command!(
        Print,
        "print",
        ["p", "locals"],
        "print [expression...]",
        "Print an expression's value, or every variable; print/x shows integers in hexadecimal, /d in decimal, /r values as stored, without views, /p laid out to the width, and /l on one line"
    ),
    command!(
        Pp,
        "pp",
        [],
        "pp [expression...]",
        "Print an expression's value laid out to the width, or every local expanded; pp takes print's formats"
    ),
    command!(
        Draw,
        "draw",
        [],
        "draw [-i|--interactive] [-r|--renderer <name>] [--set <key=val>...] <expression...>",
        "Draw an expression using a built-in or .views visualizer in the terminal; -i opens the interactive viewer, -r picks a renderer, and --set sets a visualizer control"
    ),
    command!(
        Call,
        "call",
        [],
        "call <expression...>",
        "Evaluate an expression in the stopped Python frame, running Python code and methods"
    ),
    command!(
        Display,
        "display",
        [],
        "display [expression...]",
        "Print an expression at every stop, with print's formats, as in display/x; with none, list the displays"
    ),
    command!(
        Undisplay,
        "undisplay",
        [],
        "undisplay <ids...>",
        "Remove displays by number, ranges such as 1-3, or all"
    ),
    command!(
        Whatis,
        "whatis",
        [],
        "whatis <expression...>",
        "Show an expression's type"
    ),
    command!(
        Ptype,
        "ptype",
        [],
        "ptype <expression-or-type...>",
        "Show a type's definition, or the definition of an expression's type"
    ),
    command!(
        Set,
        "set",
        [],
        "set [var] <assignment...>",
        "Change a number, truth value, enumeration, or pointer, such as set var x = y + 1; set views on|off shows values as their views present them or as stored; set step-runtime on|library|off makes steps stop in a language's runtime and library, in its library only, or in neither; set runtime-frames on|off makes backtraces show a runtime's and an interpreter's own frames or fold them"
    ),
    command!(
        Views,
        "views",
        [],
        "views [load|clear|check|explain|record] [argument...]",
        "List the view files values are presented with, load more, clear those loaded, check how the program's types are presented, explain which view presents a type, or record the kernel runs presenting a value to a file"
    ),
    command!(
        Globals,
        "globals",
        [],
        "globals [filter]",
        "List global variable metadata"
    ),
    command!(
        Stepi,
        "stepi",
        ["si"],
        "stepi",
        "Step one instruction",
        repeatable
    ),
    command!(
        Nexti,
        "nexti",
        ["ni"],
        "nexti",
        "Step one instruction, running a call until it returns",
        repeatable
    ),
    command!(
        Step,
        "step",
        ["s"],
        "step [task|function|*address]",
        "Step into at source level; with `task` into the task the line starts, or with a function or a call's address into that call of the line",
        repeatable
    ),
    command!(
        Next,
        "next",
        ["n"],
        "next",
        "Step over at source level",
        repeatable
    ),
    command!(
        Finish,
        "finish",
        ["fin", "f"],
        "finish",
        "Run until the selected frame returns to its caller",
        repeatable
    ),
    command!(
        Advance,
        "advance",
        ["adv"],
        "advance <function|0xaddress|file:line|file:function>",
        "Run until the selected thread reaches a location, or the selected frame returns first"
    ),
    command!(
        Jump,
        "jump",
        ["j"],
        "jump <line|+offset|-offset|0xaddress|file:line>",
        "Move the selected thread, without running it, to resume at a location in its function"
    ),
    command!(
        Examine,
        "x",
        [],
        "x <0xaddress> [byte-count]",
        "Display target memory as hexadecimal bytes and ASCII",
        repeatable
    ),
    command!(
        Disassemble,
        "disassemble",
        ["disas"],
        "disassemble [function|0xaddress] [instruction-count]",
        "Disassemble a function, or instructions from an address"
    ),
    command!(
        Address,
        "address",
        [],
        "address <symbol>",
        "Resolve a symbol's runtime address"
    ),
    command!(
        Where,
        "where",
        [],
        "where",
        "Show the selected frame's execution location"
    ),
    command!(
        List,
        "list",
        ["l"],
        "list",
        "Show source around the selected frame's location",
        repeatable
    ),
    command!(
        Edit,
        "edit",
        [],
        "edit",
        "Open [ui] editor, or VISUAL or EDITOR, at the selected frame's line"
    ),
    command!(
        Context,
        "context",
        ["ctx"],
        "context",
        "Print the sections shown at each stop, as set by [stop] show"
    ),
    command!(
        Backtrace,
        "backtrace",
        ["bt"],
        "backtrace [-r]",
        "Show the selected thread's or task's stack; -r shows the runtime and interpreter frames it folds"
    ),
    command!(
        Frame,
        "frame",
        ["fr"],
        "frame [level]",
        "Show the selected frame, or select a frame by its backtrace level"
    ),
    command!(
        Up,
        "up",
        [],
        "up [count]",
        "Select an outer frame, toward the callers",
        repeatable
    ),
    command!(
        Down,
        "down",
        ["do"],
        "down [count]",
        "Select an inner frame, toward where execution stopped",
        repeatable
    ),
    command!(
        Registers,
        "registers",
        ["regs"],
        "registers [name...]",
        "Show native registers"
    ),
    command!(Threads, "threads", [], "threads", "List threads"),
    command!(Thread, "thread", [], "thread <id>", "Select a thread"),
    command!(
        Processes,
        "processes",
        [],
        "processes",
        "List the processes the session debugs together, and how each is"
    ),
    command!(
        Process,
        "process",
        [],
        "process <number>",
        "Select a process by its number in the processes list"
    ),
    command!(
        Detach,
        "detach",
        [],
        "detach [process <number>]",
        "Stop debugging the process (or a stopped process in a multi-process session) and let it run"
    ),
    command!(
        Save,
        "save",
        [],
        "save breakpoints <file>",
        "Write the commands that recreate the breakpoints, for -c"
    ),
    command!(
        Profile,
        "profile",
        [],
        "profile start|stop|save [window-seconds|file]",
        "Sample where the program spends CPU time as it runs: start, keeping only the last seconds when given; save a file of it so far, which at a stop is the window before it; stop"
    ),
    command!(
        Tasks,
        "tasks",
        [],
        "tasks [-a] [-g] [-t]",
        "List tasks: -a with the runtime's own, -g grouped, -t with stacks"
    ),
    command!(
        Task,
        "task",
        [],
        "task [id] [command...]",
        "Show the selected task, select one, or run a command in one"
    ),
    command!(
        Clear,
        "clear",
        ["cls"],
        "clear",
        "Clear and redraw the terminal"
    ),
    command!(
        Help,
        "help",
        ["h", "?"],
        "help [command]",
        "Show command help"
    ),
    command!(Quit, "quit", ["q"], "quit", "Exit microscope"),
];

pub fn command_named(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS
        .iter()
        .find(|command| aliases(command).any(|alias| alias == name) || command.name == name)
}

pub const STACKLESS: &str =
    "it has no frames because it does not run until its runtime calls its callback";

pub fn aliases(command: &CommandSpec) -> impl Iterator<Item = &'static str> {
    let nouns = microscope_engine::TASK_NOUNS.iter();
    let runtime = match command.command {
        Command::Tasks => nouns.map(|(_, plural)| *plural).collect(),
        Command::Task => nouns.map(|(singular, _)| *singular).collect(),
        _ => Vec::new(),
    };
    let names_another = |noun: &str| {
        COMMANDS.iter().any(|other| {
            other.command != command.command
                && (other.name == noun || other.aliases.contains(&noun))
        })
    };

    command.aliases.iter().copied().chain(
        runtime
            .into_iter()
            .filter(move |noun| *noun != command.name && !names_another(noun)),
    )
}

pub fn names_a_task(word: &str) -> bool {
    word == "task"
        || microscope_engine::TASK_NOUNS
            .iter()
            .any(|(singular, _)| *singular == word)
}

pub fn resolve_command(entered: &str) -> Result<&'static CommandSpec> {
    if let Some(spec) = command_named(entered) {
        return Ok(spec);
    }

    let names = || {
        COMMANDS
            .iter()
            .flat_map(|spec| std::iter::once(spec.name).chain(spec.aliases.iter().copied()))
    };

    let mut matching = COMMANDS
        .iter()
        .filter(|spec| {
            !entered.is_empty()
                && std::iter::once(spec.name)
                    .chain(spec.aliases.iter().copied())
                    .any(|name| name.starts_with(entered))
        })
        .collect::<Vec<_>>();

    match matching.as_slice() {
        [spec] => Ok(spec),
        [] => {
            let hint = microscope_engine::suggest::did_you_mean(entered, names())
                .unwrap_or_else(|| "type `help` for a list".to_owned());
            bail!("unknown command '{entered}'; {hint}")
        }
        _ => {
            matching.sort_by_key(|spec| spec.name);
            let names = matching
                .iter()
                .map(|spec| spec.name)
                .collect::<Vec<_>>()
                .join(", ");
            bail!("ambiguous command '{entered}': {names}")
        }
    }
}

pub const fn in_console(command: Command) -> bool {
    !matches!(
        command,
        Command::Run
            | Command::Continue
            | Command::Step
            | Command::Next
            | Command::Stepi
            | Command::Nexti
            | Command::Finish
            | Command::Advance
            | Command::Clear
            | Command::Quit
            | Command::Edit
            | Command::Display
            | Command::Undisplay
            | Command::Draw
    )
}

pub fn line_command(line: &str) -> Option<(&'static CommandSpec, &str)> {
    let written = line.split_whitespace().next()?;
    let name = written.split_once('/').map_or(written, |(name, _)| name);
    command_named(name).map(|spec| (spec, name))
}

pub fn parse_address(value: &str) -> Result<VirtualAddress> {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .and_then(|digits| u64::from_str_radix(digits, 16).ok())
        .map(VirtualAddress::new)
        .ok_or_else(|| anyhow!("invalid address '{value}'; addresses are 0x-prefixed hexadecimal"))
}

pub fn parse_breakpoint_location(argument: &str) -> Result<Option<BreakpointSpec>> {
    let address = argument.strip_prefix('*').unwrap_or(argument);
    if address.starts_with("0x") || address.starts_with("0X") {
        return Ok(Some(BreakpointSpec::Address(parse_address(address)?)));
    }

    if microscope_engine::names_runtime_function(argument) {
        return Ok(Some(BreakpointSpec::Function(argument.to_owned())));
    }

    let bytes = argument.as_bytes();
    let separator = (0..bytes.len()).rev().find(|&index| {
        bytes.get(index) == Some(&b':')
            && bytes.get(index + 1) != Some(&b':')
            && index
                .checked_sub(1)
                .and_then(|previous| bytes.get(previous))
                != Some(&b':')
    });
    let Some(separator) = separator else {
        return Ok(Some(BreakpointSpec::Function(argument.to_owned())));
    };

    let (path, location) = (&argument[..separator], &argument[separator + 1..]);
    if path.is_empty() || location.is_empty() {
        return Ok(None);
    }

    let path = PathBuf::from(path);
    Ok(Some(match location.parse::<u64>() {
        Ok(line) => BreakpointSpec::Source {
            path,
            line: LineNumber::new(line)
                .ok_or_else(|| anyhow!("source line numbers are one-based"))?,
        },
        Err(_) => BreakpointSpec::FileFunction {
            path,
            function: location.to_owned(),
        },
    }))
}

pub fn is_python(location: &BreakpointSpec) -> bool {
    match location {
        BreakpointSpec::Source { path, .. } => {
            path.extension().is_some_and(|extension| extension == "py")
        }
        BreakpointSpec::Function(name) => name
            .strip_prefix("py:")
            .is_some_and(|name| !name.starts_with(':')),
        _ => false,
    }
}

pub fn is_javascript(location: &BreakpointSpec) -> bool {
    match location {
        BreakpointSpec::Source { path, .. } => path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| microscope_engine::JAVASCRIPT_EXTENSIONS.contains(&extension)),
        BreakpointSpec::Function(name) => name
            .strip_prefix("js:")
            .is_some_and(|name| !name.starts_with(':')),
        _ => false,
    }
}

pub fn apply_signal_action(policy: &mut SignalPolicy, action: &str) -> Result<()> {
    match action {
        "stop" => {
            policy.stop = true;
            policy.print = true;
        }
        "nostop" => policy.stop = false,
        "print" => policy.print = true,
        "noprint" => {
            policy.print = false;
            policy.stop = false;
        }
        "pass" | "noignore" => policy.pass = true,
        "nopass" | "ignore" => policy.pass = false,
        other => bail!(
            "unknown signal action '{other}'; use stop, nostop, print, noprint, pass, or nopass"
        ),
    }

    Ok(())
}
